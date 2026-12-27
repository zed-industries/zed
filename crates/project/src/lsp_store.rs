//! LSP store provides unified access to the language server protocol.
//! The consumers of LSP store can interact with language servers without knowing exactly which language server they're interacting with.
//!
//! # Local/Remote LSP Stores
//! This module is split up into three distinct parts:
//! - [`LocalLspStore`], which is ran on the host machine (either project host or SSH host), that manages the lifecycle of language servers.
//! - [`RemoteLspStore`], which is ran on the remote machine (project guests) which is mostly about passing through the requests via RPC.
//!   The remote stores don't really care about which language server they're running against - they don't usually get to decide which language server is going to responsible for handling their request.
//! - [`LspStore`], which unifies the two under one consistent interface for interacting with language servers.
//!
//! Most of the interesting work happens at the local layer, as bulk of the complexity is with managing the lifecycle of language servers. The actual implementation of the LSP protocol is handled by [`lsp`] crate.
pub mod clangd_ext;
pub mod code_lens;
mod document_colors;
mod document_links;
mod document_symbols;
mod dynamic_registration;
pub mod emmet_ext;
mod folding_ranges;
mod inlay_hints;
pub mod json_language_server_ext;
pub mod log_store;
pub mod lsp_ext_command;
pub mod rust_analyzer_ext;
mod semantic_tokens;
pub mod vue_language_server_ext;

use self::code_lens::CodeLensData;
use self::document_colors::DocumentColorData;
use self::document_links::DocumentLinksData;
use self::document_symbols::DocumentSymbolsData;
use self::dynamic_registration::DynamicRegistrations;
use self::inlay_hints::BufferInlayHints;
use crate::{
    CodeAction, Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource,
    CoreCompletion, Hover, InlayHint, InlayId, LocationLink, LspAction, LspPullDiagnostics,
    ManifestProvidersStore, Project, ProjectItem, ProjectPath, ProjectTransaction,
    PulledDiagnostics, ResolveState, Symbol,
    buffer_store::{BufferStore, BufferStoreEvent},
    environment::ProjectEnvironment,
    lsp_command::{self, *},
    lsp_store::{
        self,
        folding_ranges::FoldingRangeData,
        log_store::{GlobalLogStore, LanguageServerKind},
        semantic_tokens::{SemanticTokenConfig, SemanticTokensData},
    },
    manifest_tree::{
        LanguageServerTree, LanguageServerTreeNode, LaunchDisposition, ManifestQueryDelegate,
        ManifestTree,
    },
    prettier_store::{self, PrettierStore, PrettierStoreEvent},
    project_settings::{BinarySettings, LspSettings, ProjectSettings},
    toolchain_store::{LocalToolchainStore, ToolchainStoreEvent},
    trusted_worktrees::{PathTrust, TrustedWorktrees, TrustedWorktreesEvent},
    worktree_store::{WorktreeStore, WorktreeStoreEvent},
    yarn::YarnPathStore,
};
use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use client::{TypedEnvelope, proto};
use clock::Global;
use collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map};
use futures::{
    AsyncWriteExt, Future, FutureExt, StreamExt,
    channel::oneshot,
    future::{self, FusedFuture, Shared, join_all},
    select, select_biased,
    stream::FuturesUnordered,
};
use globset::{Glob, GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};
use gpui::{
    App, AppContext, AsyncApp, BackgroundExecutor, Context, Entity, EventEmitter, PromptLevel,
    SharedString, Subscription, Task, TaskExt, WeakEntity,
};
use http_client::HttpClient;
use itertools::Itertools as _;
use language::{
    Bias, BinaryStatus, Buffer, BufferRow, BufferSnapshot, CachedLspAdapter, Capability, CodeLabel,
    CodeLabelExt, Diagnostic, DiagnosticEntry, DiagnosticMessage, DiagnosticSet,
    DiagnosticSourceKind, Diff, File as _, Language, LanguageAwareStyling, LanguageName,
    LanguageRegistry, LocalFile, LspAdapter, LspAdapterDelegate, ManifestDelegate, ManifestName,
    ModelineSettings, OffsetUtf16, Patch, PointUtf16, RelatedInformation, RelatedLocation,
    TextBufferSnapshot, ToOffset, ToOffsetUtf16, ToPointUtf16, Toolchain, Transaction, Unclipped,
    language_settings::{
        AllLanguageSettings, FormatOnSave, Formatter, LanguageSettings, LineEndingSetting,
        all_language_settings,
    },
    lsp_to_symbol_kind, modeline, point_to_lsp,
    proto::{
        deserialize_anchor, deserialize_anchor_range, deserialize_version, serialize_anchor,
        serialize_anchor_range, serialize_version,
    },
    range_from_lsp, range_to_lsp,
    row_chunk::RowChunk,
};
use lsp::{
    AdapterServerCapabilities, CodeActionKind, CompletionContext, CompletionTriggerKind,
    DEFAULT_LSP_REQUEST_TIMEOUT, DiagnosticServerCapabilities, DiagnosticSeverity, DiagnosticTag,
    DidChangeWatchedFilesRegistrationOptions, Edit, FileOperationFilter, FileOperationPatternKind,
    FileOperationRegistrationOptions, FileRename, FileSystemWatcher, LanguageServer,
    LanguageServerBinary, LanguageServerBinaryOptions, LanguageServerId, LanguageServerName,
    LanguageServerSelector, LspRequestFuture, MessageActionItem, MessageType, OneOf,
    RenameFilesParams, TextEdit, Uri, WillRenameFiles, WorkDoneProgressCancelParams,
    notification::DidRenameFiles,
};
use node_runtime::read_package_installed_version;
use parking_lot::Mutex;
use postage::{barrier, mpsc, sink::Sink, stream::Stream, watch};
use rand::prelude::*;
use rpc::{
    AnyProtoClient, ErrorCode, ErrorExt as _,
    proto::{LspRequestId, LspRequestMessage as _},
};
use semver::Version;
use serde::Serialize;
use serde_json::Value;
use settings::{Settings, SettingsLocation, SettingsStore};
use sha2::{Digest, Sha256};
use snippet::Snippet;
use std::{
    any::TypeId,
    borrow::Cow,
    cell::RefCell,
    cmp::{Ordering, Reverse},
    collections::{VecDeque, hash_map},
    convert::TryInto,
    ffi::OsStr,
    iter, mem,
    ops::{ControlFlow, Range},
    path::{self, Path, PathBuf},
    pin::pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{self, AtomicUsize},
    },
    time::{Duration, Instant},
    vec,
};
use sum_tree::Dimensions;
use text::{Anchor, BufferId, LineEnding, OffsetRangeExt, Point, ToPoint as _};

use util::{
    ConnectionResult, ResultExt as _, debug_panic, defer, maybe, merge_json_value_into,
    paths::{PathStyle, SanitizedPath, UrlExt},
    post_inc,
    redact::redact_command,
    rel_path::{RelPath, RelPathBuf},
    union_json_value_into,
};
use worktree::canonicalize_existing_prefix;

pub use document_colors::DocumentColors;
pub use document_links::{
    BufferDocumentLinks, DocumentLinkId, DocumentLinkResolveTask, LspDocumentLink,
    ResolvedDocumentLink,
};
pub use folding_ranges::LspFoldingRange;
pub use fs::*;
pub use language::Location;
pub use lsp_store::inlay_hints::{CacheInlayHints, CacheInlayHintsTask, InvalidationStrategy};
#[cfg(any(test, feature = "test-support"))]
pub use prettier::FORMAT_SUFFIX as TEST_PRETTIER_FORMAT_SUFFIX;
#[cfg(any(test, feature = "test-support"))]
pub use prettier::RANGE_FORMAT_SUFFIX as TEST_PRETTIER_RANGE_FORMAT_SUFFIX;
pub use semantic_tokens::{
    BufferSemanticToken, BufferSemanticTokens, SemanticTokenStylizer, TokenType,
};

pub use worktree::{
    Entry, EntryKind, FS_WATCH_LATENCY, File, LocalWorktree, PathChange, ProjectEntryId,
    UpdatedEntriesSet, UpdatedGitRepositoriesSet, Worktree, WorktreeId, WorktreeSettings,
};

const SERVER_LAUNCHING_BEFORE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
pub const SERVER_PROGRESS_THROTTLE_TIMEOUT: Duration = Duration::from_millis(100);
const WORKSPACE_DIAGNOSTICS_TOKEN_START: &str = "id:";
const WORKSPACE_DIAGNOSTICS_REPULL_DELAY: Duration = Duration::from_secs(2);
const CROSS_BUFFER_DIAGNOSTICS_PULL_DELAY: Duration = Duration::from_millis(100);
const DOCUMENT_DIAGNOSTICS_RETRIGGER_LIMIT: usize = 3;
const DOCUMENT_DIAGNOSTICS_RETRIGGER_DELAY: Duration = Duration::from_millis(100);
const SERVER_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the server's edits can still be for a format's command after the format was dropped.
const DROPPED_FORMAT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
static NEXT_PROMPT_REQUEST_ID: AtomicUsize = AtomicUsize::new(0);

/// Refresh messages carry a monotonic id for backwards compatibility only: older peers
/// use it to order refreshes, while current ones re-mark pending refreshes on arrival.
/// The envelope's own message id cannot be used, as old peers compare the payload field.
fn next_wire_refresh_request_id() -> u64 {
    static NEXT_WIRE_REFRESH_REQUEST_ID: AtomicUsize = AtomicUsize::new(1);
    NEXT_WIRE_REFRESH_REQUEST_ID.fetch_add(1, atomic::Ordering::Relaxed) as u64
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum ProgressToken {
    Number(i32),
    String(SharedString),
}

impl std::fmt::Display for ProgressToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(number) => write!(f, "{number}"),
            Self::String(string) => write!(f, "{string}"),
        }
    }
}

impl ProgressToken {
    fn from_lsp(value: lsp::NumberOrString) -> Self {
        match value {
            lsp::NumberOrString::Number(number) => Self::Number(number),
            lsp::NumberOrString::String(string) => Self::String(SharedString::new(string)),
        }
    }

    fn to_lsp(&self) -> lsp::NumberOrString {
        match self {
            Self::Number(number) => lsp::NumberOrString::Number(*number),
            Self::String(string) => lsp::NumberOrString::String(string.to_string()),
        }
    }

    fn from_proto(value: proto::ProgressToken) -> Option<Self> {
        Some(match value.value? {
            proto::progress_token::Value::Number(number) => Self::Number(number),
            proto::progress_token::Value::String(string) => Self::String(SharedString::new(string)),
        })
    }

    fn to_proto(&self) -> proto::ProgressToken {
        proto::ProgressToken {
            value: Some(match self {
                Self::Number(number) => proto::progress_token::Value::Number(*number),
                Self::String(string) => proto::progress_token::Value::String(string.to_string()),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatTrigger {
    Save,
    Manual,
}

pub enum LspFormatTarget {
    Buffers,
    Ranges(BTreeMap<BufferId, Vec<Range<Anchor>>>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OpenLspBufferHandle(Entity<OpenLspBuffer>);

struct OpenLspBuffer(Entity<Buffer>);

impl FormatTrigger {
    fn from_proto(value: i32) -> FormatTrigger {
        match value {
            0 => FormatTrigger::Save,
            1 => FormatTrigger::Manual,
            _ => FormatTrigger::Save,
        }
    }
}

#[derive(Clone)]
struct UnifiedLanguageServer {
    id: LanguageServerId,
    project_roots: HashSet<Arc<RelPath>>,
}

/// Settings that affect language server identity.
///
/// Dynamic settings (`LspSettings::settings`) are excluded because they can be
/// updated via `workspace/didChangeConfiguration` without restarting the server.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct LanguageServerSeedSettings {
    binary: Option<BinarySettings>,
    initialization_options: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct LanguageServerSeed {
    worktree_id: WorktreeId,
    name: LanguageServerName,
    toolchain: Option<Toolchain>,
    settings: LanguageServerSeedSettings,
}

#[derive(Debug)]
pub struct DocumentDiagnosticsUpdate<'a, D> {
    pub diagnostics: D,
    pub result_id: Option<SharedString>,
    pub registration_id: Option<SharedString>,
    pub server_id: LanguageServerId,
    pub disk_based_sources: Cow<'a, [String]>,
}

pub struct DocumentDiagnostics {
    diagnostics: Vec<DiagnosticEntry<Unclipped<PointUtf16>>>,
    document_abs_path: PathBuf,
    version: Option<i32>,
}

#[derive(Clone, Debug)]
struct DocumentSelectorContext {
    /// `None` for documents without a language, which no `language` filter matches.
    language_id: Option<String>,
    scheme: &'static str,
    path: DocumentSelectorPath,
}

#[derive(Clone, Debug)]
enum DocumentSelectorPath {
    /// The context stands for every document of a language (e.g. for per-language caches),
    /// so `pattern` filters cannot be evaluated and are not considered.
    Unknown,
    /// The document has no file system path, so no `pattern` filter matches it.
    Absent,
    /// The absolute path of the document with `/` separators, in the path style of the host it
    /// belongs to, which differs from this machine's for remote projects.
    Present { path: String, path_style: PathStyle },
}

impl DocumentSelectorPath {
    fn for_file(file: &File, cx: &App) -> Self {
        Self::present(
            &file.abs_path(cx).to_string_lossy(),
            file.worktree.read(cx).path_style(),
        )
    }

    fn present(path: &str, path_style: PathStyle) -> Self {
        Self::Present {
            path: path_with_slashes(path, path_style),
            path_style,
        }
    }
}

fn path_with_slashes(path: &str, path_style: PathStyle) -> String {
    match path_style {
        PathStyle::Windows => path.replace('\\', "/"),
        PathStyle::Unix => path.to_string(),
    }
}

pub struct LocalLspStore {
    weak: WeakEntity<LspStore>,
    pub worktree_store: Entity<WorktreeStore>,
    toolchain_store: Entity<LocalToolchainStore>,
    http_client: Arc<dyn HttpClient>,
    environment: Entity<ProjectEnvironment>,
    fs: Arc<dyn Fs>,
    languages: Arc<LanguageRegistry>,
    language_server_ids: HashMap<LanguageServerSeed, UnifiedLanguageServer>,
    yarn: Entity<YarnPathStore>,
    pub language_servers: HashMap<LanguageServerId, LanguageServerState>,
    buffers_being_formatted: HashSet<BufferId>,
    last_workspace_edits_by_language_server: HashMap<LanguageServerId, ProjectTransaction>,
    language_server_watched_paths: HashMap<LanguageServerId, LanguageServerWatchedPaths>,
    watched_manifest_filenames: HashSet<ManifestName>,
    language_server_paths_watched_for_rename:
        HashMap<LanguageServerId, RenamePathsWatchedForServer>,
    language_server_dynamic_registrations: HashMap<LanguageServerId, DynamicRegistrations>,
    initial_server_capabilities: HashMap<LanguageServerId, lsp::ServerCapabilities>,
    supplementary_language_servers:
        HashMap<LanguageServerId, (LanguageServerName, Arc<LanguageServer>)>,
    prettier_store: Entity<PrettierStore>,
    next_diagnostic_group_id: usize,
    diagnostics: HashMap<
        WorktreeId,
        HashMap<
            Arc<RelPath>,
            Vec<(
                LanguageServerId,
                Vec<DiagnosticEntry<Unclipped<PointUtf16>>>,
            )>,
        >,
    >,
    buffer_snapshots: HashMap<BufferId, HashMap<LanguageServerId, Vec<LspBufferSnapshot>>>, // buffer_id -> server_id -> vec of snapshots
    _subscription: gpui::Subscription,
    _binary_status_task: Task<()>,
    lsp_tree: LanguageServerTree,
    registered_buffers: HashMap<BufferId, usize>,
    buffers_opened_in_servers: HashMap<BufferId, HashSet<LanguageServerId>>,
    buffer_pull_diagnostics_result_ids: HashMap<
        LanguageServerId,
        HashMap<Option<SharedString>, HashMap<PathBuf, Option<SharedString>>>,
    >,
    workspace_pull_diagnostics_result_ids: HashMap<
        LanguageServerId,
        HashMap<Option<SharedString>, HashMap<PathBuf, Option<SharedString>>>,
    >,
    restricted_worktrees_tasks: HashMap<WorktreeId, (Subscription, watch::Receiver<bool>)>,
    auto_start_language_servers: bool,
    language_server_start_overrides: HashMap<LanguageServerName, bool>,
    language_server_restart_tasks: Vec<Task<()>>,

    buffers_to_refresh_hash_set: HashSet<BufferId>,
    buffers_to_refresh_queue: VecDeque<BufferId>,
    _background_diagnostics_worker: Shared<Task<()>>,
}

fn workspace_folder_uri(worktree: &Worktree, path: &RelPath) -> Option<Uri> {
    if !worktree.entry_for_path(path)?.is_dir() {
        return None;
    }

    let absolute_path = worktree.absolutize(path);
    match Uri::from_file_path(&absolute_path) {
        Ok(uri) => Some(uri),
        Err(()) => {
            log::error!("{absolute_path:?} is not a valid URI");
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LanguageServerStartMode {
    Automatic,
    Explicit,
}

impl LocalLspStore {
    fn can_start_language_server(&self, name: &LanguageServerName) -> bool {
        self.language_server_start_overrides
            .get(name)
            .copied()
            .unwrap_or(self.auto_start_language_servers)
    }

    fn get_or_insert_language_server(
        &mut self,
        worktree_handle: &Entity<Worktree>,
        delegate: Arc<LocalLspAdapterDelegate>,
        disposition: &Arc<LaunchDisposition>,
        language_name: &LanguageName,
        start_mode: LanguageServerStartMode,
        cx: &mut App,
    ) -> Option<LanguageServerId> {
        let key = LanguageServerSeed {
            worktree_id: worktree_handle.read(cx).id(),
            name: disposition.server_name.clone(),
            settings: LanguageServerSeedSettings {
                binary: disposition.settings.binary.clone(),
                initialization_options: disposition.settings.initialization_options.clone(),
            },
            toolchain: disposition.toolchain.clone(),
        };
        if start_mode == LanguageServerStartMode::Explicit {
            self.language_server_start_overrides
                .insert(key.name.clone(), true);
        }
        if let Some(state) = self.language_server_ids.get_mut(&key) {
            state.project_roots.insert(disposition.path.path.clone());
            Some(state.id)
        } else {
            if start_mode == LanguageServerStartMode::Automatic
                && !self.can_start_language_server(&key.name)
            {
                return None;
            }
            let adapter = self
                .languages
                .lsp_adapters(language_name)
                .into_iter()
                .find(|adapter| adapter.name() == disposition.server_name)
                .expect("To find LSP adapter");
            let new_language_server_id = self.start_language_server(
                worktree_handle,
                delegate,
                adapter,
                disposition.settings.clone(),
                key.clone(),
                language_name.clone(),
                cx,
            );
            if let Some(state) = self.language_server_ids.get_mut(&key) {
                state.project_roots.insert(disposition.path.path.clone());
            } else {
                debug_assert!(
                    false,
                    "Expected `start_language_server` to ensure that `key` exists in a map"
                );
            }
            Some(new_language_server_id)
        }
    }

    fn update_binary_status(&self, server_name: LanguageServerName, status: BinaryStatus) {
        self.languages.update_lsp_binary_status_for_entity(
            self.weak.entity_id(),
            server_name,
            status,
        );
    }

    fn start_language_server(
        &mut self,
        worktree_handle: &Entity<Worktree>,
        delegate: Arc<LocalLspAdapterDelegate>,
        adapter: Arc<CachedLspAdapter>,
        settings: Arc<LspSettings>,
        key: LanguageServerSeed,
        language_name: LanguageName,
        cx: &mut App,
    ) -> LanguageServerId {
        let worktree = worktree_handle.read(cx);

        let worktree_id = worktree.id();
        let worktree_abs_path = worktree.abs_path();
        let toolchain = key.toolchain.clone();
        let override_options = settings.initialization_options.clone();

        let stderr_capture = Arc::new(Mutex::new(Some(String::new())));

        let server_id = self.languages.next_language_server_id();
        log::trace!(
            "attempting to start language server {:?}, path: {worktree_abs_path:?}, id: {server_id}",
            adapter.name.0
        );

        let wait_until_worktree_trust =
            TrustedWorktrees::try_get_global(cx).and_then(|trusted_worktrees| {
                let can_trust = trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.can_trust(&self.worktree_store, worktree_id, cx)
                });
                if can_trust {
                    self.restricted_worktrees_tasks.remove(&worktree_id);
                    None
                } else {
                    match self.restricted_worktrees_tasks.entry(worktree_id) {
                        hash_map::Entry::Occupied(o) => Some(o.get().1.clone()),
                        hash_map::Entry::Vacant(v) => {
                            let (mut tx, rx) = watch::channel::<bool>();
                            let lsp_store = self.weak.clone();
                            let subscription = cx.subscribe(&trusted_worktrees, move |_, e, cx| {
                                if let TrustedWorktreesEvent::Trusted(_, trusted_paths) = e {
                                    if trusted_paths.contains(&PathTrust::Worktree(worktree_id)) {
                                        tx.blocking_send(true).ok();
                                        lsp_store
                                            .update(cx, |lsp_store, _| {
                                                if let Some(local_lsp_store) =
                                                    lsp_store.as_local_mut()
                                                {
                                                    local_lsp_store
                                                        .restricted_worktrees_tasks
                                                        .remove(&worktree_id);
                                                }
                                            })
                                            .ok();
                                    }
                                }
                            });
                            v.insert((subscription, rx.clone()));
                            Some(rx)
                        }
                    }
                }
            });
        let update_binary_status = wait_until_worktree_trust.is_none();

        let binary = self.get_language_server_binary(
            worktree_abs_path.clone(),
            adapter.clone(),
            settings,
            toolchain.clone(),
            delegate.clone(),
            true,
            wait_until_worktree_trust,
            cx,
        );
        let pending_workspace_folders = Arc::<Mutex<BTreeSet<Uri>>>::default();

        let pending_server = cx.spawn({
            let adapter = adapter.clone();
            let server_name = adapter.name.clone();
            let stderr_capture = stderr_capture.clone();
            #[cfg(any(test, feature = "test-support"))]
            let lsp_store = self.weak.clone();
            let pending_workspace_folders = pending_workspace_folders.clone();
            async move |cx| {
                let binary = binary.await?;
                #[cfg(any(test, feature = "test-support"))]
                if let Some(server) = lsp_store
                    .update(&mut cx.clone(), |this, cx| {
                        this.languages.create_fake_language_server(
                            server_id,
                            &server_name,
                            binary.clone(),
                            &mut cx.to_async(),
                        )
                    })
                    .ok()
                    .flatten()
                {
                    return Ok(server);
                }

                let code_action_kinds = adapter.code_action_kinds();
                lsp::LanguageServer::new(
                    stderr_capture,
                    server_id,
                    server_name,
                    binary,
                    &worktree_abs_path,
                    code_action_kinds,
                    Some(pending_workspace_folders),
                    cx,
                )
            }
        });

        let startup = {
            let server_name = adapter.name.0.clone();
            let delegate = delegate as Arc<dyn LspAdapterDelegate>;
            let key = key.clone();
            let adapter = adapter.clone();
            let lsp_store = self.weak.clone();
            let pending_workspace_folders = pending_workspace_folders.clone();
            let pull_diagnostics = ProjectSettings::get_global(cx)
                .diagnostics
                .lsp_pull_diagnostics
                .enabled;
            let settings_location = SettingsLocation {
                worktree_id,
                path: RelPath::empty(),
            };
            let augments_syntax_tokens = AllLanguageSettings::get(Some(settings_location), cx)
                .language(Some(settings_location), Some(&language_name), cx)
                .semantic_tokens
                .use_tree_sitter();
            cx.spawn(async move |cx| {
                let result = async {
                    let language_server = pending_server.await?;

                    let workspace_config = Self::workspace_configuration_for_adapter(
                        adapter.adapter.clone(),
                        &delegate,
                        toolchain,
                        None,
                        cx,
                    )
                    .await?;

                    let mut initialization_options = Self::initialization_options_for_adapter(
                        adapter.adapter.clone(),
                        &delegate,
                        cx,
                    )
                    .await?;

                    match (&mut initialization_options, override_options) {
                        (Some(initialization_options), Some(override_options)) => {
                            merge_json_value_into(override_options, initialization_options);
                        }
                        (None, override_options) => initialization_options = override_options,
                        _ => {}
                    }

                    let initialization_params = cx.update(|cx| {
                        let mut params = language_server.default_initialize_params(
                            pull_diagnostics,
                            augments_syntax_tokens,
                            cx,
                        );
                        params.initialization_options = initialization_options;
                        adapter.adapter.prepare_initialize_params(params, cx)
                    })?;

                    Self::setup_lsp_messages(
                        lsp_store.clone(),
                        &language_server,
                        delegate.clone(),
                        adapter.clone(),
                    );

                    let did_change_configuration_params = lsp::DidChangeConfigurationParams {
                        settings: workspace_config,
                    };
                    let language_server = cx
                        .update(|cx| {
                            let request_timeout = ProjectSettings::get_global(cx)
                                .global_lsp_settings
                                .get_request_timeout();

                            language_server.initialize(
                                initialization_params,
                                Arc::new(did_change_configuration_params.clone()),
                                request_timeout,
                                cx,
                            )
                        })
                        .await
                        .inspect_err(|_| {
                            if let Some(lsp_store) = lsp_store.upgrade() {
                                lsp_store.update(cx, |lsp_store, cx| {
                                    lsp_store.cleanup_lsp_data(server_id);
                                    cx.emit(LspStoreEvent::LanguageServerRemoved(server_id))
                                });
                            }
                        })?;

                    language_server.notify::<lsp::notification::DidChangeConfiguration>(
                        did_change_configuration_params,
                    )?;

                    anyhow::Ok(language_server)
                }
                .await;

                match result {
                    Ok(server) => {
                        lsp_store
                            .update(cx, |lsp_store, cx| {
                                lsp_store.insert_newly_running_language_server(
                                    adapter,
                                    server.clone(),
                                    server_id,
                                    key,
                                    language_name,
                                    pending_workspace_folders,
                                    cx,
                                );
                            })
                            .ok();
                        stderr_capture.lock().take();
                        Some(server)
                    }

                    Err(err) => {
                        let log = stderr_capture.lock().take().unwrap_or_default();
                        delegate.update_status(
                            adapter.name(),
                            BinaryStatus::Failed {
                                error: if log.is_empty() {
                                    format!("{err:#}")
                                } else {
                                    format!("{err:#}\n-- stderr --\n{log}")
                                },
                            },
                        );
                        log::error!(
                            "Failed to start language server {server_name:?}: {}",
                            redact_command(&format!("{err:?}"))
                        );
                        if !log.is_empty() {
                            log::error!("server stderr: {}", redact_command(&log));
                        }
                        None
                    }
                }
            })
        };
        let state = LanguageServerState::Starting {
            startup,
            pending_workspace_folders,
        };

        if update_binary_status {
            self.update_binary_status(adapter.name(), BinaryStatus::Starting);
        }

        self.language_servers.insert(server_id, state);
        self.language_server_ids
            .entry(key)
            .or_insert(UnifiedLanguageServer {
                id: server_id,
                project_roots: Default::default(),
            });
        server_id
    }

    fn get_language_server_binary(
        &self,
        worktree_abs_path: Arc<Path>,
        adapter: Arc<CachedLspAdapter>,
        settings: Arc<LspSettings>,
        toolchain: Option<Toolchain>,
        delegate: Arc<dyn LspAdapterDelegate>,
        allow_binary_download: bool,
        wait_until_worktree_trust: Option<watch::Receiver<bool>>,
        cx: &mut App,
    ) -> Task<Result<LanguageServerBinary>> {
        if let Some(settings) = &settings.binary
            && let Some(path) = settings.path.as_ref().map(PathBuf::from)
        {
            let settings = settings.clone();
            return cx.background_spawn(async move {
                if let Some(mut wait_until_worktree_trust) = wait_until_worktree_trust {
                    let already_trusted =  *wait_until_worktree_trust.borrow();
                    if !already_trusted {
                        log::info!(
                            "Waiting for worktree {worktree_abs_path:?} to be trusted, before starting language server {}",
                            adapter.name(),
                        );
                        while let Some(worktree_trusted) = wait_until_worktree_trust.recv().await {
                            if worktree_trusted {
                                break;
                            }
                        }
                        log::info!(
                            "Worktree {worktree_abs_path:?} is trusted, starting language server {}",
                            adapter.name(),
                        );
                    }
                    delegate.update_status(adapter.name(), BinaryStatus::Starting);
                }
                let mut env = delegate.shell_env().await;
                env.extend(settings.env.unwrap_or_default());

                Ok(LanguageServerBinary {
                    path: delegate.resolve_relative_path(path),
                    env: Some(env),
                    arguments: settings
                        .arguments
                        .unwrap_or_default()
                        .iter()
                        .map(Into::into)
                        .collect(),
                })
            });
        }

        #[cfg(any(test, feature = "test-support"))]
        if !adapter.adapter.is_extension() && self.languages.has_fake_lsp_server(&adapter.name) {
            let language_server_name = adapter.name.clone();
            return cx.spawn(async move |_| {
                if let Some(mut wait_until_worktree_trust) = wait_until_worktree_trust {
                    let already_trusted = *wait_until_worktree_trust.borrow();
                    if !already_trusted {
                        log::info!(
                            "Waiting for worktree {worktree_abs_path:?} to be trusted, before starting language server {language_server_name}",
                        );
                        while let Some(worktree_trusted) = wait_until_worktree_trust.recv().await {
                            if worktree_trusted {
                                break;
                            }
                        }
                        log::info!(
                            "Worktree {worktree_abs_path:?} is trusted, starting language server {language_server_name}",
                        );
                    }
                    delegate.update_status(
                        language_server_name.clone(),
                        BinaryStatus::Starting,
                    );
                }

                Ok(LanguageServerBinary {
                    path: PathBuf::from(format!("/fake/lsp/{language_server_name}")),
                    arguments: Vec::new(),
                    env: None,
                })
            });
        }

        if cfg!(any(test, feature = "test-support")) && !adapter.adapter.is_extension() {
            return Task::ready(Err(anyhow!(
                "language server binary lookup for {:?} is disabled in tests; register a fake language server or configure an explicit binary",
                adapter.name
            )));
        }

        let lsp_binary_options = LanguageServerBinaryOptions {
            allow_path_lookup: !settings
                .binary
                .as_ref()
                .and_then(|b| b.ignore_system_version)
                .unwrap_or_default(),
            allow_binary_download,
            pre_release: settings
                .fetch
                .as_ref()
                .and_then(|f| f.pre_release)
                .unwrap_or(false),
        };

        cx.spawn(async move |cx| {
            if let Some(mut wait_until_worktree_trust) = wait_until_worktree_trust {
                let already_trusted = *wait_until_worktree_trust.borrow();
                if !already_trusted {
                    log::info!(
                        "Waiting for worktree {worktree_abs_path:?} to be trusted, \
                        before starting language server {}",
                        adapter.name(),
                    );
                    while let Some(worktree_trusted) = wait_until_worktree_trust.recv().await {
                        if worktree_trusted {
                            break;
                        }
                    }
                    log::info!(
                        "Worktree {worktree_abs_path:?} is trusted, starting language server {}",
                        adapter.name(),
                    );
                }
            }

            let (existing_binary, maybe_download_binary) = adapter
                .clone()
                .get_language_server_command(delegate.clone(), toolchain, lsp_binary_options, cx)
                .await
                .await;

            delegate.update_status(adapter.name.clone(), BinaryStatus::None);

            let mut binary = match (existing_binary, maybe_download_binary) {
                (binary, None) => binary?,
                (Err(_), Some(downloader)) => downloader.await?,
                (Ok(existing_binary), Some(downloader)) => {
                    let mut download_timeout = cx
                        .background_executor()
                        .timer(SERVER_DOWNLOAD_TIMEOUT)
                        .fuse();
                    let mut downloader = downloader.fuse();
                    futures::select! {
                        _ = download_timeout => {
                            // Return existing binary and kick the existing work to the background.
                            cx.spawn(async move |_| downloader.await).detach();
                            Ok(existing_binary)
                        },
                        downloaded_or_existing_binary = downloader => {
                            // If download fails, this results in the existing binary.
                            downloaded_or_existing_binary
                        }
                    }?
                }
            };
            let mut shell_env = delegate.shell_env().await;

            shell_env.extend(binary.env.unwrap_or_default());

            if let Some(settings) = settings.binary.as_ref() {
                if let Some(arguments) = &settings.arguments {
                    binary.arguments = arguments.iter().map(Into::into).collect();
                }
                if let Some(env) = &settings.env {
                    shell_env.extend(env.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }

            binary.env = Some(shell_env);
            Ok(binary)
        })
    }

    fn setup_lsp_messages(
        lsp_store: WeakEntity<LspStore>,
        language_server: &LanguageServer,
        delegate: Arc<dyn LspAdapterDelegate>,
        adapter: Arc<CachedLspAdapter>,
    ) {
        let name = language_server.name();
        let server_id = language_server.server_id();
        language_server
            .on_notification::<lsp::notification::PublishDiagnostics, _>({
                let adapter = adapter.clone();
                let this = lsp_store.clone();
                move |mut params, cx| {
                    let adapter = adapter.clone();
                    if let Some(this) = this.upgrade() {
                        this.update(cx, |this, cx| {
                            adapter.process_diagnostics(&mut params, server_id);

                            this.merge_lsp_diagnostics(
                                DiagnosticSourceKind::Pushed,
                                vec![DocumentDiagnosticsUpdate {
                                    server_id,
                                    diagnostics: params,
                                    result_id: None,
                                    disk_based_sources: Cow::Borrowed(
                                        &adapter.disk_based_diagnostic_sources,
                                    ),
                                    registration_id: None,
                                }],
                                |_, diagnostic, _cx| match diagnostic.source_kind {
                                    DiagnosticSourceKind::Other | DiagnosticSourceKind::Pushed => {
                                        adapter.retain_old_diagnostic(diagnostic)
                                    }
                                    DiagnosticSourceKind::Pulled => true,
                                },
                                cx,
                            )
                            .log_err();
                        });
                    }
                }
            })
            .detach();
        language_server
            .on_request::<lsp::request::WorkspaceConfiguration, _, _>({
                let adapter = adapter.adapter.clone();
                let delegate = delegate.clone();
                let this = lsp_store.clone();
                move |params, cx| {
                    let adapter = adapter.clone();
                    let delegate = delegate.clone();
                    let this = this.clone();
                    let mut cx = cx.clone();
                    async move {
                        let toolchain_for_id = this
                            .update(&mut cx, |this, _| {
                                this.as_local()?.language_server_ids.iter().find_map(
                                    |(seed, value)| {
                                        (value.id == server_id).then(|| seed.toolchain.clone())
                                    },
                                )
                            })?
                            .context("Expected the LSP store to be in a local mode")?;

                        let mut scope_uri_to_workspace_config = BTreeMap::new();
                        for item in &params.items {
                            let scope_uri = item.scope_uri.clone();
                            let std::collections::btree_map::Entry::Vacant(new_scope_uri) =
                                scope_uri_to_workspace_config.entry(scope_uri.clone())
                            else {
                                // We've already queried workspace configuration of this URI.
                                continue;
                            };
                            let workspace_config = Self::workspace_configuration_for_adapter(
                                adapter.clone(),
                                &delegate,
                                toolchain_for_id.clone(),
                                scope_uri,
                                &mut cx,
                            )
                            .await?;
                            new_scope_uri.insert(workspace_config);
                        }

                        Ok(params
                            .items
                            .into_iter()
                            .filter_map(|item| {
                                let workspace_config =
                                    scope_uri_to_workspace_config.get(&item.scope_uri)?;
                                if let Some(section) = &item.section {
                                    Some(
                                        workspace_config
                                            .get(section)
                                            .cloned()
                                            .unwrap_or(serde_json::Value::Null),
                                    )
                                } else {
                                    Some(workspace_config.clone())
                                }
                            })
                            .collect())
                    }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::WorkspaceFoldersRequest, _, _>({
                let this = lsp_store.clone();
                move |_, cx| {
                    let this = this.clone();
                    let cx = cx.clone();
                    async move {
                        let Some(server) =
                            this.read_with(&cx, |this, _| this.language_server_for_id(server_id))?
                        else {
                            return Ok(None);
                        };
                        let root = server.workspace_folders();
                        Ok(Some(
                            root.into_iter()
                                .map(lsp::workspace_folder_for_uri)
                                .collect(),
                        ))
                    }
                }
            })
            .detach();
        // Even though we don't have handling for these requests, respond to them to
        // avoid stalling any language server like `gopls` which waits for a response
        // to these requests when initializing.
        language_server
            .on_request::<lsp::request::WorkDoneProgressCreate, _, _>({
                let this = lsp_store.clone();
                move |params, cx| {
                    let this = this.clone();
                    let mut cx = cx.clone();
                    async move {
                        this.update(&mut cx, |this, _| {
                            if let Some(status) = this.language_server_statuses.get_mut(&server_id)
                            {
                                status
                                    .progress_tokens
                                    .insert(ProgressToken::from_lsp(params.token));
                            }
                        })?;

                        Ok(())
                    }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::RegisterCapability, _, _>({
                let lsp_store = lsp_store.clone();
                move |params, cx| {
                    let lsp_store = lsp_store.clone();
                    let mut cx = cx.clone();
                    async move {
                        lsp_store.update(&mut cx, |lsp_store, cx| {
                            if lsp_store.as_local().is_some() {
                                lsp_store
                                    .register_server_capabilities(server_id, params, cx)
                                    .inspect_err(|error| log::error!("{error:#}"))
                            } else {
                                Ok(())
                            }
                        })?
                    }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::UnregisterCapability, _, _>({
                let lsp_store = lsp_store.clone();
                move |params, cx| {
                    let lsp_store = lsp_store.clone();
                    let mut cx = cx.clone();
                    async move {
                        lsp_store
                            .update(&mut cx, |lsp_store, cx| {
                                if lsp_store.as_local().is_some() {
                                    match lsp_store
                                        .unregister_server_capabilities(server_id, params, cx)
                                    {
                                        Ok(()) => {}
                                        Err(e) => {
                                            log::error!(
                                                "Failed to unregister server capabilities: {e:#}"
                                            );
                                        }
                                    }
                                }
                            })
                            .ok();
                        Ok(())
                    }
                }
            })
            .detach();

        language_server
            .on_request_with_contexts::<lsp::request::ApplyWorkspaceEdit, _, _>({
                let this = lsp_store.clone();
                move |params, contexts, cx| {
                    let mut cx = cx.clone();
                    let this = this.clone();
                    async move {
                        LocalLspStore::on_lsp_workspace_edit(
                            this.clone(),
                            params,
                            server_id,
                            contexts,
                            &mut cx,
                        )
                        .await
                    }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::InlayHintRefreshRequest, _, _>({
                let lsp_store = lsp_store.clone();
                move |(), cx| {
                    let lsp_store = lsp_store.clone();
                    let mut cx = cx.clone();
                    async move {
                        lsp_store.update(&mut cx, |lsp_store, cx| {
                            lsp_store.refresh_inlay_hints(server_id, cx);
                        })?;
                        Ok(())
                    }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::CodeLensRefresh, _, _>({
                let lsp_store = lsp_store.clone();
                move |(), cx| {
                    let result = lsp_store.update(cx, |lsp_store, cx| {
                        lsp_store.refresh_code_lens(Some(server_id), cx);
                    });
                    async move { result }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::SemanticTokensRefresh, _, _>({
                let lsp_store = lsp_store.clone();
                move |(), cx| {
                    let lsp_store = lsp_store.clone();
                    let mut cx = cx.clone();
                    async move {
                        lsp_store.update(&mut cx, |lsp_store, cx| {
                            lsp_store.refresh_semantic_tokens(server_id, cx);
                        })?;
                        Ok(())
                    }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::WorkspaceDiagnosticRefresh, _, _>({
                let this = lsp_store.clone();
                move |(), cx| {
                    let lsp_store = this.clone();
                    let mut cx = cx.clone();
                    async move {
                        lsp_store.update(&mut cx, |lsp_store, cx| {
                            lsp_store.pull_workspace_diagnostics(server_id);
                            lsp_store
                                .downstream_client
                                .as_ref()
                                .map(|(client, project_id)| {
                                    client.send(proto::PullWorkspaceDiagnostics {
                                        project_id: *project_id,
                                        server_id: server_id.to_proto(),
                                    })
                                })
                                .transpose()?;
                            // Respond before pulling: awaiting a round-trip to the same server
                            // here can deadlock servers that bound their request concurrency
                            // and await this response.
                            let _ =
                                lsp_store.pull_document_diagnostics_for_server(server_id, None, cx);
                            anyhow::Ok(())
                        })??;
                        Ok(())
                    }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::ShowMessageRequest, _, _>({
                let lsp_store = lsp_store.clone();
                let name = name.to_string();
                let adapter = adapter.clone();
                move |params, cx| {
                    let lsp_store = lsp_store.clone();
                    let name = name.to_string();
                    let adapter = adapter.clone();
                    let mut cx = cx.clone();
                    async move {
                        let actions = params.actions.unwrap_or_default();
                        let message = params.message.clone();
                        let (tx, rx) = async_channel::bounded::<MessageActionItem>(1);
                        let level = match params.typ {
                            lsp::MessageType::ERROR => PromptLevel::Critical,
                            lsp::MessageType::WARNING => PromptLevel::Warning,
                            _ => PromptLevel::Info,
                        };
                        let request = LanguageServerPromptRequest::new(
                            level,
                            params.message,
                            actions,
                            name.clone(),
                            tx,
                        );

                        lsp_store.update(&mut cx, |_, cx| {
                            cx.emit(LspStoreEvent::LanguageServerPrompt(request));
                        })?;
                        let response = rx.recv().await.ok();
                        if let Some(ref selected_action) = response {
                            let context = language::PromptResponseContext {
                                message,
                                selected_action: selected_action.clone(),
                            };
                            adapter.process_prompt_response(&context, &mut cx)
                        }

                        Ok(response)
                    }
                }
            })
            .detach();

        language_server
            .on_request::<lsp::request::ShowDocument, _, _>({
                let lsp_store = lsp_store.clone();
                move |params, cx| {
                    let lsp_store = lsp_store.clone();
                    let mut cx = cx.clone();
                    async move {
                        let (tx, rx) = async_channel::bounded(1);
                        let request = LanguageServerShowDocumentRequest {
                            uri: params.uri,
                            external: params.external.unwrap_or(false),
                            take_focus: params.take_focus.unwrap_or(false),
                            selection: params.selection,
                            response_channel: tx,
                        };
                        lsp_store.update(&mut cx, |_, cx| {
                            cx.emit(LspStoreEvent::LanguageServerShowDocument(request));
                        })?;
                        let success = rx.recv().await.unwrap_or(false);
                        Ok(lsp::ShowDocumentResult { success })
                    }
                }
            })
            .detach();

        language_server
            .on_notification::<lsp::notification::ShowMessage, _>({
                let this = lsp_store.clone();
                let name = name.to_string();
                move |params, cx| {
                    let this = this.clone();
                    let name = name.to_string();
                    let mut cx = cx.clone();

                    let (tx, _) = async_channel::bounded(1);
                    let level = match params.typ {
                        lsp::MessageType::ERROR => PromptLevel::Critical,
                        lsp::MessageType::WARNING => PromptLevel::Warning,
                        _ => PromptLevel::Info,
                    };
                    let request =
                        LanguageServerPromptRequest::new(level, params.message, vec![], name, tx);

                    let _ = this.update(&mut cx, |_, cx| {
                        cx.emit(LspStoreEvent::LanguageServerPrompt(request));
                    });
                }
            })
            .detach();

        let disk_based_diagnostics_progress_token =
            adapter.disk_based_diagnostics_progress_token.clone();

        language_server
            .on_notification::<lsp::notification::Progress, _>({
                let this = lsp_store.clone();
                move |params, cx| {
                    if let Some(this) = this.upgrade() {
                        this.update(cx, |this, cx| {
                            this.on_lsp_progress(
                                params,
                                server_id,
                                disk_based_diagnostics_progress_token.clone(),
                                cx,
                            );
                        });
                    }
                }
            })
            .detach();

        language_server
            .on_notification::<lsp::notification::LogMessage, _>({
                let this = lsp_store.clone();
                move |params, cx| {
                    if let Some(this) = this.upgrade() {
                        this.update(cx, |_, cx| {
                            cx.emit(LspStoreEvent::LanguageServerLog(
                                server_id,
                                LanguageServerLogType::Log(params.typ),
                                params.message,
                            ));
                        });
                    }
                }
            })
            .detach();

        language_server
            .on_notification::<lsp::notification::LogTrace, _>({
                let this = lsp_store.clone();
                move |params, cx| {
                    let mut cx = cx.clone();
                    if let Some(this) = this.upgrade() {
                        this.update(&mut cx, |_, cx| {
                            cx.emit(LspStoreEvent::LanguageServerLog(
                                server_id,
                                LanguageServerLogType::Trace {
                                    verbose_info: params.verbose,
                                },
                                params.message,
                            ));
                        });
                    }
                }
            })
            .detach();

        vue_language_server_ext::register_requests(lsp_store.clone(), language_server);
        json_language_server_ext::register_requests(lsp_store.clone(), language_server);
        rust_analyzer_ext::register_notifications(lsp_store.clone(), language_server);
        clangd_ext::register_notifications(lsp_store, language_server, adapter);
    }

    fn shutdown_language_servers_on_quit(&mut self) -> impl Future<Output = ()> + use<> {
        let shutdown_futures = self
            .language_servers
            .drain()
            .map(|(_, server_state)| Self::shutdown_server(server_state))
            .collect::<Vec<_>>();

        async move {
            join_all(shutdown_futures).await;
        }
    }

    async fn shutdown_server(server_state: LanguageServerState) -> anyhow::Result<()> {
        match server_state {
            LanguageServerState::Running { server, .. } => {
                if let Some(shutdown) = server.shutdown() {
                    shutdown.await;
                }
            }
            LanguageServerState::Starting { startup, .. } => {
                if let Some(server) = startup.await
                    && let Some(shutdown) = server.shutdown()
                {
                    shutdown.await;
                }
            }
        }
        Ok(())
    }

    fn language_servers_for_worktree(
        &self,
        worktree_id: WorktreeId,
    ) -> impl Iterator<Item = &Arc<LanguageServer>> {
        self.language_server_ids
            .iter()
            .filter_map(move |(seed, state)| {
                if seed.worktree_id != worktree_id {
                    return None;
                }

                if let Some(LanguageServerState::Running { server, .. }) =
                    self.language_servers.get(&state.id)
                {
                    Some(server)
                } else {
                    None
                }
            })
    }

    fn language_server_ids_for_project_path(
        &self,
        project_path: ProjectPath,
        language: &Language,
        cx: &mut App,
    ) -> Vec<LanguageServerId> {
        let Some(worktree) = self
            .worktree_store
            .read(cx)
            .worktree_for_id(project_path.worktree_id, cx)
        else {
            return Vec::new();
        };
        let delegate: Arc<dyn ManifestDelegate> =
            Arc::new(ManifestQueryDelegate::new(worktree.read(cx).snapshot()));

        self.lsp_tree
            .get(
                project_path,
                language.name(),
                language.manifest(),
                &delegate,
                cx,
            )
            .collect::<Vec<_>>()
    }

    fn language_server_ids_for_buffer(
        &self,
        buffer: &Buffer,
        cx: &mut App,
    ) -> Vec<LanguageServerId> {
        if let Some((file, language)) = File::from_dyn(buffer.file()).zip(buffer.language()) {
            let worktree_id = file.worktree_id(cx);

            let path: Arc<RelPath> = file
                .path()
                .parent()
                .map(Arc::from)
                .unwrap_or_else(|| file.path().clone());
            let worktree_path = ProjectPath { worktree_id, path };
            self.language_server_ids_for_project_path(worktree_path, language, cx)
        } else {
            Vec::new()
        }
    }

    fn server_pulls_workspace_diagnostics(&self, server_id: LanguageServerId) -> bool {
        match self.language_servers.get(&server_id) {
            Some(LanguageServerState::Running {
                workspace_diagnostics_refresh_tasks,
                ..
            }) => !workspace_diagnostics_refresh_tasks.is_empty(),
            _ => false,
        }
    }

    fn language_servers_for_buffer<'a>(
        &'a self,
        buffer: &Buffer,
        cx: &mut App,
    ) -> impl Iterator<Item = (&'a Arc<CachedLspAdapter>, &'a Arc<LanguageServer>)> + use<'a> {
        self.language_server_ids_for_buffer(buffer, cx)
            .into_iter()
            .filter_map(|server_id| match self.language_servers.get(&server_id)? {
                LanguageServerState::Running {
                    adapter, server, ..
                } => Some((adapter, server)),
                _ => None,
            })
    }

    async fn execute_code_action_kind_locally(
        lsp_store: WeakEntity<LspStore>,
        mut buffers: Vec<Entity<Buffer>>,
        kind: CodeActionKind,
        push_to_history: bool,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<ProjectTransaction> {
        // Do not allow multiple concurrent code actions requests for the
        // same buffer.
        lsp_store.update(cx, |this, cx| {
            let this = this.as_local_mut().unwrap();
            buffers.retain(|buffer| {
                this.buffers_being_formatted
                    .insert(buffer.read(cx).remote_id())
            });
        })?;
        let _cleanup = defer({
            let this = lsp_store.clone();
            let mut cx = cx.clone();
            let buffers = &buffers;
            move || {
                this.update(&mut cx, |this, cx| {
                    let this = this.as_local_mut().unwrap();
                    for buffer in buffers {
                        this.buffers_being_formatted
                            .remove(&buffer.read(cx).remote_id());
                    }
                })
                .ok();
            }
        });
        let mut project_transaction = ProjectTransaction::default();

        for buffer in &buffers {
            let adapters_and_servers = lsp_store.update(cx, |lsp_store, cx| {
                buffer.update(cx, |buffer, cx| {
                    lsp_store
                        .as_local()
                        .unwrap()
                        .language_servers_for_buffer(buffer, cx)
                        .map(|(adapter, lsp)| (adapter.clone(), lsp.clone()))
                        .collect::<Vec<_>>()
                })
            })?;
            for (_, language_server) in adapters_and_servers.iter() {
                let actions = Self::get_server_code_actions_from_action_kinds(
                    &lsp_store,
                    language_server.server_id(),
                    vec![kind.clone()],
                    buffer,
                    cx,
                )
                .await?;
                Self::execute_code_actions_on_server(
                    &lsp_store,
                    language_server,
                    buffer,
                    actions,
                    push_to_history,
                    &mut project_transaction,
                    cx,
                )
                .await?;
            }
        }
        Ok(project_transaction)
    }

    async fn format_locally(
        lsp_store: WeakEntity<LspStore>,
        mut buffers: Vec<FormattableBuffer>,
        push_to_history: bool,
        trigger: FormatTrigger,
        mut timeout: impl FusedFuture<Output = ()> + Unpin,
        logger: zlog::Logger,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<FormattedBuffers> {
        // Do not allow multiple concurrent formatting requests for the
        // same buffer.
        lsp_store.update(cx, |this, cx| {
            let this = this.as_local_mut().unwrap();
            buffers.retain(|buffer| {
                this.buffers_being_formatted
                    .insert(buffer.handle.read(cx).remote_id())
            });
        })?;

        let _cleanup = defer({
            let this = lsp_store.clone();
            let mut cx = cx.clone();
            let buffers = Vec::from_iter(buffers.iter().map(|buffer| buffer.handle.clone()));
            move || {
                this.update(&mut cx, |this, cx| {
                    let this = this.as_local_mut().unwrap();
                    for buffer in &buffers {
                        this.buffers_being_formatted
                            .remove(&buffer.read(cx).remote_id());
                    }
                })
                .ok();
            }
        });

        let mut project_transaction = ProjectTransaction::default();
        let mut format_error = None;

        for buffer in &mut buffers {
            zlog::debug!(
                logger =>
                "formatting buffer '{:?}'",
                buffer.abs_path.as_ref().unwrap_or(&PathBuf::from("unknown")).display()
            );
            if let Some(ranges) = &mut buffer.ranges {
                let version = &buffer.version;
                buffer.handle.read_with(cx, |buffer, _| {
                    retain_unedited_ranges(ranges, version, buffer)
                });
                if ranges.is_empty() {
                    zlog::info!(logger => "The selections were edited before formatting, skipping");
                    continue;
                }
            }
            // Create an empty transaction to hold all of the formatting edits.
            let formatting_transaction_id = buffer.handle.update(cx, |buffer, cx| {
                // ensure no transactions created while formatting are
                // grouped with the previous transaction in the history
                // based on the transaction group interval
                buffer.finalize_last_transaction();
                // A nested start also increments the depth, so it's ended before failing.
                let started = buffer.start_transaction();
                buffer.end_transaction(cx);
                started.context("transaction already open")?;
                let transaction_id = buffer.push_empty_transaction(cx.background_executor().now());
                buffer.finalize_last_transaction();
                anyhow::Ok(transaction_id)
            });
            let formatting_transaction_id = match formatting_transaction_id {
                Ok(formatting_transaction_id) => formatting_transaction_id,
                Err(error) => {
                    format_error.get_or_insert(error);
                    continue;
                }
            };

            let mut timed_out = false;
            let result = futures::select_biased! {
                result = Self::format_buffer_locally(
                    lsp_store.clone(),
                    buffer,
                    formatting_transaction_id,
                    trigger,
                    logger,
                    cx,
                )
                .fuse() => result,
                () = timeout => {
                    zlog::warn!(logger => "timed out waiting for formatting");
                    timed_out = true;
                    Ok(())
                }
            };

            buffer.handle.update(cx, |buffer, cx| {
                let Some(formatting_transaction) =
                    buffer.get_transaction(formatting_transaction_id).cloned()
                else {
                    zlog::warn!(logger => "no formatting transaction");
                    return;
                };
                let is_empty = formatting_transaction.edit_ids.is_empty();
                // An undone transaction stays on the redo stack, because Redo in a multibuffer may
                // refer to it. A client doesn't get it, because undoing it again would redo it.
                let is_undone = buffer.is_undone(formatting_transaction_id);
                if !is_undone && (is_empty || !push_to_history) {
                    zlog::trace!(logger => "forgetting format transaction");
                    buffer.forget_transaction(formatting_transaction_id);
                }
                if is_empty || is_undone && !push_to_history {
                    zlog::debug!(logger => "no changes to return after formatting");
                    return;
                }
                project_transaction
                    .0
                    .insert(cx.entity(), formatting_transaction);
            });

            // Keep formatting the remaining buffers on failure, surfacing the first error.
            // An edit during formatting isn't a failure.
            if let Err(error) = result
                && !error.is::<EditedWhileFormatting>()
            {
                format_error.get_or_insert(error);
            }
            if timed_out {
                break;
            }
        }

        Ok(FormattedBuffers {
            transaction: project_transaction,
            error: format_error,
        })
    }

    async fn format_buffer_locally(
        lsp_store: WeakEntity<LspStore>,
        buffer: &FormattableBuffer,
        formatting_transaction_id: clock::Lamport,
        trigger: FormatTrigger,
        logger: zlog::Logger,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let (adapters_and_servers, settings, request_timeout) =
            lsp_store.update(cx, |lsp_store, cx| {
                buffer.handle.update(cx, |buffer, cx| {
                    let adapters_and_servers =
                        if LocalLspStore::language_server_line_length_limit_exceeded(buffer, cx)
                            .is_some()
                        {
                            Vec::new()
                        } else {
                            lsp_store
                                .as_local()
                                .unwrap()
                                .language_servers_for_buffer(buffer, cx)
                                .map(|(adapter, lsp)| (adapter.clone(), lsp.clone()))
                                .collect::<Vec<_>>()
                        };
                    let settings = LanguageSettings::for_buffer(buffer, cx);
                    let request_timeout = ProjectSettings::get_global(cx)
                        .global_lsp_settings
                        .get_request_timeout();
                    (adapters_and_servers, settings, request_timeout)
                })
            })?;
        let had_existing_line_endings = buffer
            .handle
            .read_with(cx, |buffer, _| buffer.max_point().row > 0);

        // When formatting a selection, only the rows it spans may be touched.
        let selection_row_ranges = buffer.ranges.as_ref().map(|ranges| {
            buffer.handle.read_with(cx, |buffer, _cx| {
                let snapshot = buffer.snapshot();
                ranges
                    .iter()
                    .map(|range| selected_rows(range, &snapshot))
                    .collect::<Vec<_>>()
            })
        });

        // handle whitespace formatting
        if settings.remove_trailing_whitespace_on_save {
            zlog::trace!(logger => "removing trailing whitespace");
            let diff = buffer
                .handle
                .read_with(cx, |buffer, cx| {
                    buffer.remove_trailing_whitespace(selection_row_ranges.as_deref(), cx)
                })
                .await;
            extend_formatting_transaction(buffer, formatting_transaction_id, cx, |buffer, cx| {
                buffer.apply_diff(diff, cx);
            })?;
        }

        if settings.ensure_final_newline_on_save {
            zlog::trace!(logger => "ensuring final newline");
            let diff = buffer.handle.read_with(cx, |buffer, _cx| {
                buffer.ensure_final_newline(selection_row_ranges.as_deref())
            });
            extend_formatting_transaction(buffer, formatting_transaction_id, cx, |buffer, cx| {
                buffer.apply_diff(diff, cx);
            })?;
        }

        let line_ending_policy = match settings.line_ending {
            LineEndingSetting::Detect => None,
            LineEndingSetting::PreferLf => Some((LineEnding::Unix, true)),
            LineEndingSetting::PreferCrlf => Some((LineEnding::Windows, true)),
            LineEndingSetting::EnforceLf => Some((LineEnding::Unix, false)),
            LineEndingSetting::EnforceCrlf => Some((LineEnding::Windows, false)),
        };
        if let Some((desired_line_ending, preserve_existing)) = line_ending_policy {
            buffer.handle.update(cx, |buffer, cx| {
                if buffer.line_ending() == desired_line_ending {
                    return;
                }
                if preserve_existing && had_existing_line_endings {
                    zlog::trace!(
                        logger => "preserving existing line endings ({}) on save",
                        buffer.line_ending().label()
                    );
                    return;
                }
                zlog::trace!(logger => "normalizing line endings to {}", desired_line_ending.label());
                buffer.set_line_ending(desired_line_ending, cx);
            });
        }

        // Formatter for `code_actions_on_format` that runs before
        // the rest of the formatters
        let mut code_actions_on_format_formatters = None;
        let should_run_code_actions_on_format = !matches!(
            (trigger, &settings.format_on_save),
            (FormatTrigger::Save, &FormatOnSave::Off)
        );
        if should_run_code_actions_on_format {
            let have_code_actions_to_run_on_format = settings
                .code_actions_on_format
                .values()
                .any(|enabled| *enabled);
            if have_code_actions_to_run_on_format {
                zlog::trace!(logger => "going to run code actions on format");
                code_actions_on_format_formatters = Some(
                    settings
                        .code_actions_on_format
                        .iter()
                        .filter_map(|(action, enabled)| enabled.then_some(action))
                        .cloned()
                        .map(Formatter::CodeAction)
                        .collect::<Vec<_>>(),
                );
            }
        }

        let formatters = match (trigger, &settings.format_on_save) {
            (FormatTrigger::Save, FormatOnSave::Off) => &[],
            (FormatTrigger::Manual, _)
            | (
                FormatTrigger::Save,
                FormatOnSave::On
                | FormatOnSave::Modifications
                | FormatOnSave::ModificationsIfAvailable,
            ) => settings.formatter.as_ref(),
        };

        let formatters = code_actions_on_format_formatters
            .iter()
            .flatten()
            .chain(formatters);

        // Only explicitly configured formatters surface their failures;
        // auto-resolved ones stay silent so a missing optional tool
        // (e.g. prettier) does not warn on every save.
        let mut format_error = None;
        for formatter in formatters {
            let is_auto = formatter == &Formatter::Auto;
            let formatter = if is_auto {
                if settings.prettier.allowed {
                    zlog::trace!(logger => "Formatter set to auto: defaulting to prettier");
                    &Formatter::Prettier
                } else {
                    zlog::trace!(logger => "Formatter set to auto: defaulting to primary language server");
                    &Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current)
                }
            } else {
                formatter
            };
            if let Err(err) = Self::apply_formatter(
                formatter,
                &lsp_store,
                buffer,
                formatting_transaction_id,
                &adapters_and_servers,
                &settings,
                request_timeout,
                trigger,
                logger,
                cx,
            )
            .await
            {
                // Every later formatter would also see the edit, and it isn't a failure. A server
                // can also deny its request because of the edit.
                if err.is::<EditedWhileFormatting>()
                    || !should_log_lsp_response_error(&err)
                        && extend_formatting_transaction(
                            buffer,
                            formatting_transaction_id,
                            cx,
                            |_, _| {},
                        )
                        .is_err()
                {
                    break;
                }
                zlog::error!(logger => "Formatter failed, skipping: {err:#}");
                if !is_auto {
                    format_error.get_or_insert(err);
                }
            }
        }

        match format_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    async fn apply_formatter(
        formatter: &Formatter,
        lsp_store: &WeakEntity<LspStore>,
        buffer: &FormattableBuffer,
        formatting_transaction_id: clock::Lamport,
        adapters_and_servers: &[(Arc<CachedLspAdapter>, Arc<LanguageServer>)],
        settings: &LanguageSettings,
        request_timeout: Duration,
        trigger: FormatTrigger,
        logger: zlog::Logger,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<()> {
        // A formatter's edits are skipped after a concurrent edit, so don't run it.
        extend_formatting_transaction(buffer, formatting_transaction_id, cx, |_, _| {})?;
        match formatter {
            Formatter::None => {
                zlog::trace!(logger => "skipping formatter 'none'");
                return Ok(());
            }
            Formatter::Auto => {
                debug_panic!("Auto resolved above");
                return Ok(());
            }
            Formatter::Prettier => {
                let logger = zlog::scoped!(logger => "prettier");
                zlog::trace!(logger => "formatting");
                let _timer = zlog::time!(logger => "Formatting buffer via prettier");

                // When selection ranges are provided (via FormatSelections), we pass the
                // encompassing UTF-16 range to Prettier so it can scope its formatting.
                // After diffing, we filter the resulting edits to only keep those that
                // overlap with the original byte-level selection ranges.
                let (range_utf16, byte_ranges) = match buffer.ranges.as_ref() {
                    Some(ranges) if !ranges.is_empty() => {
                        let (utf16_range, byte_ranges) =
                            buffer.handle.read_with(cx, |buffer, _cx| {
                                let snapshot = buffer.snapshot();
                                let mut min_start_utf16 = OffsetUtf16(usize::MAX);
                                let mut max_end_utf16 = OffsetUtf16(0);
                                let mut byte_ranges = Vec::with_capacity(ranges.len());
                                for range in ranges {
                                    let start_utf16 = range.start.to_offset_utf16(&snapshot);
                                    let end_utf16 = range.end.to_offset_utf16(&snapshot);
                                    min_start_utf16.0 = min_start_utf16.0.min(start_utf16.0);
                                    max_end_utf16.0 = max_end_utf16.0.max(end_utf16.0);

                                    let start_byte = range.start.to_offset(&snapshot);
                                    let end_byte = range.end.to_offset(&snapshot);
                                    byte_ranges.push(start_byte..end_byte);
                                }
                                (min_start_utf16..max_end_utf16, byte_ranges)
                            });
                        (Some(utf16_range), Some(byte_ranges))
                    }
                    _ => (None, None),
                };

                let prettier = lsp_store.read_with(cx, |lsp_store, _cx| {
                    lsp_store.prettier_store().unwrap().downgrade()
                })?;
                let diff = prettier_store::format_with_prettier(
                    &prettier,
                    &buffer.handle,
                    range_utf16,
                    cx,
                )
                .await
                .transpose()?;
                let Some(mut diff) = diff else {
                    zlog::trace!(logger => "No changes");
                    return Ok(());
                };

                if let Some(byte_ranges) = byte_ranges {
                    diff.edits.retain(|(edit_range, _)| {
                        byte_ranges.iter().any(|selection_range| {
                            edit_range.start < selection_range.end
                                && edit_range.end > selection_range.start
                        })
                    });
                    if diff.edits.is_empty() {
                        zlog::trace!(logger => "No changes within selection");
                        return Ok(());
                    }
                }

                extend_formatting_transaction(
                    buffer,
                    formatting_transaction_id,
                    cx,
                    |buffer, cx| {
                        buffer.apply_diff(diff, cx);
                    },
                )?;
            }
            Formatter::External { command, arguments } => {
                let logger = zlog::scoped!(logger => "command");

                if buffer.ranges.is_some() {
                    zlog::debug!(logger => "External formatter does not support range formatting; skipping");
                    return Ok(());
                }

                zlog::trace!(logger => "formatting");
                let _timer = zlog::time!(logger => "Formatting buffer via external command");

                let diff =
                    Self::format_via_external_command(buffer, &command, arguments.as_deref(), cx)
                        .await
                        .with_context(|| {
                            format!("Failed to format buffer via external command: {}", command)
                        })?;
                let Some(diff) = diff else {
                    zlog::trace!(logger => "No changes");
                    return Ok(());
                };

                extend_formatting_transaction(
                    buffer,
                    formatting_transaction_id,
                    cx,
                    |buffer, cx| {
                        buffer.apply_diff(diff, cx);
                    },
                )?;
            }
            Formatter::LanguageServer(specifier) => {
                let logger = zlog::scoped!(logger => "language-server");
                zlog::trace!(logger => "formatting");
                let _timer = zlog::time!(logger => "Formatting buffer using language server");

                let Some(buffer_path_abs) = buffer.abs_path.as_ref() else {
                    zlog::warn!(logger => "Cannot format buffer that is not backed by a file on disk using language servers. Skipping");
                    return Ok(());
                };

                let adapter_and_server = match specifier {
                    settings::LanguageServerFormatterSpecifier::Specific { name } => {
                        adapters_and_servers
                            .iter()
                            .find(|(adapter, _)| adapter.name.0.as_ref() == name)
                            .cloned()
                    }
                    settings::LanguageServerFormatterSpecifier::Current => {
                        lsp_store.read_with(cx, |lsp_store, cx| {
                            lsp_store.as_local().and_then(|local| {
                                let buffer_snapshot = buffer.handle.read(cx);
                                let adapter_and_server = if buffer.ranges.is_some() {
                                    let range_formatter =
                                        adapters_and_servers.iter().find(|(adapter, server)| {
                                            buffer_supports_lsp_range_formatting(
                                                local,
                                                buffer_snapshot,
                                                adapter,
                                                server,
                                                cx,
                                            )
                                        });
                                    if range_formatter.is_some() {
                                        range_formatter
                                    } else if trigger == FormatTrigger::Save
                                        && settings.format_on_save
                                            == FormatOnSave::ModificationsIfAvailable
                                    {
                                        adapters_and_servers.iter().find(|(adapter, server)| {
                                            buffer_supports_lsp_formatting(
                                                local,
                                                buffer_snapshot,
                                                adapter,
                                                server,
                                                cx,
                                            )
                                        })
                                    } else {
                                        None
                                    }
                                } else {
                                    adapters_and_servers.iter().find(|(adapter, server)| {
                                        buffer_supports_lsp_formatting(
                                            local,
                                            buffer_snapshot,
                                            adapter,
                                            server,
                                            cx,
                                        ) || buffer_supports_lsp_range_formatting(
                                            local,
                                            buffer_snapshot,
                                            adapter,
                                            server,
                                            cx,
                                        )
                                    })
                                };
                                adapter_and_server.cloned()
                            })
                        })?
                    }
                };

                let Some((adapter, language_server)) = adapter_and_server else {
                    zlog::debug!(
                        logger =>
                        "No language server found to format buffer {buffer_path_abs:?}. Skipping",
                    );
                    return Ok(());
                };

                zlog::trace!(
                    logger =>
                    "Formatting buffer {buffer_path_abs:?} using language server {:?}",
                    language_server.name()
                );

                let edits = if let Some(ranges) = buffer.ranges.as_ref() {
                    zlog::trace!(logger => "formatting ranges");
                    let range_edits = Self::format_ranges_via_lsp(
                        &lsp_store,
                        buffer,
                        formatting_transaction_id,
                        ranges,
                        buffer_path_abs,
                        &adapter,
                        &language_server,
                        &settings,
                        cx,
                    )
                    .await
                    .context("Failed to format ranges via language server")?;

                    match range_edits {
                        Some(edits) => edits,
                        None => {
                            if trigger == FormatTrigger::Save
                                && settings.format_on_save == FormatOnSave::ModificationsIfAvailable
                            {
                                zlog::debug!(
                                    logger =>
                                    "Falling back to full format - LSP does not support range formatting"
                                );
                                Self::format_via_lsp(
                                    &lsp_store,
                                    &buffer.handle,
                                    buffer_path_abs,
                                    &adapter,
                                    &language_server,
                                    &settings,
                                    cx,
                                )
                                .await
                                .context("failed to format via language server")?
                            } else {
                                zlog::debug!(
                                    logger =>
                                    "Skipping range format - language server {:?} does not support range formatting",
                                    language_server.name()
                                );
                                Vec::new()
                            }
                        }
                    }
                } else {
                    zlog::trace!(logger => "formatting full");
                    Self::format_via_lsp(
                        &lsp_store,
                        &buffer.handle,
                        buffer_path_abs,
                        &adapter,
                        &language_server,
                        &settings,
                        cx,
                    )
                    .await
                    .context("failed to format via language server")?
                };

                if edits.is_empty() {
                    zlog::trace!(logger => "No changes");
                    return Ok(());
                }
                extend_formatting_transaction(
                    buffer,
                    formatting_transaction_id,
                    cx,
                    |buffer, cx| {
                        buffer.edit(edits, None, cx);
                    },
                )?;
            }
            Formatter::CodeAction(code_action_name) => {
                let logger = zlog::scoped!(logger => "code-actions");
                zlog::trace!(logger => "formatting");
                let _timer = zlog::time!(logger => "Formatting buffer using code actions");

                let Some(buffer_path_abs) = buffer.abs_path.as_ref() else {
                    zlog::warn!(logger => "Cannot format buffer that is not backed by a file on disk using code actions. Skipping");
                    return Ok(());
                };

                let code_action_kind: CodeActionKind = code_action_name.clone().into();
                zlog::trace!(logger => "Attempting to resolve code actions {:?}", &code_action_kind);

                let mut actions_and_servers = Vec::new();

                for (index, (_, language_server)) in adapters_and_servers.iter().enumerate() {
                    let actions_result = Self::get_server_code_actions_from_action_kinds(
                        &lsp_store,
                        language_server.server_id(),
                        vec![code_action_kind.clone()],
                        &buffer.handle,
                        cx,
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "Failed to resolve code action {:?} with language server {}",
                            code_action_kind,
                            language_server.name()
                        )
                    });
                    let Ok(actions) = actions_result else {
                        // note: it may be better to set result to the error and break formatters here
                        // but for now we try to execute the actions that we can resolve and skip the rest
                        zlog::error!(
                            logger =>
                            "Failed to resolve code action {:?} with language server {}",
                            code_action_kind,
                            language_server.name()
                        );
                        continue;
                    };
                    for action in actions {
                        actions_and_servers.push((action, index));
                    }
                }

                if actions_and_servers.is_empty() {
                    zlog::warn!(logger => "No code actions were resolved, continuing");
                    return Ok(());
                }

                // The server doesn't say which command an edit is for. When an edit can be a quick
                // fix's, skip the remaining actions, which would overwrite it because they were
                // computed before it.
                let mut skip_remaining = false;
                'actions: for (mut action, server_index) in actions_and_servers {
                    if skip_remaining {
                        zlog::info!(
                            logger =>
                            "Skipping the remaining code actions, which can overwrite a quick fix",
                        );
                        break;
                    }
                    let server = &adapters_and_servers[server_index].1;

                    let describe_code_action = |action: &CodeAction| {
                        format!(
                            "code action '{}' with title \"{}\" on server {}",
                            action
                                .lsp_action
                                .action_kind()
                                .unwrap_or("unknown".into())
                                .as_str(),
                            action.lsp_action.title(),
                            server.name(),
                        )
                    };

                    zlog::trace!(logger => "Executing {}", describe_code_action(&action));

                    let can_resolve_actions = lsp_store.update(cx, |lsp_store, cx| {
                        lsp_store.text_document_capability_matches_for_server(
                            &buffer.handle,
                            server.server_id(),
                            "textDocument/codeAction",
                            |capabilities| {
                                GetCodeActions::can_resolve_actions(
                                    capabilities.server_capabilities,
                                )
                            },
                            cx,
                        )
                    })?;
                    if let Err(err) = Self::try_resolve_code_action(
                        server,
                        &mut action,
                        can_resolve_actions,
                        request_timeout,
                    )
                    .await
                    {
                        zlog::error!(
                            logger =>
                            "Failed to resolve {}. Error: {}",
                            describe_code_action(&action),
                            err
                        );
                        continue;
                    }

                    if let Some(edit) = action.lsp_action.edit().cloned() {
                        // NOTE: code below duplicated from `Self::apply_workspace_edit`
                        // but filters out and logs warnings for code actions that require unreasonably
                        // difficult handling on our part, such as:
                        // - actions that create/delete/modify/rename files other than the one we are formatting
                        //   as we then would need to handle such changes correctly in the local history as well
                        //   as the remote history through the ProjectTransaction
                        // - actions with snippet edits, as these simply don't make sense in the context of a format request
                        // Supporting these actions is not impossible, but not supported as of yet.
                        if edit.changes.is_none() && edit.document_changes.is_none() {
                            zlog::trace!(
                                logger =>
                                "No changes for code action. Skipping {}",
                                describe_code_action(&action),
                            );
                            continue;
                        }

                        let mut operations = Vec::new();
                        if let Some(document_changes) = edit.document_changes {
                            match document_changes {
                                lsp::DocumentChanges::Edits(edits) => operations.extend(
                                    edits.into_iter().map(lsp::DocumentChangeOperation::Edit),
                                ),
                                lsp::DocumentChanges::Operations(ops) => operations = ops,
                            }
                        } else if let Some(changes) = edit.changes {
                            operations.extend(changes.into_iter().map(|(uri, edits)| {
                                lsp::DocumentChangeOperation::Edit(lsp::TextDocumentEdit {
                                    text_document: lsp::OptionalVersionedTextDocumentIdentifier {
                                        uri,
                                        version: None,
                                    },
                                    edits: edits.into_iter().map(Edit::Plain).collect(),
                                })
                            }));
                        }

                        let mut edits = Vec::with_capacity(operations.len());

                        if operations.is_empty() {
                            zlog::trace!(
                                logger =>
                                "No changes for code action. Skipping {}",
                                describe_code_action(&action),
                            );
                            continue;
                        }
                        for operation in operations {
                            let op = match operation {
                                lsp::DocumentChangeOperation::Edit(op) => op,
                                lsp::DocumentChangeOperation::Op(_) => {
                                    zlog::warn!(
                                        logger =>
                                        "Code actions which create, delete, or rename files are not supported on format. Skipping {}",
                                        describe_code_action(&action),
                                    );
                                    continue 'actions;
                                }
                            };
                            let Ok(file_path) = op.text_document.uri.to_file_path() else {
                                zlog::warn!(
                                    logger =>
                                    "Failed to convert URI '{:?}' to file path. Skipping {}",
                                    &op.text_document.uri,
                                    describe_code_action(&action),
                                );
                                continue 'actions;
                            };
                            if &file_path != buffer_path_abs {
                                zlog::warn!(
                                    logger =>
                                    "File path '{:?}' does not match buffer path '{:?}'. Skipping {}",
                                    file_path,
                                    buffer_path_abs,
                                    describe_code_action(&action),
                                );
                                continue 'actions;
                            }

                            let mut lsp_edits = Vec::new();
                            for edit in op.edits {
                                match edit {
                                    Edit::Plain(edit) => {
                                        if !lsp_edits.contains(&edit) {
                                            lsp_edits.push(edit);
                                        }
                                    }
                                    Edit::Annotated(edit) => {
                                        if !lsp_edits.contains(&edit.text_edit) {
                                            lsp_edits.push(edit.text_edit);
                                        }
                                    }
                                    Edit::Snippet(_) => {
                                        zlog::warn!(
                                            logger =>
                                            "Code actions which produce snippet edits are not supported during formatting. Skipping {}",
                                            describe_code_action(&action),
                                        );
                                        continue 'actions;
                                    }
                                }
                            }
                            let edits_result = lsp_store
                                .update(cx, |lsp_store, cx| {
                                    lsp_store.as_local_mut().unwrap().edits_from_lsp(
                                        &buffer.handle,
                                        lsp_edits,
                                        server.server_id(),
                                        op.text_document.version,
                                        cx,
                                    )
                                })?
                                .await;
                            let Ok(resolved_edits) = edits_result else {
                                zlog::warn!(
                                    logger =>
                                    "Failed to resolve edits from LSP for buffer {:?} while handling {}",
                                    buffer_path_abs.as_path(),
                                    describe_code_action(&action),
                                );
                                continue 'actions;
                            };
                            edits.extend(resolved_edits);
                        }

                        if edits.is_empty() {
                            zlog::warn!(logger => "No edits resolved from LSP");
                            continue;
                        }

                        extend_formatting_transaction(
                            buffer,
                            formatting_transaction_id,
                            cx,
                            |buffer, cx| {
                                zlog::trace!("Applying {} edits", edits.len());
                                buffer.edit(edits, None, cx);
                            },
                        )?;
                    }

                    let Some(command) = action.lsp_action.command() else {
                        continue;
                    };

                    let server_capabilities = server.capabilities();
                    let available_commands = server_capabilities
                        .execute_command_provider
                        .as_ref()
                        .map(|options| options.commands.as_slice())
                        .unwrap_or_default();
                    if !available_commands.contains(&command.command) {
                        zlog::warn!(
                            logger =>
                            "Cannot execute a command {} not listed in the language server capabilities of server {}",
                            command.command,
                            server.name(),
                        );
                        continue;
                    }

                    extend_formatting_transaction(
                        buffer,
                        formatting_transaction_id,
                        cx,
                        |_, _| {},
                    )?;
                    zlog::info!(logger => "Executing command {}", &command.command);

                    lsp_store.update(cx, |this, _| {
                        this.as_local_mut()
                            .unwrap()
                            .last_workspace_edits_by_language_server
                            .remove(&server.server_id());
                    })?;

                    let version = buffer.handle.read_with(cx, |buffer, _| buffer.version());
                    let command_edits = Arc::new(FormattingCommandEdits {
                        buffer: buffer.handle.downgrade(),
                        formatting_transaction_id,
                        formatted_version: Mutex::new(version.clone()),
                        edited_version: Mutex::new(version),
                        edit_count: AtomicUsize::new(0),
                    });
                    let (finished_tx, mut finished_rx) = barrier::channel();
                    let formatting_command = Arc::new(FormattingCommand {
                        edits: command_edits.clone(),
                        _finished: finished_tx,
                    });
                    let execute_command_result = server
                        .request_with_context::<lsp::request::ExecuteCommand>(
                            lsp::ExecuteCommandParams {
                                command: command.command.clone(),
                                arguments: command.arguments.clone().unwrap_or_default(),
                                ..Default::default()
                            },
                            request_timeout,
                            formatting_command,
                            DROPPED_FORMAT_COMMAND_TIMEOUT,
                        )
                        .await
                        .into_response();
                    // Wait for the command's requests that edit the buffer.
                    finished_rx.recv().await;
                    skip_remaining = command_edits.edit_count.load(atomic::Ordering::SeqCst) > 1;

                    if execute_command_result.is_err() {
                        zlog::error!(
                            logger =>
                            "Failed to execute command '{}' as part of {}",
                            &command.command,
                            describe_code_action(&action),
                        );
                        continue 'actions;
                    }

                    let mut project_transaction_command = lsp_store.update(cx, |this, _| {
                        this.as_local_mut()
                            .unwrap()
                            .last_workspace_edits_by_language_server
                            .remove(&server.server_id())
                            .unwrap_or_default()
                    })?;

                    if let Some(transaction) = project_transaction_command.0.remove(&buffer.handle)
                    {
                        zlog::trace!(
                            logger =>
                            "Successfully captured {} edits that resulted from command {}",
                            transaction.edit_ids.len(),
                            &command.command,
                        );
                        // The edits that can only be the command's already joined the format. This
                        // one can be a quick fix's, or was sent before the command, so the
                        // remaining code actions may not take it into account.
                        skip_remaining = true;
                        buffer.handle.update(cx, |buffer, _| {
                            // Undoing the format would redo an edit that was undone meanwhile.
                            if !buffer.is_undone(transaction.id) {
                                buffer
                                    .merge_transactions(transaction.id, formatting_transaction_id);
                            }
                        });
                    }

                    if project_transaction_command.0.is_empty() {
                        continue;
                    }

                    let mut extra_buffers = String::new();
                    for buffer in project_transaction_command.0.keys() {
                        buffer.read_with(cx, |b, cx| {
                            let Some(path) = b.project_path(cx) else {
                                return;
                            };

                            if !extra_buffers.is_empty() {
                                extra_buffers.push_str(", ");
                            }
                            extra_buffers.push_str(path.path.as_unix_str());
                        });
                    }
                    zlog::warn!(
                        logger =>
                        "Unexpected edits to buffers other than the buffer actively being formatted due to command {}. Impacted buffers: [{}].",
                        &command.command,
                        extra_buffers,
                    );
                    // NOTE: if this case is hit, the proper thing to do is to for each buffer, merge the extra transaction
                    // into the existing transaction in project_transaction if there is one, and if there isn't one in project_transaction,
                    // add it so it's included, and merge it into the format transaction when its created later
                }
            }
        }

        Ok(())
    }

    pub async fn format_ranges_via_lsp(
        this: &WeakEntity<LspStore>,
        buffer: &FormattableBuffer,
        formatting_transaction_id: clock::Lamport,
        ranges: &[Range<Anchor>],
        abs_path: &Path,
        adapter: &Arc<CachedLspAdapter>,
        language_server: &Arc<LanguageServer>,
        settings: &LanguageSettings,
        cx: &mut AsyncApp,
    ) -> Result<Option<Vec<(Range<Anchor>, Arc<str>)>>> {
        let buffer_handle = &buffer.handle;
        let range_formatting_supported = this.read_with(cx, |this, cx| {
            this.as_local().is_some_and(|local| {
                buffer_supports_lsp_range_formatting(
                    local,
                    buffer_handle.read(cx),
                    adapter,
                    language_server,
                    cx,
                )
            })
        })?;
        if !range_formatting_supported {
            log::debug!(
                "Skipping range formatting: language server {} does not support range formatting",
                language_server.name()
            );
            return Ok(None);
        }

        let uri = file_path_to_lsp_url(abs_path)?;
        let text_document = lsp::TextDocumentIdentifier::new(uri);

        let request_timeout = cx.update(|app| {
            ProjectSettings::get_global(app)
                .global_lsp_settings
                .get_request_timeout()
        });
        let lsp_edits = {
            let mut lsp_ranges = Vec::new();
            this.update(cx, |_this, cx| {
                // TODO(#22930): In the case of formatting multibuffer selections, this buffer may
                // not have been sent to the language server. This seems like a fairly systemic
                // issue, though, the resolution probably is not specific to formatting.
                //
                // TODO: Instead of using current snapshot, should use the latest snapshot sent to
                // LSP.
                let snapshot = buffer_handle.read(cx).snapshot();
                for range in ranges {
                    lsp_ranges.push(range_to_lsp(range.to_point_utf16(&snapshot))?);
                }
                anyhow::Ok(())
            })??;

            let mut edits = None::<Vec<lsp::TextEdit>>;
            for range in lsp_ranges {
                if edits.as_ref().is_some_and(|edits| {
                    edits
                        .iter()
                        .any(|kept| kept.range.start <= range.start && range.end <= kept.range.end)
                }) {
                    log::debug!(
                        "language server {}: skipping range formatting request for {range:?}: an earlier response already covers it",
                        language_server.name()
                    );
                    continue;
                }
                // The remaining ranges are stale after an edit.
                extend_formatting_transaction(buffer, formatting_transaction_id, cx, |_, _| {})?;
                if let Some(range_edits) = language_server
                    .request::<lsp::request::RangeFormatting>(
                        lsp::DocumentRangeFormattingParams {
                            text_document: text_document.clone(),
                            range,
                            options: lsp_command::lsp_formatting_options(settings),
                            work_done_progress_params: Default::default(),
                        },
                        request_timeout,
                    )
                    .await
                    .into_response()?
                {
                    let kept_edits = edits.get_or_insert_with(Vec::new);
                    let mut new_edits = Vec::new();
                    let mut overlaps_earlier_response = false;
                    for edit in range_edits {
                        let is_duplicate = kept_edits
                            .iter()
                            .any(|kept| kept.range == edit.range && kept.new_text == edit.new_text);
                        if is_duplicate {
                            continue;
                        }
                        if kept_edits
                            .iter()
                            .any(|kept| lsp_ranges_conflict(&edit.range, &kept.range))
                        {
                            overlaps_earlier_response = true;
                            break;
                        }
                        new_edits.push(edit);
                    }
                    if overlaps_earlier_response {
                        log::debug!(
                            "language server {} returned range formatting edits for {range:?} that overlap an earlier response and differ; dropping the whole response",
                            language_server.name()
                        );
                        continue;
                    }
                    let response_start = kept_edits.len();
                    let mut dropped_within_response = 0_usize;
                    for edit in new_edits {
                        if kept_edits[response_start..]
                            .iter()
                            .any(|kept| lsp_ranges_overlap(&edit.range, &kept.range))
                        {
                            dropped_within_response += 1;
                            continue;
                        }
                        kept_edits.push(edit);
                    }
                    if dropped_within_response > 0 {
                        log::debug!(
                            "language server {} returned overlapping edits within one range formatting response for {range:?}; dropped {dropped_within_response} later edit(s)",
                            language_server.name()
                        );
                    }
                }
            }
            edits
        };

        if let Some(lsp_edits) = lsp_edits {
            this.update(cx, |this, cx| {
                this.as_local_mut().unwrap().edits_from_lsp(
                    buffer_handle,
                    lsp_edits,
                    language_server.server_id(),
                    None,
                    cx,
                )
            })?
            .await
            .map(Some)
        } else {
            Ok(Some(Vec::with_capacity(0)))
        }
    }

    async fn format_via_lsp(
        this: &WeakEntity<LspStore>,
        buffer: &Entity<Buffer>,
        abs_path: &Path,
        adapter: &Arc<CachedLspAdapter>,
        language_server: &Arc<LanguageServer>,
        settings: &LanguageSettings,
        cx: &mut AsyncApp,
    ) -> Result<Vec<(Range<Anchor>, Arc<str>)>> {
        let logger = zlog::scoped!("lsp_format");
        zlog::debug!(logger => "Formatting via LSP");

        let uri = file_path_to_lsp_url(abs_path)?;
        let text_document = lsp::TextDocumentIdentifier::new(uri);

        let (formatting_supported, range_formatting_supported) =
            this.read_with(cx, |this, cx| match this.as_local() {
                Some(local) => {
                    let buffer = buffer.read(cx);
                    (
                        buffer_supports_lsp_formatting(local, buffer, adapter, language_server, cx),
                        buffer_supports_lsp_range_formatting(
                            local,
                            buffer,
                            adapter,
                            language_server,
                            cx,
                        ),
                    )
                }
                None => (false, false),
            })?;

        let request_timeout = cx.update(|app| {
            ProjectSettings::get_global(app)
                .global_lsp_settings
                .get_request_timeout()
        });

        let lsp_edits = if formatting_supported {
            let _timer = zlog::time!(logger => "format-full");
            let response = language_server
                .request::<lsp::request::Formatting>(
                    lsp::DocumentFormattingParams {
                        text_document,
                        options: lsp_command::lsp_formatting_options(settings),
                        work_done_progress_params: Default::default(),
                    },
                    request_timeout,
                )
                .await
                .into_response()?;

            let Some(edits) = response else {
                return Ok(vec![]);
            };

            let buffer_end =
                buffer.read_with(cx, |buffer, _| point_to_lsp(buffer.max_point_utf16()));
            let should_apply_diff_based_edits = edits.len() == 1
                && edits.first().is_some_and(|edit| {
                    edit.range == lsp::Range::new(lsp::Position::new(0, 0), buffer_end)
                });

            if should_apply_diff_based_edits {
                let Some(text_edit) = edits.into_iter().next() else {
                    return Ok(vec![]);
                };
                let diff = buffer
                    .update(cx, |buffer, cx| buffer.diff(text_edit.new_text, cx))
                    .await;
                Some(buffer.read_with(cx, |buffer, _| {
                    let rope = buffer.as_rope();
                    diff.edits
                        .into_iter()
                        .map(|(range, text)| TextEdit {
                            range: lsp::Range::new(
                                point_to_lsp(rope.offset_to_point_utf16(range.start)),
                                point_to_lsp(rope.offset_to_point_utf16(range.end)),
                            ),
                            new_text: text.to_string(),
                        })
                        .collect()
                }))
            } else {
                Some(edits).filter(|edits| !edits.is_empty())
            }
        } else if range_formatting_supported {
            let _timer = zlog::time!(logger => "format-range");
            let buffer_start = lsp::Position::new(0, 0);
            let buffer_end = buffer.read_with(cx, |b, _| point_to_lsp(b.max_point_utf16()));
            language_server
                .request::<lsp::request::RangeFormatting>(
                    lsp::DocumentRangeFormattingParams {
                        text_document: text_document.clone(),
                        range: lsp::Range::new(buffer_start, buffer_end),
                        options: lsp_command::lsp_formatting_options(settings),
                        work_done_progress_params: Default::default(),
                    },
                    request_timeout,
                )
                .await
                .into_response()?
        } else {
            None
        };

        if let Some(lsp_edits) = lsp_edits {
            this.update(cx, |this, cx| {
                this.as_local_mut().unwrap().edits_from_lsp(
                    buffer,
                    lsp_edits,
                    language_server.server_id(),
                    None,
                    cx,
                )
            })?
            .await
        } else {
            Ok(Vec::with_capacity(0))
        }
    }

    async fn format_via_external_command(
        buffer: &FormattableBuffer,
        command: &str,
        arguments: Option<&[String]>,
        cx: &mut AsyncApp,
    ) -> Result<Option<Diff>> {
        let working_dir_path = buffer.handle.update(cx, |buffer, cx| {
            let file = File::from_dyn(buffer.file())?;
            let worktree = file.worktree.read(cx);
            let mut worktree_path = worktree.abs_path().to_path_buf();
            if worktree.root_entry()?.is_file() {
                worktree_path.pop();
            }
            Some(worktree_path)
        });

        use util::command::Stdio;
        let mut child = util::command::new_command(command);

        if let Some(buffer_env) = buffer.env.as_ref() {
            child.envs(buffer_env);
        }

        if let Some(working_dir_path) = working_dir_path {
            child.current_dir(working_dir_path);
        }

        if let Some(arguments) = arguments {
            child.args(arguments.iter().map(|arg| {
                if let Some(buffer_abs_path) = buffer.abs_path.as_ref() {
                    arg.replace("{buffer_path}", &buffer_abs_path.to_string_lossy())
                } else {
                    arg.replace("{buffer_path}", "Untitled")
                }
            }));
        }

        let mut child = child
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdin = child.stdin.as_mut().context("failed to acquire stdin")?;
        let text = buffer
            .handle
            .read_with(cx, |buffer, _| buffer.as_rope().clone());
        for chunk in text.chunks() {
            stdin.write_all(chunk.as_bytes()).await?;
        }
        stdin.flush().await?;

        let output = child.output().await?;
        anyhow::ensure!(
            output.status.success(),
            "command failed with exit code {:?}:\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        let stdout = String::from_utf8(output.stdout)?;
        if stdout.is_empty() && !text.is_empty() {
            // Some formatters (e.g. `cargo fmt`) rewrite files on disk instead of
            // printing the formatted contents to stdout. Treating empty stdout as the
            // new buffer contents would erase the buffer, so leave it untouched.
            log::warn!(
                "External formatter `{command}` produced no output on stdout; leaving the buffer unchanged"
            );
            return Ok(None);
        }

        Ok(Some(
            buffer
                .handle
                .update(cx, |buffer, cx| buffer.diff(stdout, cx))
                .await,
        ))
    }

    async fn try_resolve_code_action(
        lang_server: &LanguageServer,
        action: &mut CodeAction,
        can_resolve: bool,
        request_timeout: Duration,
    ) -> anyhow::Result<()> {
        match &mut action.lsp_action {
            LspAction::Action(lsp_action) => {
                if !action.resolved
                    && can_resolve
                    && lsp_action.data.is_some()
                    && (lsp_action.command.is_none() || lsp_action.edit.is_none())
                {
                    **lsp_action = lang_server
                        .request::<lsp::request::CodeActionResolveRequest>(
                            *lsp_action.clone(),
                            request_timeout,
                        )
                        .await
                        .into_response()?;
                }
            }
            LspAction::CodeLens(lens) => {
                if !action.resolved && can_resolve {
                    *lens = lang_server
                        .request::<lsp::request::CodeLensResolve>(lens.clone(), request_timeout)
                        .await
                        .into_response()?;
                }
            }
            LspAction::Command(_) => {}
        }

        action.resolved = true;
        anyhow::Ok(())
    }

    fn initialize_buffer(&mut self, buffer_handle: &Entity<Buffer>, cx: &mut Context<LspStore>) {
        let buffer = buffer_handle.read(cx);

        let file = buffer.file().cloned();

        let Some(file) = File::from_dyn(file.as_ref()) else {
            return;
        };
        if !file.is_local() {
            return;
        }
        let path = ProjectPath::from_file(file, cx);
        let worktree_id = file.worktree_id(cx);
        let language = buffer.language().cloned();

        if let Some(diagnostics) = self.diagnostics.get(&worktree_id) {
            for (server_id, diagnostics) in
                diagnostics.get(file.path()).cloned().unwrap_or_default()
            {
                self.update_buffer_diagnostics(
                    buffer_handle,
                    server_id,
                    None,
                    None,
                    None,
                    Vec::new(),
                    diagnostics,
                    cx,
                )
                .log_err();
            }
        }
        let Some(language) = language else {
            return;
        };
        let Some(snapshot) = self
            .worktree_store
            .read(cx)
            .worktree_for_id(worktree_id, cx)
            .map(|worktree| worktree.read(cx).snapshot())
        else {
            return;
        };
        let delegate: Arc<dyn ManifestDelegate> = Arc::new(ManifestQueryDelegate::new(snapshot));

        for server_id in
            self.lsp_tree
                .get(path, language.name(), language.manifest(), &delegate, cx)
        {
            let Some((server, adapter)) =
                self.language_servers
                    .get(&server_id)
                    .and_then(|server_state| {
                        if let LanguageServerState::Running {
                            server, adapter, ..
                        } = server_state
                        {
                            Some((server.clone(), adapter.clone()))
                        } else {
                            None
                        }
                    })
            else {
                continue;
            };

            buffer_handle.update(cx, |buffer, cx| {
                buffer.set_completion_triggers(
                    server.server_id(),
                    completion_trigger_characters_for_buffer(
                        self,
                        server.server_id(),
                        &adapter,
                        buffer,
                        cx,
                    ),
                    cx,
                );
            });
        }
    }

    pub(crate) fn reset_buffer(&mut self, buffer: &Entity<Buffer>, old_file: &File, cx: &mut App) {
        buffer.update(cx, |buffer, cx| {
            let Some(language) = buffer.language() else {
                return;
            };
            let path = ProjectPath {
                worktree_id: old_file.worktree_id(cx),
                path: old_file.path.clone(),
            };
            for server_id in self.language_server_ids_for_project_path(path, language, cx) {
                buffer.update_diagnostics(server_id, DiagnosticSet::new([], buffer), cx);
                buffer.set_completion_triggers(server_id, Default::default(), cx);
            }
        });
    }

    fn update_buffer_diagnostics(
        &mut self,
        buffer: &Entity<Buffer>,
        server_id: LanguageServerId,
        registration_id: Option<Option<SharedString>>,
        result_id: Option<SharedString>,
        version: Option<i32>,
        new_diagnostics: Vec<DiagnosticEntry<Unclipped<PointUtf16>>>,
        reused_diagnostics: Vec<DiagnosticEntry<Unclipped<PointUtf16>>>,
        cx: &mut Context<LspStore>,
    ) -> Result<()> {
        fn compare_diagnostics(a: &Diagnostic, b: &Diagnostic) -> Ordering {
            Ordering::Equal
                .then_with(|| b.is_primary.cmp(&a.is_primary))
                .then_with(|| a.is_disk_based.cmp(&b.is_disk_based))
                .then_with(|| a.severity.cmp(&b.severity))
                .then_with(|| a.message.as_str().cmp(b.message.as_str()))
        }

        let mut diagnostics = Vec::with_capacity(new_diagnostics.len() + reused_diagnostics.len());
        diagnostics.extend(new_diagnostics.into_iter().map(|d| (true, d)));
        diagnostics.extend(reused_diagnostics.into_iter().map(|d| (false, d)));

        diagnostics.sort_unstable_by(|(_, a), (_, b)| {
            Ordering::Equal
                .then_with(|| a.range.start.cmp(&b.range.start))
                .then_with(|| b.range.end.cmp(&a.range.end))
                .then_with(|| compare_diagnostics(&a.diagnostic, &b.diagnostic))
        });

        let snapshot = self.buffer_snapshot_for_lsp_version(buffer, server_id, version, cx)?;

        let edits_since_save = std::cell::LazyCell::new(|| {
            let saved_version = buffer.read(cx).saved_version();
            Patch::new(snapshot.edits_since::<PointUtf16>(saved_version).collect())
        });

        let mut sanitized_diagnostics = Vec::with_capacity(diagnostics.len());

        for (new_diagnostic, entry) in diagnostics {
            // Some diagnostics are based on files on disk instead of buffers'
            // current contents. Adjust these diagnostics' ranges to reflect
            // any unsaved edits.
            // Do not alter the reused ones though, as their coordinates were stored as anchors
            // and were properly adjusted on reuse.
            let is_disk_based = new_diagnostic && entry.diagnostic.is_disk_based;
            let mut entry = entry.map_coordinates(|range| {
                let range = if is_disk_based {
                    Unclipped((*edits_since_save).old_to_new(range.start.0))
                        ..Unclipped((*edits_since_save).old_to_new(range.end.0))
                } else {
                    range.clone()
                };
                snapshot.clip_point_utf16(range.start, Bias::Left)
                    ..snapshot.clip_point_utf16(range.end, Bias::Right)
            });

            // Expand empty ranges by one codepoint. Only the diagnostic's own range is
            // widened: the related locations are reported back as the server framed them.
            if entry.range.start == entry.range.end {
                // This will be go to the next boundary when being clipped
                entry.range.end.column += 1;
                entry.range.end =
                    snapshot.clip_point_utf16(Unclipped(entry.range.end), Bias::Right);
                if entry.range.start == entry.range.end && entry.range.end.column > 0 {
                    entry.range.start.column -= 1;
                    entry.range.start =
                        snapshot.clip_point_utf16(Unclipped(entry.range.start), Bias::Left);
                }
            } else if entry.range.end == PointUtf16::new(entry.range.start.row + 1, 0) {
                // Some language servers (e.g. Python parsers reporting a missing `:`)
                // report a diagnostic whose range starts at the end of a line and ends
                // at the start of the next one. That range contains nothing but the
                // line terminator itself, so there is no glyph left to underline and
                // the diagnostic renders invisibly even though it's real. Only collapse
                // ranges that are exactly the terminator (checked via the precise end
                // position above) so genuinely multi-line diagnostics that merely start
                // at an end-of-line are left untouched.
                let line_end = snapshot.clip_point_utf16(
                    Unclipped(PointUtf16::new(entry.range.start.row, u32::MAX)),
                    Bias::Left,
                );
                if entry.range.start == line_end {
                    entry.range.end = entry.range.start;
                    if entry.range.start.column > 0 {
                        entry.range.start.column -= 1;
                        entry.range.start =
                            snapshot.clip_point_utf16(Unclipped(entry.range.start), Bias::Left);
                    }
                }
            }

            sanitized_diagnostics.push(entry);
        }
        drop(edits_since_save);

        let set = DiagnosticSet::new(sanitized_diagnostics, &snapshot);
        buffer.update(cx, |buffer, cx| {
            if let Some(registration_id) = registration_id {
                if let Some(abs_path) = File::from_dyn(buffer.file()).map(|f| f.abs_path(cx)) {
                    self.buffer_pull_diagnostics_result_ids
                        .entry(server_id)
                        .or_default()
                        .entry(registration_id)
                        .or_default()
                        .insert(abs_path, result_id);
                }
            }

            buffer.update_diagnostics(server_id, set, cx)
        });

        Ok(())
    }

    fn register_language_server_for_invisible_worktree(
        &mut self,
        worktree: &Entity<Worktree>,
        language_server_id: LanguageServerId,
        cx: &mut App,
    ) {
        let worktree = worktree.read(cx);
        let worktree_id = worktree.id();
        debug_assert!(!worktree.is_visible());
        let Some(mut origin_seed) = self
            .language_server_ids
            .iter()
            .find_map(|(seed, state)| (state.id == language_server_id).then(|| seed.clone()))
        else {
            return;
        };
        origin_seed.worktree_id = worktree_id;
        self.language_server_ids
            .entry(origin_seed)
            .or_insert_with(|| UnifiedLanguageServer {
                id: language_server_id,
                project_roots: Default::default(),
            });
    }

    fn language_server_line_length_limit_exceeded(buffer: &Buffer, cx: &App) -> Option<(u32, u32)> {
        let maximum_line_length = ProjectSettings::get_global(cx)
            .global_lsp_settings
            .max_buffer_line_length;
        let longest_line_length = buffer.text_snapshot().text_summary().longest_row_chars;
        (longest_line_length > maximum_line_length)
            .then_some((longest_line_length, maximum_line_length))
    }

    fn register_buffer_with_language_servers(
        &mut self,
        buffer_handle: &Entity<Buffer>,
        only_register_servers: HashSet<LanguageServerSelector>,
        start_mode: LanguageServerStartMode,
        cx: &mut Context<LspStore>,
    ) {
        let buffer = buffer_handle.read(cx);
        let buffer_id = buffer.remote_id();

        let Some(file) = File::from_dyn(buffer.file()) else {
            return;
        };
        if !file.is_local() {
            return;
        }

        let abs_path = file.abs_path(cx);
        if let Some((longest_line_length, maximum_line_length)) =
            Self::language_server_line_length_limit_exceeded(buffer, cx)
        {
            log::debug!(
                "not registering {} with language servers because its longest line has {} characters, exceeding the configured limit of {}",
                abs_path.display(),
                longest_line_length,
                maximum_line_length,
            );
            return;
        }
        let Some(uri) = file_path_to_lsp_url(&abs_path).log_err() else {
            return;
        };
        let initial_snapshot = buffer.text_snapshot();
        let worktree_id = file.worktree_id(cx);

        let Some(language) = buffer.language().cloned() else {
            return;
        };
        let path: Arc<RelPath> = file
            .path()
            .parent()
            .map(Arc::from)
            .unwrap_or_else(|| file.path().clone());
        let Some(worktree) = self
            .worktree_store
            .read(cx)
            .worktree_for_id(worktree_id, cx)
        else {
            return;
        };
        let language_name = language.name();
        let (delegate, servers) = self
            .reuse_existing_language_server(&self.lsp_tree, &worktree, &language_name, cx)
            .map(|(delegate, apply)| (delegate, apply(&mut self.lsp_tree)))
            .unwrap_or_else(|| {
                let lsp_delegate = LocalLspAdapterDelegate::from_local_lsp(self, &worktree, cx);
                let delegate: Arc<dyn ManifestDelegate> =
                    Arc::new(ManifestQueryDelegate::new(worktree.read(cx).snapshot()));

                let servers = self
                    .lsp_tree
                    .walk(
                        ProjectPath { worktree_id, path },
                        language.name(),
                        language.manifest(),
                        &delegate,
                        cx,
                    )
                    .collect::<Vec<_>>();
                (lsp_delegate, servers)
            });
        let servers_and_adapters = servers
            .into_iter()
            .filter_map(|server_node| {
                if !only_register_servers.is_empty() {
                    if let Some(server_id) = server_node.server_id()
                        && !only_register_servers.contains(&LanguageServerSelector::Id(server_id))
                    {
                        return None;
                    }
                    if let Some(name) = server_node.name()
                        && !only_register_servers.contains(&LanguageServerSelector::Name(name))
                    {
                        return None;
                    }
                }

                let server_id = server_node.server_id_or_init(|disposition| {
                    let path = &disposition.path;

                    {
                        let workspace_folder = workspace_folder_uri(worktree.read(cx), &path.path);

                        let server_id = self.get_or_insert_language_server(
                            &worktree,
                            delegate.clone(),
                            disposition,
                            &language_name,
                            start_mode,
                            cx,
                        )?;

                        if let Some(state) = self.language_servers.get(&server_id)
                            && let Some(workspace_folder) = workspace_folder
                        {
                            state.add_workspace_folder(workspace_folder);
                        };
                        Some(server_id)
                    }
                })?;
                let server_state = self.language_servers.get(&server_id)?;
                if let LanguageServerState::Running {
                    server, adapter, ..
                } = server_state
                {
                    Some((server.clone(), adapter.clone()))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        for (server, adapter) in servers_and_adapters {
            buffer_handle.update(cx, |buffer, cx| {
                buffer.set_completion_triggers(
                    server.server_id(),
                    completion_trigger_characters_for_buffer(
                        self,
                        server.server_id(),
                        &adapter,
                        buffer,
                        cx,
                    ),
                    cx,
                );
            });

            let snapshot = LspBufferSnapshot {
                version: 0,
                snapshot: initial_snapshot.clone(),
            };

            let mut registered = false;
            self.buffer_snapshots
                .entry(buffer_id)
                .or_default()
                .entry(server.server_id())
                .or_insert_with(|| {
                    registered = true;
                    server.register_buffer(
                        uri.clone(),
                        adapter.language_id(&language.name()),
                        0,
                        initial_snapshot.text_with_line_endings(),
                    );

                    vec![snapshot]
                });

            self.buffers_opened_in_servers
                .entry(buffer_id)
                .or_default()
                .insert(server.server_id());
            if registered {
                cx.emit(LspStoreEvent::LanguageServerUpdate {
                    language_server_id: server.server_id(),
                    name: None,
                    message: proto::update_language_server::Variant::RegisteredForBuffer(
                        proto::RegisteredForBuffer {
                            buffer_abs_path: abs_path.to_string_lossy().into_owned(),
                            buffer_id: buffer_id.to_proto(),
                        },
                    ),
                });
            }
        }
    }

    fn reuse_existing_language_server<'lang_name>(
        &self,
        server_tree: &LanguageServerTree,
        worktree: &Entity<Worktree>,
        language_name: &'lang_name LanguageName,
        cx: &mut App,
    ) -> Option<(
        Arc<LocalLspAdapterDelegate>,
        impl FnOnce(&mut LanguageServerTree) -> Vec<LanguageServerTreeNode> + use<'lang_name>,
    )> {
        if worktree.read(cx).is_visible() {
            return None;
        }

        let worktree_store = self.worktree_store.read(cx);
        let servers = server_tree
            .instances
            .iter()
            .filter(|(worktree_id, _)| {
                worktree_store
                    .worktree_for_id(**worktree_id, cx)
                    .is_some_and(|worktree| worktree.read(cx).is_visible())
            })
            .flat_map(|(worktree_id, servers)| {
                servers
                    .roots
                    .values()
                    .flatten()
                    .map(move |(_, (server_node, server_languages))| {
                        (worktree_id, server_node, server_languages)
                    })
                    .filter(|(_, node, server_languages)| {
                        server_languages.contains(language_name)
                            && node
                                .id()
                                .is_some_and(|id| self.language_servers.contains_key(&id))
                    })
                    .map(|(worktree_id, server_node, _)| {
                        (
                            *worktree_id,
                            LanguageServerTreeNode::from(Arc::downgrade(server_node)),
                        )
                    })
            })
            .fold(HashMap::default(), |mut acc, (worktree_id, server_node)| {
                acc.entry(worktree_id)
                    .or_insert_with(Vec::new)
                    .push(server_node);
                acc
            })
            .into_values()
            .max_by_key(|servers| servers.len())?;

        let worktree_id = worktree.read(cx).id();
        let apply = move |tree: &mut LanguageServerTree| {
            for server_node in &servers {
                tree.register_reused(worktree_id, language_name.clone(), server_node.clone());
            }
            servers
        };

        let delegate = LocalLspAdapterDelegate::from_local_lsp(self, worktree, cx);
        Some((delegate, apply))
    }

    pub(crate) fn unregister_old_buffer_from_language_servers(
        &mut self,
        buffer: &Entity<Buffer>,
        old_file: &File,
        cx: &mut App,
    ) -> Vec<LanguageServerId> {
        let old_path = match old_file.as_local() {
            Some(local) => local.abs_path(cx),
            None => return Vec::new(),
        };

        let Ok(file_url) = lsp::Uri::from_file_path(old_path.as_path()) else {
            return Vec::new();
        };
        self.unregister_buffer_from_language_servers(buffer, &file_url, cx)
    }

    pub(crate) fn unregister_buffer_from_language_servers(
        &mut self,
        buffer: &Entity<Buffer>,
        file_url: &lsp::Uri,
        cx: &mut App,
    ) -> Vec<LanguageServerId> {
        let abs_path = file_url.to_file_path().ok();
        buffer.update(cx, |buffer, cx| {
            let buffer_id = buffer.remote_id();
            let mut snapshots = self.buffer_snapshots.remove(&buffer_id);

            let mut detached_servers = Vec::new();
            for (_, language_server) in self.language_servers_for_buffer(buffer, cx) {
                let server_id = language_server.server_id();
                if snapshots
                    .as_mut()
                    .is_some_and(|map| map.remove(&server_id).is_some())
                {
                    language_server.unregister_buffer(file_url.clone());
                    detached_servers.push(server_id);
                }
            }

            for &server_id in &detached_servers {
                buffer.set_completion_triggers(server_id, Default::default(), cx);
                if let Some(opened_in_servers) = self.buffers_opened_in_servers.get_mut(&buffer_id)
                {
                    opened_in_servers.remove(&server_id);
                }
                if let Some(abs_path) = &abs_path
                    && let Some(result_ids) =
                        self.buffer_pull_diagnostics_result_ids.get_mut(&server_id)
                {
                    for result_ids in result_ids.values_mut() {
                        result_ids.remove(abs_path);
                    }
                }
            }

            detached_servers
        })
    }

    fn buffer_snapshot_for_lsp_version(
        &mut self,
        buffer: &Entity<Buffer>,
        server_id: LanguageServerId,
        version: Option<i32>,
        cx: &App,
    ) -> Result<TextBufferSnapshot> {
        const OLD_VERSIONS_TO_RETAIN: i32 = 10;

        if let Some(version) = version {
            let buffer_id = buffer.read(cx).remote_id();
            let snapshots = if let Some(snapshots) = self
                .buffer_snapshots
                .get_mut(&buffer_id)
                .and_then(|m| m.get_mut(&server_id))
            {
                snapshots
            } else if version == 0 {
                // Some language servers report version 0 even if the buffer hasn't been opened yet.
                // We detect this case and treat it as if the version was `None`.
                return Ok(buffer.read(cx).text_snapshot());
            } else {
                anyhow::bail!("no snapshots found for buffer {buffer_id} and server {server_id}");
            };

            let found_snapshot = snapshots
                    .binary_search_by_key(&version, |e| e.version)
                    .map(|ix| snapshots[ix].snapshot.clone())
                    .map_err(|_| {
                        anyhow!("snapshot not found for buffer {buffer_id} server {server_id} at version {version}")
                    })?;

            snapshots.retain(|snapshot| snapshot.version + OLD_VERSIONS_TO_RETAIN >= version);
            Ok(found_snapshot)
        } else {
            Ok((buffer.read(cx)).text_snapshot())
        }
    }

    async fn get_server_code_actions_from_action_kinds(
        lsp_store: &WeakEntity<LspStore>,
        language_server_id: LanguageServerId,
        code_action_kinds: Vec<lsp::CodeActionKind>,
        buffer: &Entity<Buffer>,
        cx: &mut AsyncApp,
    ) -> Result<Vec<CodeAction>> {
        let actions = lsp_store
            .update(cx, move |this, cx| {
                let request = GetCodeActions {
                    range: text::Anchor::min_max_range_for_buffer(buffer.read(cx).remote_id()),
                    kinds: Some(code_action_kinds),
                };
                let server = LanguageServerToQuery::Other(language_server_id);
                this.request_lsp(buffer.clone(), server, request, cx)
            })?
            .await?;
        Ok(actions)
    }

    pub async fn execute_code_actions_on_server(
        lsp_store: &WeakEntity<LspStore>,
        language_server: &Arc<LanguageServer>,
        buffer: &Entity<Buffer>,
        actions: Vec<CodeAction>,
        push_to_history: bool,
        project_transaction: &mut ProjectTransaction,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<()> {
        let request_timeout = cx.update(|app| {
            ProjectSettings::get_global(app)
                .global_lsp_settings
                .get_request_timeout()
        });
        let server_id = language_server.server_id();
        let can_resolve_actions = lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.text_document_capability_matches_for_server(
                buffer,
                server_id,
                "textDocument/codeAction",
                |capabilities| {
                    GetCodeActions::can_resolve_actions(capabilities.server_capabilities)
                },
                cx,
            )
        })?;

        for mut action in actions {
            Self::try_resolve_code_action(
                language_server,
                &mut action,
                can_resolve_actions,
                request_timeout,
            )
            .await
            .context("resolving a formatting code action")?;

            if let Some(edit) = action.lsp_action.edit() {
                if edit.changes.is_none() && edit.document_changes.is_none() {
                    continue;
                }

                let new = Self::deserialize_workspace_edit(
                    lsp_store.upgrade().context("project dropped")?,
                    edit.clone(),
                    push_to_history,
                    language_server.clone(),
                    cx,
                )
                .await?;
                project_transaction.0.extend(new.0);
            }

            let Some(command) = action.lsp_action.command() else {
                continue;
            };

            let server_capabilities = language_server.capabilities();
            let available_commands = server_capabilities
                .execute_command_provider
                .as_ref()
                .map(|options| options.commands.as_slice())
                .unwrap_or_default();
            if !available_commands.contains(&command.command) {
                log::warn!(
                    "Cannot execute a command {} not listed in the language server capabilities",
                    command.command
                );
                continue;
            }

            lsp_store.update(cx, |lsp_store, _| {
                if let LspStoreMode::Local(mode) = &mut lsp_store.mode {
                    mode.last_workspace_edits_by_language_server
                        .remove(&language_server.server_id());
                }
            })?;

            language_server
                .request_with_context::<lsp::request::ExecuteCommand>(
                    lsp::ExecuteCommandParams {
                        command: command.command.clone(),
                        arguments: command.arguments.clone().unwrap_or_default(),
                        ..Default::default()
                    },
                    request_timeout,
                    Arc::new(UserCommand),
                    Duration::ZERO,
                )
                .await
                .into_response()
                .context("execute command")?;

            lsp_store.update(cx, |this, _| {
                if let LspStoreMode::Local(mode) = &mut this.mode {
                    project_transaction.0.extend(
                        mode.last_workspace_edits_by_language_server
                            .remove(&language_server.server_id())
                            .unwrap_or_default()
                            .0,
                    )
                }
            })?;
        }
        Ok(())
    }

    pub async fn deserialize_text_edits(
        this: Entity<LspStore>,
        buffer_to_edit: Entity<Buffer>,
        edits: Vec<lsp::TextEdit>,
        push_to_history: bool,
        preserved_line_cursor: Option<PointUtf16>,
        _: Arc<CachedLspAdapter>,
        language_server: Arc<LanguageServer>,
        cx: &mut AsyncApp,
    ) -> Result<Option<Transaction>> {
        let (edits, version) = this.update(cx, |this, cx| {
            let version = buffer_to_edit.read(cx).version();
            let edits = this
                .as_local_mut()
                .unwrap()
                .edits_from_lsp_with_preserved_blank_line(
                    &buffer_to_edit,
                    edits,
                    language_server.server_id(),
                    None,
                    preserved_line_cursor,
                    cx,
                );
            (edits, version)
        });
        let edits = edits.await?;

        let transaction = buffer_to_edit.update(cx, |buffer, cx| {
            if preserved_line_cursor.is_some() && buffer.version() != version {
                return None;
            }
            buffer.finalize_last_transaction();
            buffer.start_transaction();
            for (range, text) in edits {
                buffer.edit([(range, text)], None, cx);
            }

            if buffer.end_transaction(cx).is_some() {
                let transaction = buffer.finalize_last_transaction().unwrap().clone();
                if !push_to_history {
                    buffer.forget_transaction(transaction.id);
                }
                Some(transaction)
            } else {
                None
            }
        });

        Ok(transaction)
    }

    pub fn edits_from_lsp(
        &mut self,
        buffer: &Entity<Buffer>,
        lsp_edits: impl 'static + Send + IntoIterator<Item = lsp::TextEdit>,
        server_id: LanguageServerId,
        version: Option<i32>,
        cx: &mut Context<LspStore>,
    ) -> Task<Result<Vec<(Range<Anchor>, Arc<str>)>>> {
        self.edits_from_lsp_with_preserved_blank_line(
            buffer, lsp_edits, server_id, version, None, cx,
        )
    }

    fn edits_from_lsp_with_preserved_blank_line(
        &mut self,
        buffer: &Entity<Buffer>,
        lsp_edits: impl 'static + Send + IntoIterator<Item = lsp::TextEdit>,
        server_id: LanguageServerId,
        version: Option<i32>,
        preserved_line_cursor: Option<PointUtf16>,
        cx: &mut Context<LspStore>,
    ) -> Task<Result<Vec<(Range<Anchor>, Arc<str>)>>> {
        let snapshot = self.buffer_snapshot_for_lsp_version(buffer, server_id, version, cx);
        cx.background_spawn(async move {
            let snapshot = snapshot?;
            let mut lsp_edits = lsp_edits
                .into_iter()
                .map(|mut edit| {
                    LineEnding::normalize(&mut edit.new_text);
                    (range_from_lsp(edit.range), edit.new_text)
                })
                .collect::<Vec<_>>();

            lsp_edits.sort_by_key(|(range, _)| (range.start, range.end));

            let preserved_line_cursor = preserved_line_cursor.filter(|_| {
                lsp_edits.iter().all(|(range, _)| {
                    snapshot.clip_point_utf16(range.start, Bias::Left) == range.start.0
                        && snapshot.clip_point_utf16(range.end, Bias::Left) == range.end.0
                })
            });
            let mut edits = preserved_line_cursor
                .and_then(|cursor| Self::cursor_line_edits(&snapshot, &mut lsp_edits, cursor))
                .unwrap_or_default();

            let mut lsp_edits = lsp_edits.into_iter().peekable();
            while let Some((range, mut new_text)) = lsp_edits.next() {
                // Clip invalid ranges provided by the language server.
                let mut range = snapshot.clip_point_utf16(range.start, Bias::Left)
                    ..snapshot.clip_point_utf16(range.end, Bias::Left);

                // Combine any LSP edits that are adjacent.
                //
                // Also, combine LSP edits that are separated from each other by only
                // a newline. This is important because for some code actions,
                // Rust-analyzer rewrites the entire buffer via a series of edits that
                // are separated by unchanged newline characters.
                //
                // In order for the diffing logic below to work properly, any edits that
                // cancel each other out must be combined into one.
                while let Some((next_range, next_text)) = lsp_edits.peek() {
                    if next_range.start.0 > range.end {
                        if next_range.start.0.row > range.end.row + 1
                            || next_range.start.0.column > 0
                            || snapshot.clip_point_utf16(
                                Unclipped(PointUtf16::new(range.end.row, u32::MAX)),
                                Bias::Left,
                            ) > range.end
                        {
                            break;
                        }
                        new_text.push('\n');
                    }
                    range.end = snapshot.clip_point_utf16(next_range.end, Bias::Left);
                    new_text.push_str(next_text);
                    lsp_edits.next();
                }

                // For multiline edits, perform a diff of the old and new text so that
                // we can identify the changes more precisely, preserving the locations
                // of any anchors positioned in the unchanged regions.
                if range.end.row > range.start.row {
                    let offset = range.start.to_offset(&snapshot);
                    let old_text = snapshot.text_for_range(range).collect::<String>();
                    let range_edits = language::text_diff(old_text.as_str(), &new_text);
                    edits.extend(range_edits.into_iter().map(|(range, replacement)| {
                        (
                            snapshot.anchor_after(offset + range.start)
                                ..snapshot.anchor_before(offset + range.end),
                            replacement,
                        )
                    }));
                } else if range.end == range.start {
                    let anchor = snapshot.anchor_after(range.start);
                    edits.push((anchor..anchor, new_text.into()));
                } else {
                    let edit_start = snapshot.anchor_after(range.start);
                    let edit_end = snapshot.anchor_before(range.end);
                    edits.push((edit_start..edit_end, new_text.into()));
                }
            }

            Ok(edits)
        })
    }

    pub(crate) async fn deserialize_workspace_edit(
        this: Entity<LspStore>,
        edit: lsp::WorkspaceEdit,
        push_to_history: bool,
        language_server: Arc<LanguageServer>,
        cx: &mut AsyncApp,
    ) -> Result<ProjectTransaction> {
        let mut project_transaction = ProjectTransaction::default();
        Self::apply_workspace_edit(
            this,
            edit,
            push_to_history,
            language_server,
            &[],
            false,
            &mut project_transaction,
            cx,
        )
        .await?;
        Ok(project_transaction)
    }

    /// Applies `edit`, and adds the applied edits to `project_transaction`, even on failure.
    /// `command_edits` are those of the formats' pending commands. Edits to their buffers extend
    /// the formatting transaction, unless a user's command is pending too or it was forgotten.
    async fn apply_workspace_edit(
        this: Entity<LspStore>,
        edit: lsp::WorkspaceEdit,
        push_to_history: bool,
        language_server: Arc<LanguageServer>,
        command_edits: &[Arc<FormattingCommandEdits>],
        user_command_pending: bool,
        project_transaction: &mut ProjectTransaction,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let fs = this.read_with(cx, |this, _| this.as_local().unwrap().fs.clone());

        let mut operations = Vec::new();
        if let Some(document_changes) = edit.document_changes {
            match document_changes {
                lsp::DocumentChanges::Edits(edits) => {
                    operations.extend(edits.into_iter().map(lsp::DocumentChangeOperation::Edit))
                }
                lsp::DocumentChanges::Operations(ops) => operations = ops,
            }
        } else if let Some(changes) = edit.changes {
            operations.extend(changes.into_iter().map(|(uri, edits)| {
                lsp::DocumentChangeOperation::Edit(lsp::TextDocumentEdit {
                    text_document: lsp::OptionalVersionedTextDocumentIdentifier {
                        uri,
                        version: None,
                    },
                    edits: edits.into_iter().map(Edit::Plain).collect(),
                })
            }));
        }

        let check_edits = |buffer: &Entity<Buffer>, edits: &[Edit], cx: &App| {
            FormattingCommandEdits::check(command_edits, user_command_pending, buffer, edits, cx)
        };
        // Skip the whole request rather than a part of it, which can be half of moving text from
        // one file to another.
        let mut renames = Vec::new();
        for operation in &operations {
            if command_edits.is_empty() {
                break;
            }
            if let lsp::DocumentChangeOperation::Op(lsp::ResourceOp::Rename(op)) = operation
                && let Ok(old_path) = op.old_uri.to_file_path()
                && let Ok(new_path) = op.new_uri.to_file_path()
            {
                renames.push((old_path, new_path));
            }
            let lsp::DocumentChangeOperation::Edit(op) = operation else {
                continue;
            };
            let Ok(mut path) = op.text_document.uri.to_file_path() else {
                continue;
            };
            // A file still has its old path here if the request renames it or its directory.
            for (old_path, new_path) in renames.iter().rev() {
                if let Ok(rest) = path.strip_prefix(new_path) {
                    path = old_path.iter().chain(rest).collect();
                }
            }
            if let Ok(Some((worktree, path))) =
                find_worktree_for_lsp_path(&this.downgrade(), &path, cx).await
            {
                this.read_with(cx, |this, cx| {
                    let worktree_id = worktree.read(cx).id();
                    let path = ProjectPath { worktree_id, path };
                    let buffer = this.buffer_store().read(cx).get_by_path(&path);
                    buffer.map_or(Ok(()), |buffer| check_edits(&buffer, &op.edits, cx))
                })?;
            }
        }

        for operation in operations {
            match operation {
                lsp::DocumentChangeOperation::Op(lsp::ResourceOp::Create(op)) => {
                    let abs_path = op
                        .uri
                        .to_file_path()
                        .map_err(|()| anyhow!("can't convert URI to path"))?;

                    if let Some(parent_path) = abs_path.parent() {
                        fs.create_dir(parent_path).await?;
                    }
                    if abs_path.ends_with("/") {
                        fs.create_dir(&abs_path).await?;
                    } else {
                        fs.create_file(
                            &abs_path,
                            op.options
                                .map(|options| fs::CreateOptions {
                                    overwrite: options.overwrite.unwrap_or(false),
                                    ignore_if_exists: options.ignore_if_exists.unwrap_or(false),
                                })
                                .unwrap_or_default(),
                        )
                        .await?;
                    }
                }

                lsp::DocumentChangeOperation::Op(lsp::ResourceOp::Rename(op)) => {
                    let source_abs_path = op
                        .old_uri
                        .to_file_path()
                        .map_err(|()| anyhow!("can't convert URI to path"))?;
                    let target_abs_path = op
                        .new_uri
                        .to_file_path()
                        .map_err(|()| anyhow!("can't convert URI to path"))?;

                    // An LSP "rename symbol" can also rename the file, with the text edit
                    // applied only to the in-memory buffer. Persist it before renaming, or
                    // fs.rename moves the stale on-disk content and the files' contents swap.
                    let dirty_buffer = this.update(cx, |this, cx| {
                        let project_path = this
                            .worktree_store()
                            .read(cx)
                            .project_path_for_absolute_path(&source_abs_path, cx)?;
                        let buffer = this.buffer_store().read(cx).get_by_path(&project_path)?;
                        buffer.read(cx).is_dirty().then_some(buffer)
                    });
                    if let Some(buffer) = dirty_buffer {
                        this.update(cx, |this, cx| {
                            this.buffer_store()
                                .update(cx, |buffer_store, cx| buffer_store.save_buffer(buffer, cx))
                        })
                        .await?;
                    }

                    let options = fs::RenameOptions {
                        overwrite: op
                            .options
                            .as_ref()
                            .and_then(|options| options.overwrite)
                            .unwrap_or(false),
                        ignore_if_exists: op
                            .options
                            .as_ref()
                            .and_then(|options| options.ignore_if_exists)
                            .unwrap_or(false),
                        create_parents: true,
                    };

                    fs.rename(&source_abs_path, &target_abs_path, options)
                        .await?;

                    // Preserve the entry id across the rename so an open buffer follows it
                    // to the new path, instead of being stranded at the old path when the
                    // filesystem watcher reports the deletion before the creation. Only a
                    // rename within one worktree can do this; anything else falls back to
                    // the watcher.
                    let refresh = this.update(cx, |this, cx| {
                        let (source_worktree, source_rel_path) = this
                            .worktree_store()
                            .read(cx)
                            .find_worktree(&source_abs_path, cx)?;
                        let (target_worktree, target_rel_path) = this
                            .worktree_store()
                            .read(cx)
                            .find_worktree(&target_abs_path, cx)?;
                        if source_worktree != target_worktree {
                            return None;
                        }
                        target_worktree.update(cx, |worktree, cx| {
                            Some(worktree.as_local()?.refresh_entry(
                                target_rel_path,
                                Some(source_rel_path),
                                cx,
                            ))
                        })
                    });
                    if let Some(refresh) = refresh {
                        refresh.await?;
                    }
                }

                lsp::DocumentChangeOperation::Op(lsp::ResourceOp::Delete(op)) => {
                    let abs_path = op
                        .uri
                        .to_file_path()
                        .map_err(|()| anyhow!("can't convert URI to path"))?;
                    let options = op
                        .options
                        .map(|options| fs::RemoveOptions {
                            recursive: options.recursive.unwrap_or(false),
                            ignore_if_not_exists: options.ignore_if_not_exists.unwrap_or(false),
                        })
                        .unwrap_or_default();
                    if abs_path.ends_with("/") {
                        fs.remove_dir(&abs_path, options).await?;
                    } else {
                        fs.remove_file(&abs_path, options).await?;
                    }
                }

                lsp::DocumentChangeOperation::Edit(op) => {
                    let buffer_to_edit = this
                        .update(cx, |this, cx| {
                            this.open_local_buffer_via_lsp(
                                op.text_document.uri.clone(),
                                language_server.server_id(),
                                cx,
                            )
                        })
                        .await?;

                    cx.update(|cx| check_edits(&buffer_to_edit, &op.edits, cx))?;
                    let command_edits = command_edits
                        .iter()
                        .filter(|edits| edits.buffer == buffer_to_edit);
                    let edits = this
                        // The editor applies the snippet edits at the end of this update.
                        .update(cx, |this, cx| {
                            let path = buffer_to_edit.read(cx).project_path(cx);
                            let active_entry = this.active_entry;
                            let is_active_entry = path.is_some_and(|project_path| {
                                this.worktree_store
                                    .read(cx)
                                    .entry_for_path(&project_path, cx)
                                    .is_some_and(|entry| Some(entry.id) == active_entry)
                            });
                            let local = this.as_local_mut().unwrap();

                            let (mut edits, mut snippet_edits) = (vec![], vec![]);
                            for edit in op.edits {
                                match edit {
                                    Edit::Plain(edit) => {
                                        if !edits.contains(&edit) {
                                            edits.push(edit)
                                        }
                                    }
                                    Edit::Annotated(edit) => {
                                        if !edits.contains(&edit.text_edit) {
                                            edits.push(edit.text_edit)
                                        }
                                    }
                                    Edit::Snippet(edit) => {
                                        let Ok(snippet) = Snippet::parse(&edit.snippet.value)
                                        else {
                                            continue;
                                        };

                                        if is_active_entry {
                                            snippet_edits.push((edit.range, snippet));
                                        } else {
                                            // Since this buffer is not focused, apply a normal edit.
                                            let new_edit = TextEdit {
                                                range: edit.range,
                                                new_text: snippet.text,
                                            };
                                            if !edits.contains(&new_edit) {
                                                edits.push(new_edit);
                                            }
                                        }
                                    }
                                }
                            }
                            if !snippet_edits.is_empty() {
                                let buffer_id = buffer_to_edit.read(cx).remote_id();
                                let version = if let Some(buffer_version) = op.text_document.version
                                {
                                    local
                                        .buffer_snapshot_for_lsp_version(
                                            &buffer_to_edit,
                                            language_server.server_id(),
                                            Some(buffer_version),
                                            cx,
                                        )
                                        .ok()
                                        .map(|snapshot| snapshot.version)
                                } else {
                                    Some(buffer_to_edit.read(cx).saved_version().clone())
                                };

                                let most_recent_edit =
                                    version.and_then(|version| version.most_recent());
                                // Check if the edit that triggered that edit has been made by this participant.

                                if let Some(most_recent_edit) = most_recent_edit {
                                    cx.emit(LspStoreEvent::SnippetEdit {
                                        buffer_id,
                                        edits: snippet_edits,
                                        most_recent_edit,
                                    });
                                }
                            }

                            local.edits_from_lsp(
                                &buffer_to_edit,
                                edits,
                                language_server.server_id(),
                                op.text_document.version,
                                cx,
                            )
                        });
                    for edits in command_edits.clone() {
                        let version = buffer_to_edit.read_with(cx, |buffer, _| buffer.version());
                        *edits.edited_version.lock() = version;
                    }
                    let edits = edits.await?;
                    cx.update(|cx| check_edits(&buffer_to_edit, &[], cx))?;

                    let transaction = buffer_to_edit.update(cx, |buffer, cx| {
                        buffer.finalize_last_transaction();
                        buffer.start_transaction();
                        for (range, text) in edits {
                            buffer.edit([(range, text)], None, cx);
                        }

                        buffer.end_transaction(cx).and_then(|transaction_id| {
                            if push_to_history {
                                buffer.finalize_last_transaction();
                                buffer.get_transaction(transaction_id).cloned()
                            } else {
                                buffer.forget_transaction(transaction_id)
                            }
                        })
                    });
                    if let Some(transaction) = transaction {
                        let mut is_formatting = false;
                        for edits in command_edits {
                            is_formatting |= buffer_to_edit.update(cx, |buffer, _| {
                                edits.record(&transaction, buffer, user_command_pending)
                            });
                        }
                        if !is_formatting {
                            project_transaction.0.insert(buffer_to_edit, transaction);
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn cursor_line_edits(
        snapshot: &text::BufferSnapshot,
        lsp_edits: &mut Vec<(Range<Unclipped<PointUtf16>>, String)>,
        cursor: PointUtf16,
    ) -> Option<Vec<(Range<Anchor>, Arc<str>)>> {
        let cursor = snapshot.clip_point_utf16(Unclipped(cursor), Bias::Left);
        let line_end = |row: u32| {
            snapshot.clip_point_utf16(Unclipped(PointUtf16::new(row, u32::MAX)), Bias::Left)
        };
        let line_start = PointUtf16::new(cursor.row, 0);
        if !snapshot
            .text_for_range(line_start..line_end(cursor.row))
            .flat_map(str::chars)
            .all(char::is_whitespace)
        {
            return None;
        }

        let ranges = lsp_edits
            .iter()
            .map(|(range, _)| {
                snapshot.clip_point_utf16(range.start, Bias::Left)
                    ..snapshot.clip_point_utf16(range.end, Bias::Left)
            })
            .collect::<Vec<_>>();
        let touches_cursor =
            |range: &Range<PointUtf16>| range.start <= cursor && cursor <= range.end;
        let cursor_first = ranges.iter().position(touches_cursor)?;
        let cursor_last = ranges.iter().rposition(touches_cursor)?;
        let merges_with = |previous_end: PointUtf16, next_start: PointUtf16| {
            next_start <= previous_end
                || next_start.row == previous_end.row + 1
                    && next_start.column == 0
                    && previous_end == line_end(previous_end.row)
        };
        let mut first = cursor_first;
        while first > 0 && merges_with(ranges[first - 1].end, ranges[first].start) {
            first -= 1;
        }
        let mut last = cursor_last;
        while last + 1 < ranges.len() && merges_with(ranges[last].end, ranges[last + 1].start) {
            last += 1;
        }
        if ranges[cursor_first].start == cursor && ranges[last].end.row == cursor.row {
            return None;
        }

        let touches_rows = |range: &Range<PointUtf16>, first_row: u32, last_row: u32| {
            let rows_start = PointUtf16::new(first_row, 0);
            let rows_end = line_end(last_row);
            if range.is_empty() {
                rows_start <= range.start && range.start <= rows_end
            } else {
                range.start <= rows_end && range.end >= rows_start
            }
        };
        let mut window_first = first;
        let mut window_last = last;
        let mut first_row = cursor.row.min(ranges[first].start.row);
        let mut last_row = cursor.row.max(ranges[last].end.row);
        loop {
            if window_first > 0 && touches_rows(&ranges[window_first - 1], first_row, last_row) {
                window_first -= 1;
            } else if window_last + 1 < ranges.len()
                && touches_rows(&ranges[window_last + 1], first_row, last_row)
            {
                window_last += 1;
            } else {
                break;
            }
            for range in [&ranges[window_first], &ranges[window_last]] {
                first_row = first_row.min(range.start.row);
                last_row = last_row.max(range.end.row);
            }
        }

        let rows_start = PointUtf16::new(first_row, 0);
        let rows_offset = rows_start.to_offset(snapshot);
        let old_offset = |point: PointUtf16| point.to_offset(snapshot) - rows_offset;
        let old_text = snapshot
            .text_for_range(rows_start..line_end(last_row))
            .collect::<String>();
        let mut new_text = String::new();
        let mut new_ranges = Vec::new();
        let mut position = rows_start;
        for (range, (_, text)) in ranges[window_first..=window_last]
            .iter()
            .zip(&lsp_edits[window_first..=window_last])
        {
            if range.start < position {
                return None;
            }
            new_text.extend(snapshot.text_for_range(position..range.start));
            new_ranges.push(new_text.len()..new_text.len() + text.len());
            new_text.push_str(text);
            position = range.end;
        }
        new_text.extend(snapshot.text_for_range(position..line_end(last_row)));
        let old_range = |first: usize, last: usize| {
            old_offset(ranges[first].start)..old_offset(ranges[last].end)
        };
        let new_range = |first: usize, last: usize| {
            new_ranges[first - window_first].start..new_ranges[last - window_first].end
        };

        let old_cursor = old_offset(cursor);
        let old_line_start = old_offset(line_start);
        let old_line_end = old_offset(line_end(cursor.row));
        let cursor_row = |first: usize, last: usize| {
            let old_edits = old_range(first, last);
            let new_edits = new_range(first, last);
            if !old_text[old_edits.clone()]
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .eq(new_text[new_edits.clone()]
                    .chars()
                    .filter(|ch| !ch.is_whitespace()))
            {
                return None;
            }

            let old_gap_start = old_text[old_edits.start..old_cursor]
                .char_indices()
                .rev()
                .find(|(_, ch)| !ch.is_whitespace())
                .map_or(old_edits.start, |(ix, ch)| {
                    old_edits.start + ix + ch.len_utf8()
                });
            let old_gap_end = old_text[old_cursor..old_edits.end]
                .find(|ch: char| !ch.is_whitespace())
                .map_or(old_edits.end, |ix| old_cursor + ix);
            let new_gap_start = match old_text[old_edits.start..old_gap_start]
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .count()
                .checked_sub(1)
            {
                None => new_edits.start,
                Some(last_code_ix) => new_text[new_edits.clone()]
                    .char_indices()
                    .filter(|(_, ch)| !ch.is_whitespace())
                    .nth(last_code_ix)
                    .map(|(ix, ch)| new_edits.start + ix + ch.len_utf8())?,
            };
            let new_gap_end = new_text[new_gap_start..new_edits.end]
                .find(|ch: char| !ch.is_whitespace())
                .map_or(new_edits.end, |ix| new_gap_start + ix);

            let old_segments = Self::gap_segments(&old_text, old_gap_start..old_gap_end);
            let new_segments = Self::gap_segments(&new_text, new_gap_start..new_gap_end);
            let breaks_before = old_text[old_gap_start..old_cursor].matches('\n').count();
            let breaks_after = old_segments.len() - 1 - breaks_before;
            let new_breaks = new_segments.len() - 1;
            let start_pinned = old_gap_start > old_line_start;
            let end_pinned = old_gap_end < old_line_end;
            let new_segment_ix = if new_breaks == breaks_before + breaks_after {
                breaks_before
            } else if start_pinned && !end_pinned {
                0
            } else if end_pinned && !start_pinned {
                new_breaks
            } else {
                let old_rows = old_segments
                    .iter()
                    .enumerate()
                    .filter_map(|(ix, segment)| Some((ix, Self::blank_row(&old_text, segment)?)))
                    .collect::<Vec<_>>();
                let new_rows = new_segments
                    .iter()
                    .enumerate()
                    .filter_map(|(ix, segment)| Some((ix, Self::blank_row(&new_text, segment)?)))
                    .collect::<Vec<_>>();
                let cursor_row_ix = old_rows.iter().position(|(ix, _)| *ix == breaks_before)?;
                let mut indented_rows = new_rows.iter().filter(|(_, row)| !row.is_empty());
                match (indented_rows.next(), indented_rows.next()) {
                    (None, _) => {
                        new_rows
                            .get(cursor_row_ix.min(new_rows.len().checked_sub(1)?))?
                            .0
                    }
                    (Some((ix, _)), None)
                        if new_rows.len() == 1
                            || old_rows
                                .iter()
                                .all(|(ix, row)| *ix == breaks_before || row.is_empty()) =>
                    {
                        *ix
                    }
                    (Some(_), _) => return Some(None),
                }
            };
            Some(Some(Self::blank_row(
                &new_text,
                &new_segments[new_segment_ix],
            )?))
        };
        let new_line = cursor_row(cursor_first, cursor_last)
            .or_else(|| cursor_row(first, last))
            .flatten()?;
        let keep_indent = new_line.is_empty();

        let old_group = old_range(first, last);
        let new_group = new_range(first, last);
        let base_edits = if ranges[first].start.row == ranges[last].end.row {
            Vec::from([(0..old_group.len(), Arc::from(&new_text[new_group.clone()]))])
        } else {
            language::text_diff(&old_text[old_group.clone()], &new_text[new_group.clone()])
        };
        let cursor_in_group = old_cursor - old_group.start;
        let mut old_position = 0;
        let mut new_position = new_group.start;
        let mut base_cursor = None;
        for (range, text) in &base_edits {
            if range.start > cursor_in_group {
                break;
            }
            new_position += range.start - old_position + text.len();
            old_position = range.end;
            if range.end > cursor_in_group {
                base_cursor = Some(new_position);
                break;
            }
        }
        let base_cursor =
            base_cursor.unwrap_or_else(|| new_position + cursor_in_group - old_position);
        if (new_line.start..=new_line.end).contains(&base_cursor)
            && (!keep_indent || old_line_start == old_cursor)
        {
            return None;
        }

        let old_row = old_group.start.max(old_line_start)..old_group.end.min(old_line_end);
        let new_row = new_group.start.max(new_line.start)..new_group.end.min(new_line.end);

        let diff = |old: Range<usize>, new: Range<usize>| {
            language::text_diff(&old_text[old.clone()], &new_text[new])
                .into_iter()
                .map(move |(range, text)| (old.start + range.start..old.start + range.end, text))
        };
        let mut edits = Vec::new();
        let old_before = old_group.start..old_row.start;
        let new_before = new_group.start..new_row.start;
        if old_before.is_empty() || new_before.is_empty() {
            edits.extend(diff(old_before, new_before));
        } else {
            edits.extend(diff(
                old_before.start..old_before.end - 1,
                new_before.start..new_before.end - 1,
            ));
            if let Some((range, text)) = edits.last_mut()
                && *range == (old_before.end - 1..old_before.end - 1)
                && let Some(rows) = text.strip_prefix('\n')
            {
                *text = Arc::from(format!("{rows}\n"));
                *range = old_before.end..old_before.end;
            }
        }
        if !keep_indent {
            edits.extend(diff(old_row.start..old_cursor, new_row.clone()));
        }
        if old_cursor < old_row.end {
            edits.push((old_cursor..old_row.end, Arc::from("")));
        }
        let old_after = old_row.end..old_group.end;
        let new_after = new_row.end..new_group.end;
        if old_after.is_empty() && !new_after.is_empty() {
            if old_cursor < old_line_end || cursor.row == snapshot.max_point_utf16().row {
                return None;
            }
            let mut tail = String::from(&new_text[new_after.start + 1..new_after.end]);
            tail.push('\n');
            edits.push((old_line_end + 1..old_line_end + 1, Arc::from(tail)));
        } else {
            edits.extend(diff(old_after, new_after));
        }

        let line_breaks = (first..last)
            .filter(|&ix| ranges[ix].end < ranges[ix + 1].start)
            .map(|ix| old_offset(ranges[ix].end))
            .collect::<Vec<_>>();
        let base_rewrites = |offset: usize| {
            let ix = base_edits.partition_point(|(range, _)| old_group.start + range.end <= offset);
            base_edits
                .get(ix)
                .is_some_and(|(range, _)| old_group.start + range.start <= offset)
        };
        if edits.iter().any(|(range, _)| {
            line_breaks.iter().any(|offset| range.contains(offset))
                || old_text
                    .get(range.clone())
                    .unwrap_or_default()
                    .char_indices()
                    .any(|(ix, ch)| !ch.is_whitespace() && !base_rewrites(range.start + ix))
        }) {
            return None;
        }
        let edits = edits
            .into_iter()
            .map(|(range, text)| {
                let start = snapshot.anchor_after(rows_offset + range.start);
                let end = if range.is_empty() {
                    start
                } else {
                    snapshot.anchor_before(rows_offset + range.end)
                };
                (start..end, text)
            })
            .collect();
        lsp_edits.drain(first..=last);
        Some(edits)
    }

    fn gap_segments(text: &str, gap: Range<usize>) -> Vec<Range<usize>> {
        let mut segments = Vec::new();
        let mut start = gap.start;
        for (ix, _) in text[gap.clone()].match_indices('\n') {
            segments.push(start..gap.start + ix);
            start = gap.start + ix + 1;
        }
        segments.push(start..gap.end);
        segments
    }

    fn blank_row(text: &str, segment: &Range<usize>) -> Option<Range<usize>> {
        let start = text[..segment.start].rfind('\n').map_or(0, |ix| ix + 1);
        let end = text[segment.end..]
            .find('\n')
            .map_or(text.len(), |ix| segment.end + ix);
        text[start..end]
            .chars()
            .all(char::is_whitespace)
            .then_some(start..end)
    }

    async fn on_lsp_workspace_edit(
        this: WeakEntity<LspStore>,
        params: lsp::ApplyWorkspaceEditParams,
        server_id: LanguageServerId,
        contexts: Vec<lsp::RequestContext>,
        cx: &mut AsyncApp,
    ) -> Result<lsp::ApplyWorkspaceEditResponse> {
        let this = this.upgrade().context("project project closed")?;
        let language_server = this
            .read_with(cx, |this, _| this.language_server_for_id(server_id))
            .context("language server not found")?;
        let user_command_pending = contexts.iter().any(|context| context.is::<UserCommand>());
        let mut formatting_commands = contexts
            .into_iter()
            .filter_map(|context| context.downcast::<FormattingCommand>().ok())
            .collect::<Vec<_>>();
        let command_edits = formatting_commands
            .iter()
            .map(|command| command.edits.clone())
            .collect::<Vec<_>>();
        let retain_affected_commands = FormattingCommand::retain_affected(
            &mut formatting_commands,
            edited_paths(&params.edit),
            this.read_with(cx, |this, _| this.as_local().unwrap().fs.clone()),
            cx.clone(),
        );
        let mut transaction = ProjectTransaction::default();
        let (result, ()) = futures::join!(
            Self::apply_workspace_edit(
                this.clone(),
                params.edit,
                true,
                language_server.clone(),
                &command_edits,
                user_command_pending,
                &mut transaction,
                cx,
            ),
            retain_affected_commands
        );
        let failure_reason = result.as_ref().err().map(|error| format!("{error:#}"));
        // An edit during formatting isn't a failure.
        if !matches!(&result, Err(error) if error.is::<EditedWhileFormatting>()) {
            result.log_err();
        }
        this.update(cx, |this, cx| {
            // A failed request still reports the edits that it applied.
            if failure_reason.is_none() || !transaction.0.is_empty() {
                cx.emit(LspStoreEvent::WorkspaceEditApplied(transaction.clone()));

                this.as_local_mut()
                    .unwrap()
                    .last_workspace_edits_by_language_server
                    .insert(server_id, transaction);
            }
        });
        Ok(lsp::ApplyWorkspaceEditResponse {
            applied: failure_reason.is_none(),
            failed_change: None,
            failure_reason,
        })
    }

    fn remove_worktree(
        &mut self,
        id_to_remove: WorktreeId,
        cx: &mut Context<LspStore>,
    ) -> Vec<LanguageServerId> {
        self.restricted_worktrees_tasks.remove(&id_to_remove);
        self.diagnostics.remove(&id_to_remove);
        self.prettier_store.update(cx, |prettier_store, cx| {
            prettier_store.remove_worktree(id_to_remove, cx);
        });

        let mut servers_to_remove = BTreeSet::default();
        let mut servers_to_preserve = HashSet::default();
        for (seed, state) in &self.language_server_ids {
            if seed.worktree_id == id_to_remove {
                servers_to_remove.insert(state.id);
            } else {
                servers_to_preserve.insert(state.id);
            }
        }
        servers_to_remove.retain(|server_id| !servers_to_preserve.contains(server_id));
        self.language_server_ids.retain(|seed, state| {
            seed.worktree_id != id_to_remove && !servers_to_remove.contains(&state.id)
        });
        self.lsp_tree.instances.remove(&id_to_remove);
        for server_id_to_remove in &servers_to_remove {
            self.language_server_watched_paths
                .remove(server_id_to_remove);
            self.language_server_paths_watched_for_rename
                .remove(server_id_to_remove);
            self.last_workspace_edits_by_language_server
                .remove(server_id_to_remove);
            self.language_servers.remove(server_id_to_remove);
            self.language_server_dynamic_registrations
                .remove(server_id_to_remove);
            self.initial_server_capabilities.remove(server_id_to_remove);
            self.buffer_pull_diagnostics_result_ids
                .remove(server_id_to_remove);
            self.workspace_pull_diagnostics_result_ids
                .remove(server_id_to_remove);
            for buffer_servers in self.buffers_opened_in_servers.values_mut() {
                buffer_servers.remove(server_id_to_remove);
            }
            cx.emit(LspStoreEvent::LanguageServerRemoved(*server_id_to_remove));
        }
        servers_to_remove.into_iter().collect()
    }

    fn register_watcher(
        &mut self,
        worktrees: &[Entity<Worktree>],
        watcher: &FileSystemWatcher,
        registration_id: &str,
        language_server_id: LanguageServerId,
        cx: &mut Context<LspStore>,
    ) {
        let watched = self
            .language_server_watched_paths
            .entry(language_server_id)
            .or_default();

        if let Some((worktree, literal_prefix, pattern)) =
            Self::worktree_and_path_for_file_watcher(worktrees, watcher, cx)
        {
            if worktree.read(cx).as_local().is_some() {
                if let Some(glob) = Glob::new(&pattern).log_err() {
                    let worktree_id = worktree.read(cx).id();
                    watched
                        .worktree_paths
                        .entry(worktree_id)
                        .or_default()
                        .add(registration_id, glob);
                    worktree.update(cx, |worktree, _| {
                        if let Some(tree) = worktree.as_local_mut() {
                            tree.add_path_prefix_to_scan(literal_prefix);
                        }
                    });
                }
            }

            return;
        }

        let (path, pattern) = match &watcher.glob_pattern {
            lsp::GlobPattern::String(s) => {
                let watcher_path = SanitizedPath::new(s);
                let path = glob_literal_prefix(watcher_path.as_path());
                let pattern = watcher_path
                    .as_path()
                    .strip_prefix(&path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|e| {
                        debug_panic!(
                            "Failed to strip prefix for string pattern: {}, with prefix: {}, with error: {}",
                            s,
                            path.display(),
                            e
                        );
                        watcher_path.as_path().to_string_lossy().into_owned()
                    });
                (path, pattern)
            }
            lsp::GlobPattern::Relative(rp) => {
                let Ok(mut base_uri) = match &rp.base_uri {
                    lsp::OneOf::Left(workspace_folder) => &workspace_folder.uri,
                    lsp::OneOf::Right(base_uri) => base_uri,
                }
                .to_file_path() else {
                    return;
                };

                let path = glob_literal_prefix(Path::new(&rp.pattern));
                let pattern = Path::new(&rp.pattern)
                    .strip_prefix(&path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|e| {
                        debug_panic!(
                            "Failed to strip prefix for relative pattern: {}, with prefix: {}, with error: {}",
                            rp.pattern,
                            path.display(),
                            e
                        );
                        rp.pattern.clone()
                    });
                base_uri.push(path);
                (base_uri, pattern)
            }
        };

        if let Some(glob) = Glob::new(&pattern).log_err() {
            if !path
                .components()
                .any(|c| matches!(c, path::Component::Normal(_)))
            {
                // For an unrooted glob like `**/Cargo.toml`, watch it within each worktree,
                // rather than adding a new watcher for `/`.
                for worktree in worktrees {
                    watched
                        .worktree_paths
                        .entry(worktree.read(cx).id())
                        .or_default()
                        .add(registration_id, glob.clone());
                }
            } else {
                let abs_path: Arc<Path> = path.into();
                let fs = self.fs.clone();
                let entry = watched
                    .abs_paths
                    .entry(abs_path.clone())
                    .or_insert_with(|| {
                        let task = LanguageServerWatchedPaths::spawn_abs_path_watcher(
                            abs_path,
                            fs,
                            language_server_id,
                            cx,
                        );
                        (LazyGlobSet::default(), task)
                    });
                entry.0.add(registration_id, glob);
            }
        }
    }

    fn worktree_and_path_for_file_watcher(
        worktrees: &[Entity<Worktree>],
        watcher: &FileSystemWatcher,
        cx: &App,
    ) -> Option<(Entity<Worktree>, Arc<RelPath>, String)> {
        worktrees.iter().find_map(|worktree| {
            let tree = worktree.read(cx);
            let worktree_root_path = tree.abs_path();
            let path_style = tree.path_style();
            match &watcher.glob_pattern {
                lsp::GlobPattern::String(s) => {
                    let watcher_path = SanitizedPath::new(s);
                    let relative = watcher_path
                        .as_path()
                        .strip_prefix(&worktree_root_path)
                        .ok()?;
                    let literal_prefix = glob_literal_prefix(relative);
                    Some((
                        worktree.clone(),
                        RelPath::new(&literal_prefix, path_style).ok()?.into_arc(),
                        relative.to_string_lossy().into_owned(),
                    ))
                }
                lsp::GlobPattern::Relative(rp) => {
                    let base_uri = match &rp.base_uri {
                        lsp::OneOf::Left(workspace_folder) => &workspace_folder.uri,
                        lsp::OneOf::Right(base_uri) => base_uri,
                    }
                    .to_file_path()
                    .ok()?;
                    let relative = base_uri.strip_prefix(&worktree_root_path).ok()?;
                    let mut literal_prefix = relative.to_owned();
                    literal_prefix.push(glob_literal_prefix(Path::new(&rp.pattern)));
                    Some((
                        worktree.clone(),
                        RelPath::new(&literal_prefix, path_style).ok()?.into_arc(),
                        rp.pattern.clone(),
                    ))
                }
            }
        })
    }

    fn on_lsp_did_change_watched_files(
        &mut self,
        language_server_id: LanguageServerId,
        registration_id: &str,
        params: DidChangeWatchedFilesRegistrationOptions,
        cx: &mut Context<LspStore>,
    ) {
        log::trace!(
            "Processing new watcher paths for language server with id {}",
            language_server_id
        );

        let worktrees: Vec<Entity<Worktree>> = self
            .worktree_store
            .read(cx)
            .worktrees()
            .filter_map(|worktree| {
                self.language_servers_for_worktree(worktree.read(cx).id())
                    .find(|server| server.server_id() == language_server_id)
                    .map(|_| worktree)
            })
            .collect();

        for watcher in &params.watchers {
            self.register_watcher(&worktrees, watcher, registration_id, language_server_id, cx);
        }

        let registrations = self
            .language_server_dynamic_registrations
            .entry(language_server_id)
            .or_default();
        registrations
            .did_change_watched_files
            .insert(registration_id.to_string());

        cx.notify();
    }

    fn on_lsp_unregister_did_change_watched_files(
        &mut self,
        language_server_id: LanguageServerId,
        registration_id: &str,
        cx: &mut Context<LspStore>,
    ) {
        let Some(registrations) = self
            .language_server_dynamic_registrations
            .get_mut(&language_server_id)
        else {
            return;
        };

        if registrations
            .did_change_watched_files
            .remove(registration_id)
        {
            log::info!(
                "language server {}: unregistered workspace/DidChangeWatchedFiles capability with id {}",
                language_server_id,
                registration_id
            );
        } else {
            log::warn!(
                "language server {}: failed to unregister workspace/DidChangeWatchedFiles capability with id {}. not registered.",
                language_server_id,
                registration_id
            );
            return;
        }

        if let Some(watched) = self
            .language_server_watched_paths
            .get_mut(&language_server_id)
        {
            watched.worktree_paths.retain(|_, glob_set| {
                glob_set.remove(registration_id);
                !glob_set.is_empty()
            });
            watched.abs_paths.retain(|_, (glob_set, _)| {
                glob_set.remove(registration_id);
                !glob_set.is_empty()
            });
        }

        cx.notify();
    }

    async fn initialization_options_for_adapter(
        adapter: Arc<dyn LspAdapter>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<Option<serde_json::Value>> {
        let mut initialization_config =
            adapter.clone().initialization_options(delegate, cx).await?;

        for other_adapter in delegate.registered_lsp_adapters() {
            if other_adapter.name() == adapter.name() {
                continue;
            }
            if let Some(target_config) = other_adapter
                .clone()
                .additional_initialization_options(adapter.name(), delegate)
                .await
                .with_context(|| {
                    format!(
                        "getting additional initialization options for {} from {}",
                        adapter.name(),
                        other_adapter.name()
                    )
                })
                .log_err()
                .flatten()
            {
                union_json_value_into(
                    target_config,
                    initialization_config.get_or_insert_with(|| serde_json::json!({})),
                );
            }
        }

        Ok(initialization_config)
    }

    async fn workspace_configuration_for_adapter(
        adapter: Arc<dyn LspAdapter>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        toolchain: Option<Toolchain>,
        requested_uri: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<serde_json::Value> {
        let mut workspace_config = adapter
            .clone()
            .workspace_configuration(delegate, toolchain, requested_uri, cx)
            .await?;

        for other_adapter in delegate.registered_lsp_adapters() {
            if other_adapter.name() == adapter.name() {
                continue;
            }
            if let Some(target_config) = other_adapter
                .clone()
                .additional_workspace_configuration(adapter.name(), delegate, cx)
                .await
                .with_context(|| {
                    format!(
                        "getting additional workspace configuration for {} from {}",
                        adapter.name(),
                        other_adapter.name()
                    )
                })
                .log_err()
                .flatten()
            {
                union_json_value_into(target_config, &mut workspace_config);
            }
        }

        Ok(workspace_config)
    }

    fn language_server_for_id(&self, id: LanguageServerId) -> Option<Arc<LanguageServer>> {
        if let Some(LanguageServerState::Running { server, .. }) = self.language_servers.get(&id) {
            Some(server.clone())
        } else if let Some((_, server)) = self.supplementary_language_servers.get(&id) {
            Some(Arc::clone(server))
        } else {
            None
        }
    }
}

/// Prunes per-server cached LSP data of servers no longer relevant for the buffer, and
/// returns the relevant servers that were not fetched for yet.
/// `None` means the cache covers all relevant servers and can be returned as is.
///
/// `fetched_servers` tracks the servers a completed fetch has queried, not the ones that
/// answered: a server that returned no data (not capable, errored, or not known to the
/// queried remote host) would otherwise be considered perpetually missing and every call
/// would re-fetch.
///
/// An empty `current_servers` set does not prune: on remote clients it may mean the
/// language server statuses have not synced yet, while data of genuinely removed servers
/// is cleaned up via the `remove_server_data` methods.
fn missing_servers_to_query<T>(
    cached: &mut HashMap<LanguageServerId, T>,
    fetched_servers: &mut HashSet<LanguageServerId>,
    current_servers: &HashSet<LanguageServerId>,
) -> Option<HashSet<LanguageServerId>> {
    if current_servers.is_empty() {
        return None;
    }
    cached.retain(|server_id, _| current_servers.contains(server_id));
    fetched_servers.retain(|server_id| current_servers.contains(server_id));
    let missing_servers = current_servers
        .difference(fetched_servers)
        .copied()
        .collect::<HashSet<_>>();
    if missing_servers.is_empty() {
        None
    } else {
        Some(missing_servers)
    }
}

/// The [`proto::LspQuery`] envelope can filter the query by at most one server.
/// Evictions are per-server, so a missing set larger than one is rare: fall back to an
/// unfiltered query then, which is correct as the extra results merely refresh the
/// non-missing servers' cache entries.
fn upstream_lsp_query_server_filter(
    for_servers: Option<&HashSet<LanguageServerId>>,
) -> Option<u64> {
    let servers = for_servers?;
    if servers.len() == 1 {
        servers.iter().next().map(|server_id| server_id.to_proto())
    } else {
        None
    }
}

fn next_lsp_fetch_id() -> u64 {
    static NEXT_LSP_FETCH_ID: AtomicUsize = AtomicUsize::new(1);
    NEXT_LSP_FETCH_ID.fetch_add(1, atomic::Ordering::Relaxed) as u64
}

#[derive(Debug)]
struct RunningFetch<T> {
    id: u64,
    version: Global,
    servers: HashSet<LanguageServerId>,
    task: T,
}

impl<T> RunningFetch<T> {
    /// Unregisters the completed fetch and reports whether its results are still
    /// relevant: an eviction, a buffer version reset, or a superseding fetch (whose
    /// server set covers this one's) all clear or replace the registration, in which
    /// case the results must be discarded.
    fn take_finished(update: &mut Option<Self>, fetch_id: u64) -> bool {
        if update
            .as_ref()
            .is_some_and(|running| running.id == fetch_id)
        {
            *update = None;
            true
        } else {
            false
        }
    }

    /// Unregisters a fetch that has queried the given server, so that, when the server
    /// is removed, a still-running fetch cannot re-insert the removed server's data
    /// after its cache entries were cleaned up.
    fn discard_if_queried(update: &mut Option<Self>, server_id: LanguageServerId) {
        if update
            .as_ref()
            .is_some_and(|running| running.servers.contains(&server_id))
        {
            *update = None;
        }
    }
}

enum ChunkFetch {
    Cached(CacheInlayHints),
    Running(CacheInlayHintsTask),
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SyncedServerCapabilities {
    #[serde(flatten)]
    server_capabilities: lsp::ServerCapabilities,
    #[serde(
        rename = "zedInitialServerCapabilities",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    initial_server_capabilities: Option<lsp::ServerCapabilities>,
    #[serde(
        rename = "zedTextDocumentRegistrations",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    text_document_registrations: Option<dynamic_registration::TextDocumentRegistrations>,
}

#[derive(Debug)]
pub struct FormattableBuffer {
    handle: Entity<Buffer>,
    abs_path: Option<PathBuf>,
    env: Option<HashMap<String, String>>,
    ranges: Option<Vec<Range<Anchor>>>,
    /// The version when formatting was requested.
    version: clock::Global,
}

pub struct RemoteLspStore {
    upstream_client: Option<AnyProtoClient>,
    upstream_project_id: u64,
}

pub(crate) enum LspStoreMode {
    Local(LocalLspStore),   // ssh host and collab host
    Remote(RemoteLspStore), // collab guest
}

impl LspStoreMode {
    fn is_local(&self) -> bool {
        matches!(self, LspStoreMode::Local(_))
    }
}

pub struct LspStore {
    mode: LspStoreMode,
    last_formatting_failure: Option<String>,
    downstream_client: Option<(AnyProtoClient, u64)>,
    nonce: u128,
    buffer_store: Entity<BufferStore>,
    worktree_store: Entity<WorktreeStore>,
    pub languages: Arc<LanguageRegistry>,
    pub language_server_statuses: BTreeMap<LanguageServerId, LanguageServerStatus>,
    active_entry: Option<ProjectEntryId>,
    _maintain_workspace_config: (Task<Result<()>>, watch::Sender<()>),
    _maintain_buffer_languages: Task<()>,
    diagnostic_summaries:
        HashMap<WorktreeId, HashMap<Arc<RelPath>, HashMap<LanguageServerId, DiagnosticSummary>>>,
    pub lsp_server_capabilities: HashMap<LanguageServerId, lsp::ServerCapabilities>,
    lsp_server_initial_capabilities: HashMap<LanguageServerId, lsp::ServerCapabilities>,
    lsp_server_text_document_registrations:
        HashMap<LanguageServerId, dynamic_registration::TextDocumentRegistrations>,
    semantic_token_config: SemanticTokenConfig,
    lsp_data: HashMap<BufferId, BufferLspData>,
    buffer_reload_tasks: HashMap<BufferId, Task<anyhow::Result<()>>>,
    next_hint_id: Arc<AtomicUsize>,
}

#[derive(Debug)]
pub struct BufferLspData {
    buffer_version: Global,
    document_colors: Option<DocumentColorData>,
    code_lens: Option<CodeLensData>,
    semantic_tokens: Option<SemanticTokensData>,
    folding_ranges: Option<FoldingRangeData>,
    document_links: Option<DocumentLinksData>,
    document_symbols: Option<DocumentSymbolsData>,
    inlay_hints: BufferInlayHints,
    lsp_requests: HashMap<LspKey, HashMap<LspRequestId, Task<()>>>,
    chunk_lsp_requests: HashMap<LspKey, HashMap<RowChunk, LspRequestId>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LspKey {
    request_type: TypeId,
    server_queried: Option<LanguageServerId>,
    sender_id: proto::PeerId,
}

impl BufferLspData {
    fn new(buffer: &Entity<Buffer>, cx: &mut App) -> Self {
        Self {
            buffer_version: buffer.read(cx).version(),
            document_colors: None,
            code_lens: None,
            semantic_tokens: None,
            folding_ranges: None,
            document_links: None,
            document_symbols: None,
            inlay_hints: BufferInlayHints::new(buffer, cx),
            lsp_requests: HashMap::default(),
            chunk_lsp_requests: HashMap::default(),
        }
    }

    fn remove_server_data(&mut self, for_server: LanguageServerId) {
        if let Some(document_colors) = &mut self.document_colors {
            document_colors.remove_server_data(for_server);
        }

        if let Some(code_lens) = &mut self.code_lens {
            code_lens.remove_server_data(for_server);
        }

        self.inlay_hints.remove_server_data(for_server);

        if let Some(semantic_tokens) = &mut self.semantic_tokens {
            semantic_tokens.remove_server_data(for_server);
        }

        if let Some(folding_ranges) = &mut self.folding_ranges {
            folding_ranges.remove_server_data(for_server);
        }

        if let Some(document_links) = &mut self.document_links {
            document_links.remove_server_data(for_server);
        }

        if let Some(document_symbols) = &mut self.document_symbols {
            document_symbols.remove_server_data(for_server);
        }
    }

    fn reset_for_newer_buffer_version(&mut self, buffer: &Entity<Buffer>, cx: &mut App) {
        // To send delta requests for semantic tokens, the previous tokens
        // need to be kept between buffer changes.
        let semantic_tokens = self.semantic_tokens.take();
        *self = Self::new(buffer, cx);
        self.semantic_tokens = semantic_tokens;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn inlay_hints(&self) -> &BufferInlayHints {
        &self.inlay_hints
    }
}

#[derive(Debug)]
pub enum LspStoreEvent {
    LanguageServerAdded(LanguageServerId, LanguageServerName, Option<WorktreeId>),
    SupplementaryLanguageServerAdded(LanguageServerId, LanguageServerName),
    LanguageServerRemoved(LanguageServerId),
    SupplementaryLanguageServerRemoved(LanguageServerId),
    LanguageServerUpdate {
        language_server_id: LanguageServerId,
        name: Option<LanguageServerName>,
        message: proto::update_language_server::Variant,
    },
    LanguageServerLog(LanguageServerId, LanguageServerLogType, String),
    LanguageServerPrompt(LanguageServerPromptRequest),
    LanguageDetected {
        buffer: Entity<Buffer>,
        new_language: Option<Arc<Language>>,
    },
    Notification(String),
    LanguageServerShowDocument(LanguageServerShowDocumentRequest),
    RefreshInlayHints {
        server_id: LanguageServerId,
    },
    RefreshSemanticTokens {
        server_id: LanguageServerId,
    },
    RefreshCodeLens {
        server_id: Option<LanguageServerId>,
    },
    RefreshDocumentColors {
        server_id: Option<LanguageServerId>,
    },
    RefreshDocumentLinks {
        server_id: Option<LanguageServerId>,
    },
    RefreshDocumentHighlights {
        server_id: Option<LanguageServerId>,
    },
    RefreshFoldingRanges {
        server_id: Option<LanguageServerId>,
    },
    RefreshDocumentSymbols {
        server_id: Option<LanguageServerId>,
    },
    DiagnosticsUpdated {
        server_id: LanguageServerId,
        paths: Vec<ProjectPath>,
    },
    DiskBasedDiagnosticsStarted {
        language_server_id: LanguageServerId,
    },
    DiskBasedDiagnosticsFinished {
        language_server_id: LanguageServerId,
    },
    SnippetEdit {
        buffer_id: BufferId,
        edits: Vec<(lsp::Range, Snippet)>,
        most_recent_edit: clock::Lamport,
    },
    WorkspaceEditApplied(ProjectTransaction),
}

#[derive(Clone, Debug, Serialize)]
pub struct LanguageServerStatus {
    pub name: LanguageServerName,
    pub language_name: Option<LanguageName>,
    pub server_version: Option<SharedString>,
    pub server_readable_version: Option<SharedString>,
    pub pending_work: BTreeMap<ProgressToken, LanguageServerProgress>,
    pub has_pending_diagnostic_updates: bool,
    pub progress_tokens: HashSet<ProgressToken>,
    pub worktree: Option<WorktreeId>,
    pub binary: Option<LanguageServerBinary>,
    pub configuration: Option<Value>,
    pub workspace_folders: BTreeSet<Uri>,
    pub process_id: Option<u32>,
}

#[derive(Clone, Debug)]
struct CoreSymbol {
    pub language_server_name: LanguageServerName,
    pub source_worktree_id: WorktreeId,
    pub source_language_server_id: LanguageServerId,
    pub path: SymbolLocation,
    pub name: String,
    pub kind: language::SymbolKind,
    pub range: Range<Unclipped<PointUtf16>>,
    pub container_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SymbolLocation {
    InProject(ProjectPath),
    OutsideProject {
        abs_path: Arc<Path>,
        signature: [u8; 32],
    },
}

impl SymbolLocation {
    fn file_name(&self) -> Option<&str> {
        match self {
            Self::InProject(path) => path.path.file_name(),
            Self::OutsideProject { abs_path, .. } => abs_path.file_name()?.to_str(),
        }
    }
}

fn should_log_lsp_request_failure(message: &str) -> bool {
    // "content modified" and "server cancelled the request" are noisy failure
    // modes of rust-analyzer where requests are denied before it has loaded a
    // project.
    !(message.ends_with("content modified") || message.ends_with("server cancelled the request"))
}

fn should_log_lsp_response_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<lsp::ResponseError>()
        .is_none_or(|response_error| !response_error.is_request_denied())
}

fn lsp_pull_cancelled_with_retrigger(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<lsp::ResponseError>()
        .is_some_and(|response_error| response_error.should_retrigger())
}

impl LspStore {
    pub fn init(client: &AnyProtoClient) {
        client.add_entity_request_handler(Self::handle_lsp_query);
        client.add_entity_message_handler(Self::handle_lsp_query_response);
        client.add_entity_request_handler(Self::handle_restart_language_servers);
        client.add_entity_request_handler(Self::handle_stop_language_servers);
        client.add_entity_request_handler(Self::handle_cancel_language_server_work);
        client.add_entity_message_handler(Self::handle_start_language_server);
        client.add_entity_message_handler(Self::handle_update_language_server);
        client.add_entity_message_handler(Self::handle_language_server_log);
        client.add_entity_message_handler(Self::handle_update_diagnostic_summary);
        client.add_entity_request_handler(Self::handle_format_buffers);
        client.add_entity_request_handler(Self::handle_apply_code_action_kind);
        client.add_entity_request_handler(Self::handle_resolve_completion_documentation);
        client.add_entity_request_handler(Self::handle_apply_code_action);
        client.add_entity_request_handler(Self::handle_get_project_symbols);
        client.add_entity_request_handler(Self::handle_resolve_inlay_hint);
        client.add_entity_request_handler(Self::handle_resolve_code_action);
        client.add_entity_request_handler(Self::handle_resolve_document_link);
        client.add_entity_request_handler(Self::handle_get_color_presentation);
        client.add_entity_request_handler(Self::handle_open_buffer_for_symbol);
        client.add_entity_request_handler(Self::handle_refresh_inlay_hints);
        client.add_entity_request_handler(Self::handle_refresh_semantic_tokens);
        client.add_entity_request_handler(Self::handle_refresh_code_lens);
        client.add_entity_request_handler(Self::handle_refresh_document_colors);
        client.add_entity_request_handler(Self::handle_refresh_document_links);
        client.add_entity_request_handler(Self::handle_refresh_document_highlights);
        client.add_entity_request_handler(Self::handle_refresh_folding_ranges);
        client.add_entity_request_handler(Self::handle_refresh_document_symbols);
        client.add_entity_request_handler(Self::handle_on_type_formatting);
        client.add_entity_request_handler(Self::handle_apply_additional_edits_for_completion);
        client.add_entity_request_handler(Self::handle_register_buffer_with_language_servers);
        client.add_entity_request_handler(Self::handle_rename_project_entry);
        client.add_entity_request_handler(Self::handle_pull_workspace_diagnostics);
        client.add_entity_request_handler(Self::handle_lsp_get_completions);
        client.add_entity_request_handler(Self::handle_lsp_command::<GetDocumentHighlights>);
        client.add_entity_request_handler(Self::handle_lsp_command::<GetDocumentSymbols>);
        client.add_entity_request_handler(Self::handle_lsp_command::<PrepareRename>);
        client.add_entity_request_handler(|lsp_store, envelope, cx| {
            Self::handle_routed_lsp_command::<PerformRename>(lsp_store, envelope, cx, |request| {
                request
                    .language_server_id
                    .map(LanguageServerToQuery::Other)
                    .unwrap_or(LanguageServerToQuery::FirstCapable)
            })
        });
        client.add_entity_request_handler(Self::handle_lsp_command::<LinkedEditingRange>);

        client.add_entity_request_handler(Self::handle_execute_lsp_command);
        client.add_entity_request_handler(Self::handle_lsp_ext_cancel_flycheck);
        client.add_entity_request_handler(Self::handle_lsp_ext_run_flycheck);
        client.add_entity_request_handler(Self::handle_lsp_ext_clear_flycheck);
        client.add_entity_request_handler(Self::handle_lsp_command::<lsp_ext_command::ExpandMacro>);
        client
            .add_entity_request_handler(Self::handle_lsp_command::<emmet_ext::ExpandAbbreviation>);
        client.add_entity_request_handler(Self::handle_lsp_command::<lsp_ext_command::OpenDocs>);
        client.add_entity_request_handler(
            Self::handle_lsp_command::<lsp_ext_command::GoToParentModule>,
        );
        client.add_entity_request_handler(
            Self::handle_lsp_command::<lsp_ext_command::GetLspRunnables>,
        );
        client.add_entity_request_handler(
            Self::handle_lsp_command::<lsp_ext_command::SwitchSourceHeader>,
        );
    }

    pub fn as_remote(&self) -> Option<&RemoteLspStore> {
        match &self.mode {
            LspStoreMode::Remote(remote_lsp_store) => Some(remote_lsp_store),
            _ => None,
        }
    }

    pub fn as_local(&self) -> Option<&LocalLspStore> {
        match &self.mode {
            LspStoreMode::Local(local_lsp_store) => Some(local_lsp_store),
            _ => None,
        }
    }

    pub fn as_local_mut(&mut self) -> Option<&mut LocalLspStore> {
        match &mut self.mode {
            LspStoreMode::Local(local_lsp_store) => Some(local_lsp_store),
            _ => None,
        }
    }

    pub fn upstream_client(&self) -> Option<(AnyProtoClient, u64)> {
        match &self.mode {
            LspStoreMode::Remote(RemoteLspStore {
                upstream_client: Some(upstream_client),
                upstream_project_id,
                ..
            }) => Some((upstream_client.clone(), *upstream_project_id)),

            LspStoreMode::Remote(RemoteLspStore {
                upstream_client: None,
                ..
            }) => None,
            LspStoreMode::Local(_) => None,
        }
    }

    pub fn new_local(
        buffer_store: Entity<BufferStore>,
        worktree_store: Entity<WorktreeStore>,
        prettier_store: Entity<PrettierStore>,
        toolchain_store: Entity<LocalToolchainStore>,
        environment: Entity<ProjectEnvironment>,
        manifest_tree: Entity<ManifestTree>,
        languages: Arc<LanguageRegistry>,
        http_client: Arc<dyn HttpClient>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) -> Self {
        let yarn = YarnPathStore::new(fs.clone(), cx);
        cx.subscribe(&buffer_store, Self::on_buffer_store_event)
            .detach();
        cx.subscribe(&worktree_store, Self::on_worktree_store_event)
            .detach();
        cx.subscribe(&prettier_store, Self::on_prettier_store_event)
            .detach();
        cx.subscribe(&toolchain_store, Self::on_toolchain_store_event)
            .detach();
        cx.observe_global::<SettingsStore>(Self::on_settings_changed)
            .detach();
        let binary_status_task = subscribe_to_binary_statuses(&languages, cx);

        let _maintain_workspace_config = {
            let (sender, receiver) = watch::channel();
            (Self::maintain_workspace_config(receiver, cx), sender)
        };

        Self {
            mode: LspStoreMode::Local(LocalLspStore {
                weak: cx.weak_entity(),
                worktree_store: worktree_store.clone(),

                supplementary_language_servers: Default::default(),
                languages: languages.clone(),
                language_server_ids: Default::default(),
                language_servers: Default::default(),
                last_workspace_edits_by_language_server: Default::default(),
                language_server_watched_paths: Default::default(),
                language_server_paths_watched_for_rename: Default::default(),
                language_server_dynamic_registrations: Default::default(),
                initial_server_capabilities: HashMap::default(),
                buffers_being_formatted: Default::default(),
                buffers_to_refresh_hash_set: HashSet::default(),
                buffers_to_refresh_queue: VecDeque::new(),
                _background_diagnostics_worker: Task::ready(()).shared(),
                buffer_snapshots: Default::default(),
                prettier_store,
                environment,
                http_client,
                fs,
                yarn,
                next_diagnostic_group_id: Default::default(),
                diagnostics: Default::default(),
                _subscription: cx.on_app_quit(|this, _| {
                    this.as_local_mut()
                        .unwrap()
                        .shutdown_language_servers_on_quit()
                }),
                _binary_status_task: binary_status_task,
                lsp_tree: LanguageServerTree::new(
                    manifest_tree,
                    languages.clone(),
                    toolchain_store.clone(),
                ),
                toolchain_store,
                registered_buffers: HashMap::default(),
                buffers_opened_in_servers: HashMap::default(),
                buffer_pull_diagnostics_result_ids: HashMap::default(),
                workspace_pull_diagnostics_result_ids: HashMap::default(),
                restricted_worktrees_tasks: HashMap::default(),
                auto_start_language_servers: true,
                language_server_start_overrides: HashMap::default(),
                language_server_restart_tasks: Vec::new(),
                watched_manifest_filenames: ManifestProvidersStore::global(cx)
                    .manifest_file_names(),
            }),
            last_formatting_failure: None,
            downstream_client: None,
            buffer_store,
            worktree_store,
            languages: languages.clone(),
            language_server_statuses: Default::default(),
            nonce: StdRng::from_os_rng().random(),
            diagnostic_summaries: HashMap::default(),
            lsp_server_capabilities: HashMap::default(),
            lsp_server_initial_capabilities: HashMap::default(),
            lsp_server_text_document_registrations: HashMap::default(),
            semantic_token_config: SemanticTokenConfig::new(cx),
            lsp_data: HashMap::default(),
            buffer_reload_tasks: HashMap::default(),
            next_hint_id: Arc::default(),
            active_entry: None,
            _maintain_workspace_config,
            _maintain_buffer_languages: Self::maintain_buffer_languages(languages, cx),
        }
    }

    pub fn cached_inlay_hint(&self, buffer_id: BufferId, id: InlayId) -> Option<&InlayHint> {
        self.lsp_data.get(&buffer_id)?.inlay_hints.cached_hint(id)
    }

    fn send_lsp_proto_request<R: LspCommand>(
        &self,
        buffer: Entity<Buffer>,
        client: AnyProtoClient,
        upstream_project_id: u64,
        request: R,
        cx: &mut Context<LspStore>,
    ) -> Task<anyhow::Result<<R as LspCommand>::Response>> {
        if !self.is_capable_for_proto_request(&buffer, &request, cx) {
            return Task::ready(Ok(R::Response::default()));
        }
        let message = request.to_proto(upstream_project_id, buffer.read(cx));
        cx.spawn(async move |this, cx| {
            let response = client.request(message).await?;
            let this = this.upgrade().context("project dropped")?;
            request
                .response_from_proto(response, this, buffer, cx.clone())
                .await
        })
    }

    pub(super) fn new_remote(
        buffer_store: Entity<BufferStore>,
        worktree_store: Entity<WorktreeStore>,
        languages: Arc<LanguageRegistry>,
        upstream_client: AnyProtoClient,
        project_id: u64,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&buffer_store, Self::on_buffer_store_event)
            .detach();
        cx.subscribe(&worktree_store, Self::on_worktree_store_event)
            .detach();
        let _maintain_workspace_config = {
            let (sender, receiver) = watch::channel();
            (Self::maintain_workspace_config(receiver, cx), sender)
        };
        Self {
            mode: LspStoreMode::Remote(RemoteLspStore {
                upstream_client: Some(upstream_client),
                upstream_project_id: project_id,
            }),
            downstream_client: None,
            last_formatting_failure: None,
            buffer_store,
            worktree_store,
            languages: languages.clone(),
            language_server_statuses: Default::default(),
            nonce: StdRng::from_os_rng().random(),
            diagnostic_summaries: HashMap::default(),
            lsp_server_capabilities: HashMap::default(),
            lsp_server_initial_capabilities: HashMap::default(),
            lsp_server_text_document_registrations: HashMap::default(),
            semantic_token_config: SemanticTokenConfig::new(cx),
            next_hint_id: Arc::default(),
            lsp_data: HashMap::default(),
            buffer_reload_tasks: HashMap::default(),
            active_entry: None,

            _maintain_workspace_config,
            _maintain_buffer_languages: Self::maintain_buffer_languages(languages, cx),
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
                self.on_buffer_added(buffer, cx).log_err();
            }
            BufferStoreEvent::BufferChangedFilePath { buffer, old_file } => {
                let buffer_id = buffer.read(cx).remote_id();
                if let Some(local) = self.as_local_mut()
                    && let Some(old_file) = File::from_dyn(old_file.as_ref())
                {
                    local.reset_buffer(buffer, old_file, cx);

                    if local.registered_buffers.contains_key(&buffer_id) {
                        local.unregister_old_buffer_from_language_servers(buffer, old_file, cx);
                    }
                }

                self.detect_language_for_buffer(buffer, cx);
                if let Some(local) = self.as_local_mut() {
                    local.initialize_buffer(buffer, cx);
                    if local.registered_buffers.contains_key(&buffer_id) {
                        local.register_buffer_with_language_servers(
                            buffer,
                            HashSet::default(),
                            LanguageServerStartMode::Automatic,
                            cx,
                        );
                    }
                }
            }
            BufferStoreEvent::BufferDropped(buffer_id) => {
                self.cleanup_buffer_lsp_data(*buffer_id);
            }
            _ => {}
        }
    }

    fn on_worktree_store_event(
        &mut self,
        _: Entity<WorktreeStore>,
        event: &WorktreeStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorktreeStoreEvent::WorktreeAdded(worktree) => {
                if !worktree.read(cx).is_local() {
                    return;
                }
                cx.subscribe(worktree, |this, worktree, event, cx| match event {
                    worktree::Event::UpdatedEntries(changes) => {
                        this.update_local_worktree_language_servers(&worktree, changes, cx);
                    }
                    worktree::Event::UpdatedRootAbsPath { old } => {
                        this.reopen_buffers_after_root_move(&worktree, old, cx);
                    }
                    worktree::Event::UpdatedGitRepositories(_)
                    | worktree::Event::DeletedEntry(_)
                    | worktree::Event::Deleted
                    | worktree::Event::UpdatedRootRepoCommonDir { .. } => {}
                })
                .detach()
            }
            WorktreeStoreEvent::WorktreeRemoved(_, id) => self.remove_worktree(*id, cx),
            WorktreeStoreEvent::WorktreeUpdateSent(worktree) => {
                worktree.update(cx, |worktree, _cx| self.send_diagnostic_summaries(worktree));
            }
            WorktreeStoreEvent::WorktreeUpdatedEntries(worktree_id, changes) => {
                self.invalidate_diagnostic_summaries_for_removed_entries(*worktree_id, changes, cx);
            }
            WorktreeStoreEvent::WorktreeReleased(..)
            | WorktreeStoreEvent::WorktreeOrderChanged
            | WorktreeStoreEvent::WorktreeUpdatedGitRepositories(..)
            | WorktreeStoreEvent::WorktreeDeletedEntry(..)
            | WorktreeStoreEvent::WorktreeUpdatedRootRepoCommonDir(..) => {}
        }
    }

    /// Buffers of a moved worktree root keep their worktree-relative paths, so
    /// no `BufferChangedFilePath` is emitted for them, yet their URIs change.
    /// Close each one under its old URI and reopen it under the new one.
    fn reopen_buffers_after_root_move(
        &mut self,
        worktree: &Entity<Worktree>,
        old_root: &SanitizedPath,
        cx: &mut Context<Self>,
    ) {
        let buffers = self
            .buffer_store
            .read(cx)
            .buffers()
            .filter_map(|buffer| {
                let file = File::from_dyn(buffer.read(cx).file())?;
                (file.worktree == *worktree).then(|| (buffer, file.path.clone()))
            })
            .collect::<Vec<_>>();
        let Some(local) = self.as_local_mut() else {
            return;
        };
        for (buffer, path) in buffers {
            if !local
                .registered_buffers
                .contains_key(&buffer.read(cx).remote_id())
            {
                continue;
            }
            let old_abs_path = if path.is_empty() {
                old_root.as_path().to_path_buf()
            } else {
                old_root.as_path().join(path.as_std_path())
            };
            let Some(old_uri) = file_path_to_lsp_url(&old_abs_path).log_err() else {
                continue;
            };
            local.unregister_buffer_from_language_servers(&buffer, &old_uri, cx);
            local.register_buffer_with_language_servers(
                &buffer,
                HashSet::default(),
                LanguageServerStartMode::Automatic,
                cx,
            );
        }
    }

    fn on_prettier_store_event(
        &mut self,
        _: Entity<PrettierStore>,
        event: &PrettierStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            PrettierStoreEvent::LanguageServerRemoved(prettier_server_id) => {
                self.unregister_supplementary_language_server(*prettier_server_id, cx);
            }
            PrettierStoreEvent::LanguageServerAdded {
                new_server_id,
                name,
                prettier_server,
            } => {
                self.register_supplementary_language_server(
                    *new_server_id,
                    name.clone(),
                    prettier_server.clone(),
                    cx,
                );
            }
        }
    }

    fn on_toolchain_store_event(
        &mut self,
        _: Entity<LocalToolchainStore>,
        event: &ToolchainStoreEvent,
        _: &mut Context<Self>,
    ) {
        if let ToolchainStoreEvent::ToolchainActivated = event {
            self.request_workspace_config_refresh()
        }
    }

    fn request_workspace_config_refresh(&mut self) {
        *self._maintain_workspace_config.1.borrow_mut() = ();
    }

    pub fn prettier_store(&self) -> Option<Entity<PrettierStore>> {
        self.as_local().map(|local| local.prettier_store.clone())
    }

    fn on_buffer_event(
        &mut self,
        buffer: Entity<Buffer>,
        event: &language::BufferEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            language::BufferEvent::Edited { .. } => {
                self.on_buffer_edited(buffer, cx);
            }

            language::BufferEvent::Operation {
                operation: language::Operation::UpdateLineEnding { .. },
                ..
            } => {
                self.on_buffer_edited(buffer, cx);
            }

            language::BufferEvent::Saved => {
                self.on_buffer_saved(buffer, cx);
            }

            language::BufferEvent::Reloaded => {
                self.on_buffer_reloaded(buffer, cx);
            }

            language::BufferEvent::SettingsChanged => {
                self.on_buffer_settings_changed(&buffer, cx);
            }

            _ => {}
        }
    }

    fn on_buffer_settings_changed(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<Self>) {
        let Some(prettier_store) = self.as_local().map(|s| s.prettier_store.clone()) else {
            return;
        };
        let buffer = buffer.read(cx);
        if buffer.language().is_none() {
            return;
        }
        let settings = LanguageSettings::for_buffer(buffer, cx);
        if settings.prettier.allowed
            && let Some(prettier_plugins) = prettier_store::prettier_plugins_for_language(&settings)
        {
            let worktree_id = File::from_dyn(buffer.file()).map(|file| file.worktree_id(cx));
            let prettier_plugins = prettier_plugins
                .iter()
                .map(|plugin| Arc::from(plugin.as_str()))
                .collect::<Vec<_>>();
            prettier_store.update(cx, |prettier_store, cx| {
                prettier_store.install_default_prettier(
                    worktree_id,
                    prettier_plugins.into_iter(),
                    cx,
                )
            })
        }
    }

    fn on_buffer_added(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<Self>) -> Result<()> {
        buffer
            .read(cx)
            .set_language_registry(self.languages.clone());

        cx.subscribe(buffer, |this, buffer, event, cx| {
            this.on_buffer_event(buffer, event, cx);
        })
        .detach();

        self.parse_modeline(buffer, cx);
        self.detect_language_for_buffer(buffer, cx);
        if let Some(local) = self.as_local_mut() {
            local.initialize_buffer(buffer, cx);
        }

        Ok(())
    }

    pub fn refresh_background_diagnostics_for_buffers(
        &mut self,
        buffers: HashSet<BufferId>,
        cx: &mut Context<Self>,
    ) -> Shared<Task<()>> {
        let Some(local) = self.as_local_mut() else {
            return Task::ready(()).shared();
        };
        for buffer in buffers {
            if local.buffers_to_refresh_hash_set.insert(buffer) {
                local.buffers_to_refresh_queue.push_back(buffer);
                if local.buffers_to_refresh_queue.len() == 1 {
                    local._background_diagnostics_worker =
                        Self::background_diagnostics_worker(cx).shared();
                }
            }
        }

        local._background_diagnostics_worker.clone()
    }

    fn refresh_next_buffer(&mut self, cx: &mut Context<Self>) -> Option<Task<Result<()>>> {
        let buffer_store = self.buffer_store.clone();
        let local = self.as_local_mut()?;
        while let Some(buffer_id) = local.buffers_to_refresh_queue.pop_front() {
            local.buffers_to_refresh_hash_set.remove(&buffer_id);
            if let Some(buffer) = buffer_store.read(cx).get(buffer_id) {
                return Some(self.pull_diagnostics_for_buffer(buffer, cx));
            }
        }
        None
    }

    fn background_diagnostics_worker(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(CROSS_BUFFER_DIAGNOSTICS_PULL_DELAY)
                    .await;
                let Ok(Some(task)) = this.update(cx, |this, cx| this.refresh_next_buffer(cx))
                else {
                    return;
                };
                task.await.log_err();
            }
        })
    }

    fn on_buffer_reloaded(&mut self, buffer: Entity<Buffer>, cx: &mut Context<Self>) {
        if self.parse_modeline(&buffer, cx) {
            self.detect_language_for_buffer(&buffer, cx);
        }

        let buffer_id = buffer.read(cx).remote_id();
        let task = self.pull_diagnostics_for_buffer(buffer, cx);
        self.buffer_reload_tasks.insert(buffer_id, task);
    }

    pub(crate) fn register_buffer_with_language_servers(
        &mut self,
        buffer: &Entity<Buffer>,
        only_register_servers: HashSet<LanguageServerSelector>,
        cx: &mut Context<Self>,
    ) -> OpenLspBufferHandle {
        let buffer_id = buffer.read(cx).remote_id();
        let handle = OpenLspBufferHandle(cx.new(|_| OpenLspBuffer(buffer.clone())));
        if let Some(local) = self.as_local_mut() {
            let refcount = local.registered_buffers.entry(buffer_id).or_insert(0);
            *refcount += 1;

            // We run early exits on non-existing buffers AFTER we mark the buffer as registered in order to handle buffer saving.
            // When a new unnamed buffer is created and saved, we will start loading it's language. Once the language is loaded, we go over all "language-less" buffers and try to fit that new language
            // with them. However, we do that only for the buffers that we think are open in at least one editor; thus, we need to keep tab of unnamed buffers as well, even though they're not actually registered with any language
            // servers in practice (we don't support non-file URI schemes in our LSP impl).
            let Some(file) = File::from_dyn(buffer.read(cx).file()) else {
                return handle;
            };
            if !file.is_local() {
                return handle;
            }

            if *refcount == 1 {
                local.register_buffer_with_language_servers(
                    buffer,
                    only_register_servers,
                    LanguageServerStartMode::Automatic,
                    cx,
                );
            }
            cx.observe_release(&handle.0, move |lsp_store, buffer, cx| {
                let refcount = {
                    let local = lsp_store.as_local_mut().unwrap();
                    let Some(refcount) = local.registered_buffers.get_mut(&buffer_id) else {
                        debug_panic!("bad refcounting");
                        return;
                    };

                    *refcount -= 1;
                    *refcount
                };
                if refcount == 0 {
                    lsp_store.cleanup_buffer_lsp_data(buffer_id);
                    let local = lsp_store.as_local_mut().unwrap();
                    local.registered_buffers.remove(&buffer_id);

                    local.buffers_opened_in_servers.remove(&buffer_id);
                    if let Some(file) = File::from_dyn(buffer.0.read(cx).file()).cloned() {
                        local.unregister_old_buffer_from_language_servers(&buffer.0, &file, cx);

                        let buffer_abs_path = file.abs_path(cx);
                        for (_, buffer_pull_diagnostics_result_ids) in
                            &mut local.buffer_pull_diagnostics_result_ids
                        {
                            buffer_pull_diagnostics_result_ids.retain(|_, buffer_result_ids| {
                                buffer_result_ids.remove(&buffer_abs_path);
                                !buffer_result_ids.is_empty()
                            });
                        }

                        // Closing the buffer does not change which servers are relevant
                        // to its path, so pushed diagnostics stay: a running server may
                        // still describe the file. Pulled document diagnostics need an
                        // open document to be refreshed, so they are dropped, except for
                        // servers whose workspace pull still owns the path's verdict.
                        let servers_to_clear = local
                            .language_servers
                            .keys()
                            .copied()
                            .filter(|server_id| {
                                !local.server_pulls_workspace_diagnostics(*server_id)
                            })
                            .collect::<Vec<_>>();
                        lsp_store.clear_path_diagnostics_for_servers(
                            buffer_abs_path,
                            servers_to_clear,
                            |_, diagnostic, _| {
                                diagnostic.source_kind != DiagnosticSourceKind::Pulled
                            },
                            cx,
                        );
                    }
                }
            })
            .detach();
        } else if let Some((upstream_client, upstream_project_id)) = self.upstream_client() {
            let buffer_id = buffer.read(cx).remote_id().to_proto();
            cx.background_spawn(async move {
                upstream_client
                    .request(proto::RegisterBufferWithLanguageServers {
                        project_id: upstream_project_id,
                        buffer_id,
                        only_servers: only_register_servers
                            .into_iter()
                            .map(|selector| {
                                let selector = match selector {
                                    LanguageServerSelector::Id(language_server_id) => {
                                        proto::language_server_selector::Selector::ServerId(
                                            language_server_id.to_proto(),
                                        )
                                    }
                                    LanguageServerSelector::Name(language_server_name) => {
                                        proto::language_server_selector::Selector::Name(
                                            language_server_name.to_string(),
                                        )
                                    }
                                };
                                proto::LanguageServerSelector {
                                    selector: Some(selector),
                                }
                            })
                            .collect(),
                    })
                    .await
            })
            .detach();
        } else {
            // Our remote connection got closed
        }
        handle
    }

    fn maintain_buffer_languages(
        languages: Arc<LanguageRegistry>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let mut subscription = languages.subscribe();
        let mut prev_reload_count = languages.reload_count();
        cx.spawn(async move |this, cx| {
            while let Some(()) = subscription.next().await {
                if let Some(this) = this.upgrade() {
                    // If the language registry has been reloaded, then remove and
                    // re-assign the languages on all open buffers.
                    let reload_count = languages.reload_count();
                    if reload_count > prev_reload_count {
                        prev_reload_count = reload_count;
                        this.update(cx, |this, cx| {
                            this.buffer_store.clone().update(cx, |buffer_store, cx| {
                                for buffer in buffer_store.buffers() {
                                    if let Some(f) = File::from_dyn(buffer.read(cx).file()).cloned()
                                    {
                                        // Detach before the language is unassigned: the
                                        // detachment resolves the buffer's servers through
                                        // its current language, and with the language gone
                                        // it skips didClose and leaks the per-server state
                                        // while still dropping the snapshots.
                                        if let Some(local) = this.as_local_mut()
                                            && local
                                                .registered_buffers
                                                .contains_key(&buffer.read(cx).remote_id())
                                            && let Some(file_url) =
                                                file_path_to_lsp_url(&f.abs_path(cx)).log_err()
                                        {
                                            local.unregister_buffer_from_language_servers(
                                                &buffer, &file_url, cx,
                                            );
                                        }
                                        buffer.update(cx, |buffer, cx| {
                                            buffer.set_language_async(None, cx)
                                        });
                                    }
                                }
                            });
                        });
                    }

                    this.update(cx, |this, cx| {
                        let mut buffers_to_detect = Vec::new();
                        let mut buffers_with_language = Vec::new();
                        let mut buffers_with_unknown_injections = Vec::new();
                        for handle in this.buffer_store.read(cx).buffers() {
                            let buffer = handle.read(cx);
                            if buffer.language().is_none()
                                || buffer.language() == Some(&*language::PLAIN_TEXT)
                                || (buffer.file().is_some()
                                    && buffer.content_language_detection_enabled())
                            {
                                buffers_to_detect.push(handle);
                            } else {
                                if buffer.contains_unknown_injections() {
                                    buffers_with_unknown_injections.push(handle.clone());
                                }
                                buffers_with_language.push(handle);
                            }
                        }

                        // Deprioritize the invisible worktrees so main worktrees' language servers can be started first,
                        // and reused later in the invisible worktrees.
                        buffers_to_detect.sort_by_key(|buffer| {
                            Reverse(
                                File::from_dyn(buffer.read(cx).file())
                                    .map(|file| file.worktree.read(cx).is_visible()),
                            )
                        });

                        for buffer in buffers_to_detect {
                            this.detect_language_for_buffer(&buffer, cx);
                            if let Some(local) = this.as_local_mut() {
                                local.initialize_buffer(&buffer, cx);
                                if local
                                    .registered_buffers
                                    .contains_key(&buffer.read(cx).remote_id())
                                {
                                    local.register_buffer_with_language_servers(
                                        &buffer,
                                        HashSet::default(),
                                        LanguageServerStartMode::Automatic,
                                        cx,
                                    );
                                }
                            }
                        }

                        // Also register buffers that already have a language with
                        // any newly-available language servers (e.g., from extensions
                        // that finished loading after buffers were restored).
                        if let Some(local) = this.as_local_mut() {
                            for buffer in buffers_with_language {
                                if local
                                    .registered_buffers
                                    .contains_key(&buffer.read(cx).remote_id())
                                {
                                    local.register_buffer_with_language_servers(
                                        &buffer,
                                        HashSet::default(),
                                        LanguageServerStartMode::Automatic,
                                        cx,
                                    );
                                }
                            }
                        }

                        for buffer in buffers_with_unknown_injections {
                            buffer.update(cx, |buffer, cx| buffer.reparse(cx, false));
                        }
                    });
                }
            }
        })
    }

    fn parse_modeline(&mut self, buffer_handle: &Entity<Buffer>, cx: &mut Context<Self>) -> bool {
        let buffer = buffer_handle.read(cx);
        let content = buffer.as_rope();

        let modeline_settings = {
            let settings_store = cx.global::<SettingsStore>();
            let modeline_lines = settings_store
                .raw_user_settings()
                .and_then(|s| s.content.modeline_lines)
                .or(settings_store.raw_default_settings().modeline_lines)
                .unwrap_or(5);

            const MAX_MODELINE_BYTES: usize = 1024;

            let first_bytes =
                content.clip_offset(content.len().min(MAX_MODELINE_BYTES), Bias::Left);
            let mut first_lines = Vec::new();
            let mut lines = content.chunks_in_range(0..first_bytes).lines();
            for _ in 0..modeline_lines {
                if let Some(line) = lines.next() {
                    first_lines.push(line.to_string());
                } else {
                    break;
                }
            }
            let first_lines_ref: Vec<_> = first_lines.iter().map(|line| line.as_str()).collect();

            let last_start =
                content.clip_offset(content.len().saturating_sub(MAX_MODELINE_BYTES), Bias::Left);
            let mut last_lines = Vec::new();
            let mut lines = content
                .reversed_chunks_in_range(last_start..content.len())
                .lines();
            for _ in 0..modeline_lines {
                if let Some(line) = lines.next() {
                    last_lines.push(line.to_string());
                } else {
                    break;
                }
            }
            let last_lines_ref: Vec<_> =
                last_lines.iter().rev().map(|line| line.as_str()).collect();
            modeline::parse_modeline(&first_lines_ref, &last_lines_ref)
        };

        log::debug!("Parsed modeline settings: {:?}", modeline_settings);

        buffer_handle.update(cx, |buffer, cx| buffer.set_modeline(modeline_settings, cx))
    }

    fn detect_language_for_buffer(
        &mut self,
        buffer_handle: &Entity<Buffer>,
        cx: &mut Context<Self>,
    ) {
        // If the buffer has a language, set it and start the language server if we haven't already.
        let buffer = buffer_handle.read(cx);
        let Some(file) = buffer.file() else {
            return;
        };
        let content = buffer.as_rope();
        let modeline_settings = buffer.modeline().map(Arc::as_ref);

        let available_language = if let Some(ModelineSettings {
            mode: Some(mode_name),
            ..
        }) = modeline_settings
        {
            self.languages
                .available_language_for_modeline_name(mode_name)
                .map(|language| language.id())
        } else {
            self.languages.language_for_file(file, Some(content), cx)
        };
        if let Some(language_id) = available_language {
            if let Some(Ok(Ok(new_language))) =
                self.languages.load_language(language_id).now_or_never()
            {
                buffer_handle.update(cx, |buffer, _| {
                    buffer.set_content_language_detection_enabled(false);
                });
                self.set_language_for_buffer(buffer_handle, new_language, cx);
            }
        } else {
            cx.emit(LspStoreEvent::LanguageDetected {
                buffer: buffer_handle.clone(),
                new_language: None,
            });
        }
    }

    pub(crate) fn set_language_for_buffer(
        &mut self,
        buffer_entity: &Entity<Buffer>,
        new_language: Arc<Language>,
        cx: &mut Context<Self>,
    ) {
        let buffer = buffer_entity.read(cx);
        let buffer_file = buffer.file().cloned();
        let buffer_id = buffer.remote_id();
        let mut detached_servers = Vec::new();
        let mut detached_abs_path = None;
        if let Some(local_store) = self.as_local_mut()
            && local_store.registered_buffers.contains_key(&buffer_id)
            && let Some(abs_path) =
                File::from_dyn(buffer_file.as_ref()).map(|file| file.abs_path(cx))
            && let Some(file_url) = file_path_to_lsp_url(&abs_path).log_err()
        {
            detached_servers =
                local_store.unregister_buffer_from_language_servers(buffer_entity, &file_url, cx);
            detached_abs_path = Some(abs_path);
        }
        buffer_entity.update(cx, |buffer, cx| {
            if buffer
                .language()
                .is_none_or(|old_language| !Arc::ptr_eq(old_language, &new_language))
            {
                buffer.set_language_async(Some(new_language.clone()), cx);
            }
        });

        let settings = LanguageSettings::resolve(
            Some(&buffer_entity.read(cx)),
            Some(&new_language.name()),
            cx,
        );
        let buffer_file = File::from_dyn(buffer_file.as_ref());

        let worktree_id = if let Some(file) = buffer_file {
            let worktree = file.worktree.clone();

            if let Some(local) = self.as_local_mut()
                && local.registered_buffers.contains_key(&buffer_id)
            {
                local.register_buffer_with_language_servers(
                    buffer_entity,
                    HashSet::default(),
                    LanguageServerStartMode::Automatic,
                    cx,
                );
            }
            Some(worktree.read(cx).id())
        } else {
            None
        };

        // A detached server keeps running and may legitimately re-publish for this path,
        // since publishes are applied by path with no regard for registration. So only
        // drop what it already said: clear the (path, server) diagnostics everywhere,
        // exempting servers whose workspace-diagnostics pull owns the verdict, mirroring
        // the buffer-close path. Anything a live server still asserts comes back on its
        // next publish; a verdict from a server that stopped tracking the file has no
        // other way to ever go away.
        if let Some(abs_path) = detached_abs_path
            && !detached_servers.is_empty()
        {
            let servers_to_clear = if let Some(local) = self.as_local() {
                let reattached_servers = buffer_entity.update(cx, |buffer, cx| {
                    local.language_server_ids_for_buffer(buffer, cx)
                });
                detached_servers
                    .into_iter()
                    .filter(|server_id| !reattached_servers.contains(server_id))
                    .filter(|server_id| !local.server_pulls_workspace_diagnostics(*server_id))
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            if let Some(lsp_data) = self.lsp_data.get_mut(&buffer_id) {
                for server_id in &servers_to_clear {
                    lsp_data.remove_server_data(*server_id);
                }
            }
            self.clear_path_diagnostics_for_servers(
                abs_path,
                servers_to_clear,
                |_, _, _| false,
                cx,
            );
        }

        if settings.prettier.allowed
            && let Some(prettier_plugins) = prettier_store::prettier_plugins_for_language(&settings)
        {
            let prettier_store = self.as_local().map(|s| s.prettier_store.clone());
            if let Some(prettier_store) = prettier_store {
                prettier_store.update(cx, |prettier_store, cx| {
                    prettier_store.install_default_prettier(
                        worktree_id,
                        prettier_plugins.iter().map(|s| Arc::from(s.as_str())),
                        cx,
                    )
                })
            }
        }

        cx.emit(LspStoreEvent::LanguageDetected {
            buffer: buffer_entity.clone(),
            new_language: Some(new_language),
        })
    }

    pub fn buffer_store(&self) -> Entity<BufferStore> {
        self.buffer_store.clone()
    }

    pub fn set_active_entry(&mut self, active_entry: Option<ProjectEntryId>) {
        self.active_entry = active_entry;
    }

    pub(crate) fn send_diagnostic_summaries(&self, worktree: &mut Worktree) {
        if let Some((client, downstream_project_id)) = self.downstream_client.clone()
            && let Some(diangostic_summaries) = self.diagnostic_summaries.get(&worktree.id())
        {
            let mut summaries = diangostic_summaries.iter().flat_map(|(path, summaries)| {
                summaries
                    .iter()
                    .map(|(server_id, summary)| summary.to_proto(*server_id, path.as_ref()))
            });
            if let Some(summary) = summaries.next() {
                client
                    .send(proto::UpdateDiagnosticSummary {
                        project_id: downstream_project_id,
                        worktree_id: worktree.id().to_proto(),
                        summary: Some(summary),
                        more_summaries: summaries.collect(),
                    })
                    .log_err();
            }
        }
    }

    fn is_capable_for_proto_request<R>(
        &self,
        buffer: &Entity<Buffer>,
        request: &R,
        cx: &App,
    ) -> bool
    where
        R: LspCommand,
    {
        self.check_if_any_relevant_text_document_server_matches(
            buffer,
            <R::LspRequest as lsp::request::Request>::METHOD,
            |_, capabilities| request.check_capabilities(capabilities),
            cx,
        )
    }

    pub fn relevant_server_ids_for_capability_check(
        &self,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> HashSet<LanguageServerId> {
        let buffer_id = buffer.read(cx).remote_id();
        if let Some(local) = self.as_local() {
            return local
                .buffers_opened_in_servers
                .get(&buffer_id)
                .into_iter()
                .flatten()
                .copied()
                .collect();
        }

        let Some(language) = buffer.read(cx).language().cloned() else {
            return HashSet::default();
        };
        let registered_language_servers = self
            .languages
            .lsp_adapters(&language.name())
            .into_iter()
            .map(|lsp_adapter| lsp_adapter.name())
            .collect::<HashSet<_>>();
        self.language_server_statuses
            .iter()
            .filter_map(|(server_id, server_status)| {
                registered_language_servers
                    .contains(&server_status.name)
                    .then_some(*server_id)
            })
            .collect()
    }

    fn synced_server_capabilities(&self, server: &LanguageServer) -> SyncedServerCapabilities {
        let (initial_server_capabilities, text_document_registrations) = self
            .as_local()
            .map(|local| {
                let initial_server_capabilities = local
                    .initial_server_capabilities
                    .get(&server.server_id())
                    .cloned();
                let text_document_registrations = local
                    .language_server_dynamic_registrations
                    .get(&server.server_id())
                    .map(|registrations| {
                        registrations
                            .text_documents
                            .iter()
                            .filter(|(_, registrations)| !registrations.is_empty())
                            .map(|(method, registrations)| (method.clone(), registrations.clone()))
                            .collect::<dynamic_registration::TextDocumentRegistrations>()
                    })
                    .filter(|registrations| !registrations.is_empty());
                (initial_server_capabilities, text_document_registrations)
            })
            .unwrap_or_default();
        SyncedServerCapabilities {
            server_capabilities: server.capabilities(),
            initial_server_capabilities,
            text_document_registrations,
        }
    }

    fn serialize_synced_server_capabilities(
        &self,
        server: &LanguageServer,
    ) -> serde_json::Result<String> {
        serde_json::to_string(&self.synced_server_capabilities(server))
    }

    fn notify_server_capabilities_updated(&self, server: &LanguageServer, cx: &mut Context<Self>) {
        let Some(capabilities) = self.serialize_synced_server_capabilities(server).log_err() else {
            return;
        };
        let message =
            proto::update_language_server::Variant::MetadataUpdated(proto::ServerMetadataUpdated {
                capabilities: Some(capabilities),
                binary: Some(proto::LanguageServerBinaryInfo {
                    path: server.binary().path.to_string_lossy().into_owned(),
                    arguments: server
                        .binary()
                        .arguments
                        .iter()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect(),
                }),
                configuration: serde_json::to_string(server.configuration()).ok(),
                workspace_folders: server
                    .workspace_folders()
                    .iter()
                    .map(|uri| uri.to_string())
                    .collect(),
            });
        if let Some((downstream_client, project_id)) = self.downstream_client.as_ref() {
            downstream_client
                .send(proto::UpdateLanguageServer {
                    project_id: *project_id,
                    server_name: Some(server.name().to_string()),
                    language_server_id: server.server_id().to_proto(),
                    variant: Some(message.clone()),
                })
                .context("sending server metadata downstream")
                .log_err();
        }
        cx.emit(LspStoreEvent::LanguageServerUpdate {
            language_server_id: server.server_id(),
            name: Some(server.name()),
            message,
        });
    }

    pub(crate) fn insert_synced_server_capabilities(
        &mut self,
        server_id: LanguageServerId,
        capabilities_json: &str,
    ) {
        if let Some(capabilities) =
            serde_json::from_str::<SyncedServerCapabilities>(capabilities_json).log_err()
        {
            self.lsp_server_capabilities
                .insert(server_id, capabilities.server_capabilities);
            match capabilities.initial_server_capabilities {
                Some(capabilities) => {
                    self.lsp_server_initial_capabilities
                        .insert(server_id, capabilities);
                }
                None => {
                    self.lsp_server_initial_capabilities.remove(&server_id);
                }
            }
            match capabilities.text_document_registrations {
                Some(registrations) => {
                    self.lsp_server_text_document_registrations
                        .insert(server_id, registrations);
                }
                None => {
                    self.lsp_server_text_document_registrations
                        .remove(&server_id);
                }
            }
        }
    }

    fn refresh_document_highlights(
        &mut self,
        for_server: Option<LanguageServerId>,
        cx: &mut Context<Self>,
    ) {
        cx.emit(LspStoreEvent::RefreshDocumentHighlights {
            server_id: for_server,
        });
        if let Some((downstream_client, project_id)) = self.downstream_client.as_ref() {
            downstream_client
                .send(proto::RefreshDocumentHighlights {
                    project_id: *project_id,
                    server_id: for_server.map(|server_id| server_id.to_proto()),
                })
                .context("sending refresh document highlights downstream")
                .log_err();
        }
    }

    async fn handle_refresh_document_highlights(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::RefreshDocumentHighlights>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        lsp_store.update(&mut cx, |lsp_store, cx| {
            let server_id = envelope.payload.server_id.map(LanguageServerId::from_proto);
            lsp_store.refresh_document_highlights(server_id, cx);
        });
        Ok(proto::Ack {})
    }

    fn remote_document_selector_context(
        &self,
        server_id: LanguageServerId,
        language: Option<&LanguageName>,
        path: DocumentSelectorPath,
    ) -> Option<DocumentSelectorContext> {
        let language = language?;
        let server_name = &self.language_server_statuses.get(&server_id)?.name;
        // Without the host's adapter we cannot compute its language id. Callers that the host
        // re-filters may fail open, while consumers of synced metadata must fail closed.
        let language_id = self
            .languages
            .lsp_adapters(language)
            .iter()
            .find(|adapter| &adapter.name() == server_name)
            .map(|adapter| adapter.language_id(language))?;
        Some(DocumentSelectorContext {
            language_id: Some(language_id),
            scheme: "file",
            path,
        })
    }

    fn remote_text_document_capability_matches(
        &self,
        buffer: &Entity<Buffer>,
        server_id: LanguageServerId,
        method: &str,
        check: impl FnMut(AdapterServerCapabilities<'_>) -> bool,
        cx: &App,
    ) -> bool {
        let registration_method = text_document_registration_method(method);
        let buffer = buffer.read(cx);
        let language = buffer.language().map(|language| language.name());
        let path = File::from_dyn(buffer.file()).map_or(DocumentSelectorPath::Unknown, |file| {
            DocumentSelectorPath::for_file(file, cx)
        });
        let context = self.remote_document_selector_context(server_id, language.as_ref(), path);
        remote_text_document_capabilities_match(
            self.lsp_server_initial_capabilities.get(&server_id),
            self.lsp_server_capabilities.get(&server_id),
            self.lsp_server_text_document_registrations
                .get(&server_id)
                .and_then(|registrations| registrations.get(registration_method)),
            context.as_ref(),
            check,
        )
    }

    pub(crate) fn text_document_capability_matches_for_server(
        &self,
        buffer: &Entity<Buffer>,
        server_id: LanguageServerId,
        method: &str,
        mut check: impl FnMut(AdapterServerCapabilities<'_>) -> bool,
        cx: &mut App,
    ) -> bool {
        if let Some(local) = self.as_local() {
            return buffer.update(cx, |buffer, cx| {
                let Some((adapter, server)) = local
                    .language_servers_for_buffer(buffer, cx)
                    .find(|(_, server)| server.server_id() == server_id)
                else {
                    return false;
                };
                text_document_capabilities_for_buffer(local, method, buffer, adapter, server, cx)
                    .any(&mut check)
            });
        }

        self.remote_text_document_capability_matches(buffer, server_id, method, check, cx)
    }

    fn check_if_any_relevant_text_document_server_matches<F>(
        &self,
        buffer: &Entity<Buffer>,
        method: &str,
        mut check: F,
        cx: &App,
    ) -> bool
    where
        F: FnMut(&lsp::LanguageServerName, AdapterServerCapabilities<'_>) -> bool,
    {
        if let Some(local) = self.as_local() {
            let buffer = buffer.read(cx);
            return local
                .buffers_opened_in_servers
                .get(&buffer.remote_id())
                .into_iter()
                .flatten()
                .filter_map(|server_id| match local.language_servers.get(server_id)? {
                    LanguageServerState::Running {
                        adapter, server, ..
                    } => Some((adapter, server)),
                    _ => None,
                })
                .any(|(adapter, server)| {
                    let server_name = server.name();
                    text_document_capabilities_for_buffer(
                        local, method, buffer, adapter, server, cx,
                    )
                    .any(|capabilities| check(&server_name, capabilities))
                });
        }

        self.relevant_server_ids_for_capability_check(buffer, cx)
            .into_iter()
            .filter_map(|server_id| {
                Some((
                    server_id,
                    &self.language_server_statuses.get(&server_id)?.name,
                ))
            })
            .any(|(server_id, server_name)| {
                self.remote_text_document_capability_matches(
                    buffer,
                    server_id,
                    method,
                    |capabilities| check(server_name, capabilities),
                    cx,
                )
            })
    }

    pub fn supports_range_formatting(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
        settings.formatter.as_ref().iter().any(|formatter| {
            match formatter {
                Formatter::None => false,
                Formatter::Auto => {
                    settings.prettier.allowed
                        || self.check_if_any_relevant_text_document_server_matches(
                            buffer,
                            "textDocument/rangeFormatting",
                            |_, capabilities| {
                                server_capabilities_support_range_formatting(
                                    &capabilities.server_capabilities,
                                )
                            },
                            cx,
                        )
                }
                Formatter::Prettier => true,
                Formatter::External { .. } => false,
                Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current) => {
                    self.check_if_any_relevant_text_document_server_matches(
                        buffer,
                        "textDocument/rangeFormatting",
                        |_, capabilities| {
                            server_capabilities_support_range_formatting(
                                &capabilities.server_capabilities,
                            )
                        },
                        cx,
                    )
                }
                Formatter::LanguageServer(
                    settings::LanguageServerFormatterSpecifier::Specific { name },
                ) => self.check_if_any_relevant_text_document_server_matches(
                    buffer,
                    "textDocument/rangeFormatting",
                    |server_name, capabilities| {
                        server_name.0.as_ref() == name
                            && server_capabilities_support_range_formatting(
                                &capabilities.server_capabilities,
                            )
                    },
                    cx,
                ),
                // `FormatSelections` should only surface when a formatter can honor the
                // selected ranges. Code actions can still run as part of formatting, but
                // they operate on the whole buffer rather than the selected text.
                Formatter::CodeAction(_) => false,
            }
        })
    }

    fn all_capable_for_proto_request<F>(
        &self,
        buffer: &Entity<Buffer>,
        method: &str,
        mut check: F,
        cx: &App,
    ) -> Vec<(lsp::LanguageServerId, lsp::LanguageServerName)>
    where
        F: FnMut(&lsp::LanguageServerName, AdapterServerCapabilities<'_>) -> bool,
    {
        self.relevant_server_ids_for_capability_check(buffer, cx)
            .into_iter()
            .filter_map(|server_id| {
                Some((
                    server_id,
                    &self.language_server_statuses.get(&server_id)?.name,
                ))
            })
            .filter(|(server_id, server_name)| {
                self.remote_text_document_capability_matches(
                    buffer,
                    *server_id,
                    method,
                    |capabilities| check(server_name, capabilities),
                    cx,
                )
            })
            .map(|(server_id, server_name)| (server_id, server_name.clone()))
            .collect()
    }

    pub fn request_lsp<R>(
        &mut self,
        buffer: Entity<Buffer>,
        server: LanguageServerToQuery,
        request: R,
        cx: &mut Context<Self>,
    ) -> Task<Result<R::Response>>
    where
        R: LspCommand,
        <R::LspRequest as lsp::request::Request>::Result: Send,
        <R::LspRequest as lsp::request::Request>::Params: Send,
    {
        if let Some((upstream_client, upstream_project_id)) = self.upstream_client() {
            return self.send_lsp_proto_request(
                buffer,
                upstream_client,
                upstream_project_id,
                request,
                cx,
            );
        }

        let query_outcome = buffer.update(cx, |buffer, cx| {
            let mut early_response = None;
            if let Some(local) = self.as_local() {
                for (adapter, language_server) in local.language_servers_for_buffer(buffer, cx) {
                    if let LanguageServerToQuery::Other(id) = server
                        && language_server.server_id() != id
                    {
                        continue;
                    }
                    let mut applicable_capabilities =
                        applicable_lsp_command_capabilities_for_buffer(
                            local,
                            &request,
                            buffer,
                            adapter,
                            language_server,
                            cx,
                        )
                        .peekable();
                    if applicable_capabilities.peek().is_some() {
                        match request.response_without_request(&mut applicable_capabilities) {
                            None => {
                                return LanguageServerQueryOutcome::Query(Arc::clone(
                                    language_server,
                                ));
                            }
                            Some(response) => {
                                if early_response.is_none() {
                                    early_response = Some(response);
                                }
                            }
                        }
                    }
                    if let LanguageServerToQuery::Other(_) = server {
                        break;
                    }
                }
            }
            LanguageServerQueryOutcome::Respond(early_response.unwrap_or_default())
        });
        let language_server = match query_outcome {
            LanguageServerQueryOutcome::Query(language_server) => language_server,
            LanguageServerQueryOutcome::Respond(response) => return Task::ready(Ok(response)),
        };

        let file = File::from_dyn(buffer.read(cx).file()).and_then(File::as_local);

        let Some(file) = file else {
            return Task::ready(Ok(Default::default()));
        };

        let lsp_params =
            match request.to_lsp(&file.abs_path(cx), buffer.read(cx), &language_server, cx) {
                Ok(lsp_params) => lsp_params,
                Err(err) => {
                    let err = err.context(format!(
                        "{} via {} failed",
                        request.display_name(),
                        language_server.name(),
                    ));
                    let message = format!("{err:#}");
                    if should_log_lsp_request_failure(&message) {
                        log::warn!("{message}");
                    }
                    return Task::ready(Err(err));
                }
            };

        let status = request.status();
        let request_timeout = ProjectSettings::get_global(cx)
            .global_lsp_settings
            .get_request_timeout();

        cx.spawn(async move |this, cx| {
            let lsp_request = language_server.request::<R::LspRequest>(lsp_params, request_timeout);

            let id = lsp_request.id();
            let _cleanup = if status.is_some() {
                let token = ProgressToken::String(SharedString::from(format!("zed-request-{id}")));
                cx.update(|cx| {
                    this.update(cx, |this, cx| {
                        this.on_lsp_work_start(
                            language_server.server_id(),
                            token.clone(),
                            LanguageServerProgress {
                                is_disk_based_diagnostics_progress: false,
                                is_cancellable: false,
                                title: status.clone(),
                                message: None,
                                percentage: None,
                                last_update_at: cx.background_executor().now(),
                            },
                            cx,
                        );
                    })
                })
                .log_err();

                Some(defer(|| {
                    cx.update(|cx| {
                        this.update(cx, |this, cx| {
                            this.on_lsp_work_end(language_server.server_id(), token, cx);
                        })
                    })
                    .log_err();
                }))
            } else {
                None
            };

            let result = lsp_request.await.into_response();

            let response = result.map_err(|err| {
                let context = format!(
                    "{} via {} failed",
                    request.display_name(),
                    language_server.name()
                );
                if should_log_lsp_response_error(&err) {
                    let message = format!("{context}: {err}");
                    if should_log_lsp_request_failure(&message) {
                        log::warn!("{message}");
                    }
                }
                err.context(context)
            })?;

            request
                .response_from_lsp(
                    response,
                    this.upgrade().context("no app context")?,
                    buffer,
                    language_server.server_id(),
                    cx.clone(),
                )
                .await
        })
    }

    fn on_settings_changed(&mut self, cx: &mut Context<Self>) {
        self.request_workspace_config_refresh();

        let new_semantic_token_rules = crate::project_settings::ProjectSettings::get_global(cx)
            .global_lsp_settings
            .semantic_token_rules
            .clone();
        self.semantic_token_config
            .update_rules(new_semantic_token_rules);
        // Always clear cached stylizers so that changes to language-specific
        // semantic token rules (e.g. from extension install/uninstall) are
        // picked up. Stylizers are recreated lazily, so this is cheap.
        self.semantic_token_config.clear_stylizers();

        let new_global_semantic_tokens_mode =
            all_language_settings(None, cx).defaults.semantic_tokens;
        if self
            .semantic_token_config
            .update_global_mode(new_global_semantic_tokens_mode)
        {
            let buffers = self.buffer_store.read(cx).buffers().collect();
            self.restart_local_language_servers_for_buffers(
                buffers,
                HashSet::default(),
                LanguageServerStartMode::Automatic,
                cx,
            );
        }

        cx.notify();
    }

    fn refresh_server_tree(&mut self, cx: &mut Context<Self>) {
        let buffer_store = self.buffer_store.clone();
        let Some(local) = self.as_local_mut() else {
            return;
        };
        let mut adapters = BTreeMap::default();
        let get_adapter = {
            let languages = local.languages.clone();
            let environment = local.environment.clone();
            let weak = local.weak.clone();
            let worktree_store = local.worktree_store.clone();
            let http_client = local.http_client.clone();
            let fs = local.fs.clone();
            move |worktree_id, cx: &mut App| {
                let worktree = worktree_store.read(cx).worktree_for_id(worktree_id, cx)?;
                Some(LocalLspAdapterDelegate::new(
                    languages.clone(),
                    &environment,
                    weak.clone(),
                    &worktree,
                    http_client.clone(),
                    fs.clone(),
                    cx,
                ))
            }
        };

        let mut messages_to_report = Vec::new();
        let (new_tree, to_stop) = {
            let mut rebase = local.lsp_tree.rebase();
            let buffers = buffer_store
                .read(cx)
                .buffers()
                .filter_map(|buffer| {
                    let raw_buffer = buffer.read(cx);
                    if !local
                        .registered_buffers
                        .contains_key(&raw_buffer.remote_id())
                    {
                        return None;
                    }
                    let file = File::from_dyn(raw_buffer.file()).cloned()?;
                    let language = raw_buffer.language().cloned()?;
                    Some((file, language, raw_buffer.remote_id()))
                })
                .sorted_by_key(|(file, _, _)| Reverse(file.worktree.read(cx).is_visible()));
            for (file, language, buffer_id) in buffers {
                let worktree_id = file.worktree_id(cx);
                let Some(worktree) = local
                    .worktree_store
                    .read(cx)
                    .worktree_for_id(worktree_id, cx)
                else {
                    continue;
                };

                if let Some((_, apply)) = local.reuse_existing_language_server(
                    rebase.server_tree(),
                    &worktree,
                    &language.name(),
                    cx,
                ) {
                    (apply)(rebase.server_tree());
                } else if let Some(lsp_delegate) = adapters
                    .entry(worktree_id)
                    .or_insert_with(|| get_adapter(worktree_id, cx))
                    .clone()
                {
                    let delegate =
                        Arc::new(ManifestQueryDelegate::new(worktree.read(cx).snapshot()));
                    let path = file
                        .path()
                        .parent()
                        .map(Arc::from)
                        .unwrap_or_else(|| file.path().clone());
                    let worktree_path = ProjectPath { worktree_id, path };
                    let abs_path = file.abs_path(cx);
                    let nodes = rebase
                        .walk(
                            worktree_path,
                            language.name(),
                            language.manifest(),
                            delegate,
                            cx,
                        )
                        .collect::<Vec<_>>();
                    for node in nodes {
                        let server_id = node.server_id_or_init(|disposition| {
                            let path = &disposition.path;
                            let workspace_folder =
                                workspace_folder_uri(worktree.read(cx), &path.path);
                            let key = LanguageServerSeed {
                                worktree_id,
                                name: disposition.server_name.clone(),
                                settings: LanguageServerSeedSettings {
                                    binary: disposition.settings.binary.clone(),
                                    initialization_options: disposition
                                        .settings
                                        .initialization_options
                                        .clone(),
                                },
                                toolchain: local.toolchain_store.read(cx).active_toolchain(
                                    path.worktree_id,
                                    &path.path,
                                    language.name(),
                                ),
                            };
                            if local.can_start_language_server(&key.name) {
                                local.language_server_ids.remove(&key);
                            }

                            let server_id = local.get_or_insert_language_server(
                                &worktree,
                                lsp_delegate.clone(),
                                disposition,
                                &language.name(),
                                LanguageServerStartMode::Automatic,
                                cx,
                            )?;
                            if let Some(state) = local.language_servers.get(&server_id)
                                && let Some(workspace_folder) = workspace_folder
                            {
                                state.add_workspace_folder(workspace_folder);
                            };
                            Some(server_id)
                        });

                        if let Some(language_server_id) = server_id {
                            messages_to_report.push(LspStoreEvent::LanguageServerUpdate {
                                language_server_id,
                                name: node.name(),
                                message:
                                    proto::update_language_server::Variant::RegisteredForBuffer(
                                        proto::RegisteredForBuffer {
                                            buffer_abs_path: abs_path
                                                .to_string_lossy()
                                                .into_owned(),
                                            buffer_id: buffer_id.to_proto(),
                                        },
                                    ),
                            });
                        }
                    }
                } else {
                    continue;
                }
            }
            rebase.finish()
        };
        for message in messages_to_report {
            cx.emit(message);
        }
        local.lsp_tree = new_tree;
        for (id, _) in to_stop {
            self.stop_local_language_server(id, cx).detach();
        }
    }

    fn can_resolve_lsp_action_for_buffer(
        &self,
        buffer: &Entity<Buffer>,
        action: &CodeAction,
        cx: &mut App,
    ) -> bool {
        match &action.lsp_action {
            LspAction::Action(_) => self.text_document_capability_matches_for_server(
                buffer,
                action.server_id,
                "textDocument/codeAction",
                |capabilities| {
                    GetCodeActions::can_resolve_actions(capabilities.server_capabilities)
                },
                cx,
            ),
            LspAction::CodeLens(_) => self.text_document_capability_matches_for_server(
                buffer,
                action.server_id,
                "textDocument/codeLens",
                |capabilities| GetCodeLens::can_resolve_lens(capabilities.server_capabilities),
                cx,
            ),
            LspAction::Command(_) => false,
        }
    }

    pub fn apply_code_action(
        &self,
        buffer_handle: Entity<Buffer>,
        mut action: CodeAction,
        push_to_history: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<ProjectTransaction>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = proto::ApplyCodeAction {
                project_id,
                buffer_id: buffer_handle.read(cx).remote_id().into(),
                action: Some(Self::serialize_code_action(&action)),
            };
            let buffer_store = self.buffer_store();
            cx.spawn(async move |_, cx| {
                let response = upstream_client
                    .request(request)
                    .await?
                    .transaction
                    .context("missing transaction")?;

                buffer_store
                    .update(cx, |buffer_store, cx| {
                        buffer_store.deserialize_project_transaction(response, push_to_history, cx)
                    })
                    .await
            })
        } else if self.mode.is_local() {
            let can_resolve = self.can_resolve_lsp_action_for_buffer(&buffer_handle, &action, cx);
            let Some((_, lang_server, request_timeout)) = buffer_handle.update(cx, |buffer, cx| {
                let request_timeout = ProjectSettings::get_global(cx)
                    .global_lsp_settings
                    .get_request_timeout();
                self.language_server_for_local_buffer(buffer, action.server_id, cx)
                    .map(|(adapter, server)| (adapter.clone(), server.clone(), request_timeout))
            }) else {
                return Task::ready(Ok(ProjectTransaction::default()));
            };

            cx.spawn(async move |this, cx| {
                LocalLspStore::try_resolve_code_action(
                    &lang_server,
                    &mut action,
                    can_resolve,
                    request_timeout,
                )
                .await
                .context("resolving a code action")?;
                if let Some(edit) = action.lsp_action.edit()
                    && (edit.changes.is_some() || edit.document_changes.is_some())
                {
                    return LocalLspStore::deserialize_workspace_edit(
                        this.upgrade().context("no app present")?,
                        edit.clone(),
                        push_to_history,
                        lang_server.clone(),
                        cx,
                    )
                    .await;
                }

                let Some(command) = action.lsp_action.command() else {
                    return Ok(ProjectTransaction::default());
                };

                let server_capabilities = lang_server.capabilities();
                let available_commands = server_capabilities
                    .execute_command_provider
                    .as_ref()
                    .map(|options| options.commands.as_slice())
                    .unwrap_or_default();

                if !available_commands.contains(&command.command) {
                    log::debug!(
                        "Skipping executeCommand for {}, not listed in language server capabilities",
                        command.command
                    );
                    return Ok(ProjectTransaction::default());
                }

                let request_timeout = cx.update(|app| {
                    ProjectSettings::get_global(app)
                        .global_lsp_settings
                        .get_request_timeout()
                });

                this.update(cx, |this, _| {
                    this.as_local_mut()
                        .unwrap()
                        .last_workspace_edits_by_language_server
                        .remove(&lang_server.server_id());
                })?;

                let _result = lang_server
                    .request_with_context::<lsp::request::ExecuteCommand>(
                        lsp::ExecuteCommandParams {
                            command: command.command.clone(),
                            arguments: command.arguments.clone().unwrap_or_default(),
                            ..lsp::ExecuteCommandParams::default()
                        },
                        request_timeout,
                        Arc::new(UserCommand),
                        Duration::ZERO,
                    )
                    .await
                    .into_response()
                    .context("execute command")?;

                return this.update(cx, |this, _| {
                    this.as_local_mut()
                        .unwrap()
                        .last_workspace_edits_by_language_server
                        .remove(&lang_server.server_id())
                        .unwrap_or_default()
                });
            })
        } else {
            Task::ready(Err(anyhow!("no upstream client and not local")))
        }
    }

    pub fn execute_lsp_command(
        &self,
        server_id: LanguageServerId,
        command: String,
        arguments: Vec<serde_json::Value>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<serde_json::Value>>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = upstream_client.request(proto::ExecuteLspCommand {
                project_id,
                language_server_id: server_id.to_proto(),
                command,
                arguments: arguments
                    .iter()
                    .map(|argument| argument.to_string())
                    .collect(),
            });
            cx.background_spawn(async move {
                let response = request.await?;
                response
                    .result
                    .map(|result| serde_json::from_str(&result))
                    .transpose()
                    .context("deserializing executeCommand result")
            })
        } else if self.mode.is_local() {
            let Some(server) = self.language_server_for_id(server_id) else {
                return Task::ready(Err(anyhow!("language server {server_id} not found")));
            };
            let available_commands = server
                .capabilities()
                .execute_command_provider
                .as_ref()
                .map(|options| options.commands.clone())
                .unwrap_or_default();
            if !available_commands.contains(&command) {
                return Task::ready(Err(anyhow!(
                    "command {command} is not advertised by the language server"
                )));
            }
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            cx.background_spawn(async move {
                server
                    .request_with_context::<lsp::request::ExecuteCommand>(
                        lsp::ExecuteCommandParams {
                            command,
                            arguments,
                            ..lsp::ExecuteCommandParams::default()
                        },
                        request_timeout,
                        Arc::new(UserCommand),
                        Duration::ZERO,
                    )
                    .await
                    .into_response()
            })
        } else {
            Task::ready(Err(anyhow!("no upstream client and not local")))
        }
    }

    pub fn resolve_code_action(
        &self,
        buffer: &Entity<Buffer>,
        mut action: CodeAction,
        cx: &mut Context<Self>,
    ) -> Task<Result<CodeAction>> {
        if action.resolved {
            return Task::ready(Ok(action));
        }
        if !self.can_resolve_lsp_action_for_buffer(buffer, &action, cx) {
            action.resolved = true;
            return Task::ready(Ok(action));
        }
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = proto::ResolveCodeAction {
                project_id,
                buffer_id: buffer.read(cx).remote_id().into(),
                action: Some(Self::serialize_code_action(&action)),
            };
            cx.background_spawn(async move {
                let response = upstream_client
                    .request(request)
                    .await
                    .context("resolve code action proto request")?;
                let action = response.action.context("missing resolved action")?;
                Self::deserialize_code_action(action)
            })
        } else if self.mode.is_local() {
            let server_id = action.server_id;
            let Some(lang_server) = buffer.update(cx, |buffer, cx| {
                self.language_server_for_local_buffer(buffer, server_id, cx)
                    .map(|(_, server)| server.clone())
            }) else {
                return Task::ready(Ok(action));
            };
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            cx.background_spawn(async move {
                LocalLspStore::try_resolve_code_action(
                    &lang_server,
                    &mut action,
                    true,
                    request_timeout,
                )
                .await
                .context("resolving a code action")?;
                Ok(action)
            })
        } else {
            Task::ready(Err(anyhow!("no upstream client and not local")))
        }
    }

    pub(super) async fn handle_resolve_code_action(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::ResolveCodeAction>,
        mut cx: AsyncApp,
    ) -> Result<proto::ResolveCodeActionResponse> {
        let action =
            Self::deserialize_code_action(envelope.payload.action.context("invalid action")?)?;
        let buffer = lsp_store.update(&mut cx, |lsp_store, cx| {
            let buffer_id = BufferId::new(envelope.payload.buffer_id)?;
            lsp_store.buffer_store.read(cx).get_existing(buffer_id)
        })?;
        let resolved = lsp_store
            .update(&mut cx, |lsp_store, cx| {
                lsp_store.resolve_code_action(&buffer, action, cx)
            })
            .await
            .context("resolving code action")?;
        Ok(proto::ResolveCodeActionResponse {
            action: Some(Self::serialize_code_action(&resolved)),
        })
    }

    pub fn apply_code_action_kind(
        &mut self,
        buffers: HashSet<Entity<Buffer>>,
        kind: CodeActionKind,
        push_to_history: bool,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<ProjectTransaction>> {
        if self.as_local().is_some() {
            cx.spawn(async move |lsp_store, cx| {
                let buffers = buffers.into_iter().collect::<Vec<_>>();
                let result = LocalLspStore::execute_code_action_kind_locally(
                    lsp_store.clone(),
                    buffers,
                    kind,
                    push_to_history,
                    cx,
                )
                .await;
                lsp_store.update(cx, |lsp_store, _| {
                    lsp_store.update_last_formatting_failure(result.as_ref().err());
                })?;
                result
            })
        } else if let Some((client, project_id)) = self.upstream_client() {
            let buffer_store = self.buffer_store();
            cx.spawn(async move |lsp_store, cx| {
                let result = client
                    .request(proto::ApplyCodeActionKind {
                        project_id,
                        kind: kind.as_str().to_owned(),
                        buffer_ids: buffers
                            .iter()
                            .map(|buffer| {
                                buffer.read_with(cx, |buffer, _| buffer.remote_id().into())
                            })
                            .collect(),
                    })
                    .await
                    .and_then(|result| result.transaction.context("missing transaction"));
                lsp_store.update(cx, |lsp_store, _| {
                    lsp_store.update_last_formatting_failure(result.as_ref().err());
                })?;

                let transaction_response = result?;
                buffer_store
                    .update(cx, |buffer_store, cx| {
                        buffer_store.deserialize_project_transaction(
                            transaction_response,
                            push_to_history,
                            cx,
                        )
                    })
                    .await
            })
        } else {
            Task::ready(Ok(ProjectTransaction::default()))
        }
    }

    pub fn resolved_hint(
        &mut self,
        buffer_id: BufferId,
        id: InlayId,
        cx: &mut Context<Self>,
    ) -> Option<ResolvedHint> {
        let buffer = self.buffer_store.read(cx).get(buffer_id)?;

        let lsp_data = self.lsp_data.get_mut(&buffer_id)?;
        let buffer_lsp_hints = &mut lsp_data.inlay_hints;
        let hint = buffer_lsp_hints.hint_for_id(id)?.clone();
        let (server_id, resolve_data) = match &hint.resolve_state {
            ResolveState::Resolved => return Some(ResolvedHint::Resolved(hint)),
            ResolveState::Resolving => {
                return Some(ResolvedHint::Resolving(
                    buffer_lsp_hints.hint_resolves.get(&id)?.clone(),
                ));
            }
            ResolveState::CanResolve(server_id, resolve_data)
                if !buffer.read(cx).has_edits_since(&lsp_data.buffer_version) =>
            {
                (*server_id, resolve_data.clone())
            }
            ResolveState::CanResolve(_, _) => return None,
        };

        let resolve_task = self.resolve_inlay_hint(hint, buffer, server_id, cx);
        let resolve_task = cx
            .spawn(async move |lsp_store, cx| {
                let resolved_hint = resolve_task.await;
                lsp_store
                    .update(cx, |lsp_store, _| {
                        let buffer_lsp_hints =
                            &mut lsp_store.lsp_data.get_mut(&buffer_id)?.inlay_hints;
                        buffer_lsp_hints.hint_resolves.remove(&id);
                        let old_inlay_hint = buffer_lsp_hints.hint_for_id(id)?;
                        match resolved_hint {
                            Ok(resolved_hint) => {
                                *old_inlay_hint = resolved_hint.clone();
                                Some(resolved_hint)
                            }
                            Err(error) => {
                                old_inlay_hint.resolve_state =
                                    ResolveState::CanResolve(server_id, resolve_data);
                                log::error!("Inlay hint resolve failed: {error:#}");
                                None
                            }
                        }
                    })
                    .ok()
                    .flatten()
            })
            .shared();
        let buffer_lsp_hints = &mut self.lsp_data.get_mut(&buffer_id)?.inlay_hints;
        let previous_task = buffer_lsp_hints
            .hint_resolves
            .insert(id, resolve_task.clone());
        debug_assert!(
            previous_task.is_none(),
            "Did not change hint's resolve state after spawning its resolve"
        );
        buffer_lsp_hints.hint_for_id(id)?.resolve_state = ResolveState::Resolving;
        Some(ResolvedHint::Resolving(resolve_task))
    }

    pub(crate) fn linked_edits(
        &mut self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<Range<Anchor>>>> {
        let snapshot = buffer.read(cx).snapshot();
        let scope = snapshot.language_scope_at(position);
        let Some(server_id) = self
            .as_local()
            .and_then(|local| {
                buffer.update(cx, |buffer, cx| {
                    local
                        .language_servers_for_buffer(buffer, cx)
                        .filter(|(_, server)| {
                            LinkedEditingRange::check_server_capabilities(&server.capabilities())
                        })
                        .filter(|(adapter, _)| {
                            scope
                                .as_ref()
                                .map(|scope| scope.language_allowed(&adapter.name))
                                .unwrap_or(true)
                        })
                        .map(|(_, server)| LanguageServerToQuery::Other(server.server_id()))
                        .next()
                })
            })
            .or_else(|| {
                self.upstream_client()
                    .is_some()
                    .then_some(LanguageServerToQuery::FirstCapable)
            })
            .filter(|_| {
                maybe!({
                    buffer.read(cx).language_at(position)?;
                    Some(
                        LanguageSettings::for_buffer_at(&buffer.read(cx), position, cx)
                            .linked_edits,
                    )
                }) == Some(true)
            })
        else {
            return Task::ready(Ok(Vec::new()));
        };

        self.request_lsp(
            buffer.clone(),
            server_id,
            LinkedEditingRange { position },
            cx,
        )
    }

    fn apply_on_type_formatting(
        &mut self,
        buffer: Entity<Buffer>,
        position: Anchor,
        trigger: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Transaction>>> {
        if let Some((client, project_id)) = self.upstream_client() {
            if !self.check_if_any_relevant_text_document_server_matches(
                &buffer,
                "textDocument/onTypeFormatting",
                |_, capabilities| {
                    OnTypeFormatting::supports_on_type_formatting(
                        &trigger,
                        &capabilities.server_capabilities,
                    )
                },
                cx,
            ) {
                return Task::ready(Ok(None));
            }
            let request = proto::OnTypeFormatting {
                project_id,
                buffer_id: buffer.read(cx).remote_id().into(),
                position: Some(serialize_anchor(&position)),
                trigger,
                version: serialize_version(&buffer.read(cx).version()),
            };
            cx.background_spawn(async move {
                client
                    .request(request)
                    .await?
                    .transaction
                    .map(language::proto::deserialize_transaction)
                    .transpose()
            })
        } else if let Some(local) = self.as_local_mut() {
            let buffer_id = buffer.read(cx).remote_id();
            local.buffers_being_formatted.insert(buffer_id);
            cx.spawn(async move |this, cx| {
                let _cleanup = defer({
                    let this = this.clone();
                    let mut cx = cx.clone();
                    move || {
                        this.update(&mut cx, |this, _| {
                            if let Some(local) = this.as_local_mut() {
                                local.buffers_being_formatted.remove(&buffer_id);
                            }
                        })
                        .ok();
                    }
                });

                buffer
                    .update(cx, |buffer, _| {
                        buffer.wait_for_edits(Some(position.timestamp()))
                    })
                    .await?;
                let Some(on_type_formatting) = this.update(cx, |this, cx| {
                    let position = position.to_point_utf16(buffer.read(cx));
                    this.on_type_format(buffer, position, trigger, false, cx)
                })?
                else {
                    return Ok(None);
                };
                on_type_formatting.await
            })
        } else {
            Task::ready(Err(anyhow!("No upstream client or local language server")))
        }
    }

    pub fn on_type_format<T: ToPointUtf16>(
        &mut self,
        buffer: Entity<Buffer>,
        position: T,
        trigger: String,
        push_to_history: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<Option<Transaction>>>> {
        if !self.check_if_any_relevant_text_document_server_matches(
            &buffer,
            "textDocument/onTypeFormatting",
            |_, capabilities| {
                OnTypeFormatting::supports_on_type_formatting(
                    &trigger,
                    &capabilities.server_capabilities,
                )
            },
            cx,
        ) {
            return None;
        }

        let position = {
            let buffer = buffer.read(cx);
            let position = position.to_point_utf16(buffer);
            buffer.anchor_before(position)
        };
        Some(self.on_type_format_impl(buffer, position, trigger, push_to_history, cx))
    }

    fn on_type_format_impl(
        &mut self,
        buffer: Entity<Buffer>,
        position: Anchor,
        trigger: String,
        push_to_history: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Transaction>>> {
        let autoindent_applied =
            buffer.update(cx, |buffer, _| buffer.wait_for_autoindent_applied());
        let options = buffer.update(cx, |buffer, cx| {
            lsp_command::lsp_formatting_options(
                LanguageSettings::for_buffer_at(buffer, position, cx).as_ref(),
            )
        });

        cx.spawn(async move |this, cx| {
            let autoindent_edit_id = match autoindent_applied {
                Some(waiter) => waiter.await?,
                None => None,
            };
            let position = buffer.read_with(cx, |buffer, _| {
                let offset = position.to_offset(buffer);
                let offset = autoindent_edit_id
                    .and_then(|edit_id| {
                        buffer
                            .edited_ranges_for_edit_ids::<usize>([&edit_id])
                            .find(|range| range.start == offset)
                    })
                    .map_or(offset, |range| range.end);
                offset.to_point_utf16(buffer)
            });
            cx.update(|cx| {
                this.update(cx, |this, cx| {
                    this.request_lsp(
                        buffer.clone(),
                        LanguageServerToQuery::FirstCapable,
                        OnTypeFormatting {
                            position,
                            trigger,
                            options,
                            push_to_history,
                        },
                        cx,
                    )
                })
            })?
            .await
        })
    }

    pub fn definitions(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<LocationLink>>>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = GetDefinitions { position };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(None));
            }

            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();

            let request_task = upstream_client.request_lsp(
                project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };
                let actions = join_all(responses.payload.into_iter().map(|response| {
                    GetDefinitions { position }.response_from_proto(
                        response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;

                Ok(Some(
                    actions
                        .into_iter()
                        .collect::<Result<Vec<Vec<_>>>>()?
                        .into_iter()
                        .flatten()
                        .dedup()
                        .collect(),
                ))
            })
        } else {
            let definitions_task = self.request_multiple_lsp_locally(
                buffer,
                Some(position),
                GetDefinitions { position },
                cx,
            );
            cx.background_spawn(async move {
                Ok(Some(
                    definitions_task
                        .await
                        .into_iter()
                        .flat_map(|(_, definitions)| definitions)
                        .dedup()
                        .collect(),
                ))
            })
        }
    }

    fn edit_prediction_definitions_for_command<C>(
        &mut self,
        buffer: &Entity<Buffer>,
        request: C,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<EditPredictionDefinition>>>
    where
        C: LspCommand<Response = Vec<EditPredictionDefinition>> + Clone,
        C::ProtoRequest: proto::LspRequestMessage,
        <C::ProtoRequest as proto::LspRequestMessage>::Response:
            Into<<C::ProtoRequest as proto::RequestMessage>::Response>,
        <C::LspRequest as lsp::request::Request>::Result: Send,
        <C::LspRequest as lsp::request::Request>::Params: Send,
    {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(Vec::new()));
            }

            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();

            let request_task = upstream_client.request_lsp(
                project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(Vec::new());
                };
                let Some(responses) = request_task.await? else {
                    return Ok(Vec::new());
                };
                let actions = join_all(responses.payload.into_iter().map(|response| {
                    request.clone().response_from_proto(
                        response.response.into(),
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;

                Ok(actions
                    .into_iter()
                    .collect::<Result<Vec<Vec<_>>>>()?
                    .into_iter()
                    .flatten()
                    .collect())
            })
        } else {
            let definitions_task =
                self.request_multiple_lsp_locally(buffer, Some(position), request, cx);
            cx.background_spawn(async move {
                Ok(definitions_task
                    .await
                    .into_iter()
                    .flat_map(|(_, definitions)| definitions)
                    .collect())
            })
        }
    }

    pub fn edit_prediction_definitions(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        include_type_definitions: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<EditPredictionDefinition>>> {
        let definitions = self.edit_prediction_definitions_for_command(
            buffer,
            GetEditPredictionDefinitions { position },
            position,
            cx,
        );
        let type_definitions = include_type_definitions.then(|| {
            self.edit_prediction_definitions_for_command(
                buffer,
                GetEditPredictionTypeDefinitions { position },
                position,
                cx,
            )
        });
        cx.background_spawn(async move {
            let mut merged = definitions.await?;
            if let Some(type_definitions) = type_definitions {
                merged.extend(type_definitions.await?);
            }
            let mut seen = HashSet::default();
            merged.retain(|definition| seen.insert(definition.clone()));
            Ok(merged)
        })
    }

    pub fn declarations(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<LocationLink>>>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = GetDeclarations { position };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(None));
            }
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = upstream_client.request_lsp(
                project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };
                let actions = join_all(responses.payload.into_iter().map(|response| {
                    GetDeclarations { position }.response_from_proto(
                        response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;

                Ok(Some(
                    actions
                        .into_iter()
                        .collect::<Result<Vec<Vec<_>>>>()?
                        .into_iter()
                        .flatten()
                        .dedup()
                        .collect(),
                ))
            })
        } else {
            let declarations_task = self.request_multiple_lsp_locally(
                buffer,
                Some(position),
                GetDeclarations { position },
                cx,
            );
            cx.background_spawn(async move {
                Ok(Some(
                    declarations_task
                        .await
                        .into_iter()
                        .flat_map(|(_, declarations)| declarations)
                        .dedup()
                        .collect(),
                ))
            })
        }
    }

    pub fn type_definitions(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<LocationLink>>>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = GetTypeDefinitions { position };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(None));
            }
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = upstream_client.request_lsp(
                project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };
                let actions = join_all(responses.payload.into_iter().map(|response| {
                    GetTypeDefinitions { position }.response_from_proto(
                        response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;

                Ok(Some(
                    actions
                        .into_iter()
                        .collect::<Result<Vec<Vec<_>>>>()?
                        .into_iter()
                        .flatten()
                        .dedup()
                        .collect(),
                ))
            })
        } else {
            let type_definitions_task = self.request_multiple_lsp_locally(
                buffer,
                Some(position),
                GetTypeDefinitions { position },
                cx,
            );
            cx.background_spawn(async move {
                Ok(Some(
                    type_definitions_task
                        .await
                        .into_iter()
                        .flat_map(|(_, type_definitions)| type_definitions)
                        .dedup()
                        .collect(),
                ))
            })
        }
    }

    pub fn implementations(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<LocationLink>>>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = GetImplementations { position };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(None));
            }

            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = upstream_client.request_lsp(
                project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };
                let actions = join_all(responses.payload.into_iter().map(|response| {
                    GetImplementations { position }.response_from_proto(
                        response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;

                Ok(Some(
                    actions
                        .into_iter()
                        .collect::<Result<Vec<Vec<_>>>>()?
                        .into_iter()
                        .flatten()
                        .dedup()
                        .collect(),
                ))
            })
        } else {
            let implementations_task = self.request_multiple_lsp_locally(
                buffer,
                Some(position),
                GetImplementations { position },
                cx,
            );
            cx.background_spawn(async move {
                Ok(Some(
                    implementations_task
                        .await
                        .into_iter()
                        .flat_map(|(_, implementations)| implementations)
                        .dedup()
                        .collect(),
                ))
            })
        }
    }

    pub fn references(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<Location>>>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = GetReferences { position };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(None));
            }

            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = upstream_client.request_lsp(
                project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };

                let locations = join_all(responses.payload.into_iter().map(|lsp_response| {
                    GetReferences { position }.response_from_proto(
                        lsp_response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await
                .into_iter()
                .collect::<Result<Vec<Vec<_>>>>()?
                .into_iter()
                .flatten()
                .dedup()
                .collect();
                Ok(Some(locations))
            })
        } else {
            let references_task = self.request_multiple_lsp_locally(
                buffer,
                Some(position),
                GetReferences { position },
                cx,
            );
            cx.background_spawn(async move {
                Ok(Some(
                    references_task
                        .await
                        .into_iter()
                        .flat_map(|(_, references)| references)
                        .dedup()
                        .collect(),
                ))
            })
        }
    }

    pub fn prepare_call_hierarchy(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<CallHierarchyItem>>>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = PrepareCallHierarchy { position };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(None));
            }

            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();

            let request_task = upstream_client.request_lsp(
                project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };
                let items = join_all(responses.payload.into_iter().map(|response| {
                    PrepareCallHierarchy { position }.response_from_proto(
                        response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;
                Ok(Some(dedup_call_hierarchy_items(
                    items
                        .into_iter()
                        .collect::<Result<Vec<Vec<_>>>>()?
                        .into_iter()
                        .flatten(),
                )))
            })
        } else {
            let task = self.request_multiple_lsp_locally(
                buffer,
                Some(position),
                PrepareCallHierarchy { position },
                cx,
            );
            cx.background_spawn(async move {
                Ok(Some(dedup_call_hierarchy_items(
                    task.await.into_iter().flat_map(|(_, items)| items),
                )))
            })
        }
    }

    pub fn incoming_calls(
        &mut self,
        item: CallHierarchyItem,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<IncomingCall>>>> {
        let buffer = item.buffer.clone();
        let server_id = item.server_id;
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = GetIncomingCalls { item };
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();

            let request_task = upstream_client.request_lsp(
                project_id,
                Some(server_id.to_proto()),
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };
                let calls = join_all(responses.payload.into_iter().map(|response| {
                    request.clone().response_from_proto(
                        response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;
                Ok(Some(
                    calls
                        .into_iter()
                        .collect::<Result<Vec<Vec<_>>>>()?
                        .into_iter()
                        .flatten()
                        .collect(),
                ))
            })
        } else {
            let task = self.request_lsp(
                buffer,
                LanguageServerToQuery::Other(server_id),
                GetIncomingCalls { item },
                cx,
            );
            cx.background_spawn(async move { Ok(Some(task.await?)) })
        }
    }

    pub fn outgoing_calls(
        &mut self,
        item: CallHierarchyItem,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<OutgoingCall>>>> {
        let buffer = item.buffer.clone();
        let server_id = item.server_id;
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = GetOutgoingCalls { item };
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();

            let request_task = upstream_client.request_lsp(
                project_id,
                Some(server_id.to_proto()),
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };
                let calls = join_all(responses.payload.into_iter().map(|response| {
                    request.clone().response_from_proto(
                        response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;
                Ok(Some(
                    calls
                        .into_iter()
                        .collect::<Result<Vec<Vec<_>>>>()?
                        .into_iter()
                        .flatten()
                        .collect(),
                ))
            })
        } else {
            let task = self.request_lsp(
                buffer,
                LanguageServerToQuery::Other(server_id),
                GetOutgoingCalls { item },
                cx,
            );
            cx.background_spawn(async move { Ok(Some(task.await?)) })
        }
    }

    pub fn code_actions(
        &mut self,
        buffer: &Entity<Buffer>,
        range: Range<Anchor>,
        kinds: Option<Vec<CodeActionKind>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<CodeAction>>>> {
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let request = GetCodeActions {
                range: range.clone(),
                kinds: kinds.clone(),
            };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(None));
            }
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = upstream_client.request_lsp(
                project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };
                let actions = join_all(responses.payload.into_iter().map(|response| {
                    GetCodeActions {
                        range: range.clone(),
                        kinds: kinds.clone(),
                    }
                    .response_from_proto(
                        response.response,
                        lsp_store.clone(),
                        buffer.clone(),
                        cx.clone(),
                    )
                }))
                .await;

                Ok(Some(
                    actions
                        .into_iter()
                        .collect::<Result<Vec<Vec<_>>>>()?
                        .into_iter()
                        .flatten()
                        .collect(),
                ))
            })
        } else {
            let all_actions_task = self.request_multiple_lsp_locally(
                buffer,
                Some(range.start),
                GetCodeActions { range, kinds },
                cx,
            );
            cx.background_spawn(async move {
                Ok(Some(
                    all_actions_task
                        .await
                        .into_iter()
                        .flat_map(|(_, actions)| actions)
                        .collect(),
                ))
            })
        }
    }

    #[inline(never)]
    pub fn completions(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        context: CompletionContext,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        let language_registry = self.languages.clone();

        if let Some((upstream_client, project_id)) = self.upstream_client() {
            let snapshot = buffer.read(cx).snapshot();
            let offset = position.to_offset(&snapshot);
            let scope = snapshot.language_scope_at(offset);
            let capable_lsps = self.all_capable_for_proto_request(
                buffer,
                "textDocument/completion",
                |server_name, capabilities| {
                    capabilities
                        .server_capabilities
                        .completion_provider
                        .is_some()
                        && scope
                            .as_ref()
                            .map(|scope| scope.language_allowed(server_name))
                            .unwrap_or(true)
                },
                cx,
            );
            if capable_lsps.is_empty() {
                return Task::ready(Ok(Vec::new()));
            }

            let requested_token = RequestedCompletionToken::new(position, &snapshot);
            let language = buffer.read(cx).language().cloned();

            let buffer = buffer.clone();

            cx.spawn(async move |this, cx| {
                let requests = join_all(
                    capable_lsps
                        .into_iter()
                        .map(|(id, server_name)| {
                            let request = GetCompletions {
                                position,
                                context: context.clone(),
                                server_id: Some(id),
                            };
                            let buffer = buffer.clone();
                            let language = language.clone();
                            let lsp_adapter = language.as_ref().and_then(|language| {
                                let adapters = language_registry.lsp_adapters(&language.name());
                                adapters
                                    .iter()
                                    .find(|adapter| adapter.name() == server_name)
                                    .or_else(|| adapters.first())
                                    .cloned()
                            });
                            let upstream_client = upstream_client.clone();
                            let response = this
                                .update(cx, |this, cx| {
                                    this.send_lsp_proto_request(
                                        buffer,
                                        upstream_client,
                                        project_id,
                                        request,
                                        cx,
                                    )
                                })
                                .log_err();
                            async move {
                                let response = response?.await.log_err()?;

                                let completions = populate_labels_for_completions(
                                    response.completions,
                                    language,
                                    lsp_adapter,
                                )
                                .await;

                                Some(CompletionResponse {
                                    completions,
                                    display_options: CompletionDisplayOptions::default(),
                                    is_incomplete: response.is_incomplete,
                                })
                            }
                        })
                        .collect::<Vec<_>>(),
                );
                let mut responses = requests.await.into_iter().flatten().collect::<Vec<_>>();
                buffer.read_with(cx, |buffer, _| {
                    requested_token.retain_valid_completions(&mut responses, &buffer.snapshot())
                });
                Ok(responses)
            })
        } else if let Some(local) = self.as_local() {
            let snapshot = buffer.read(cx).snapshot();
            let offset = position.to_offset(&snapshot);
            let scope = snapshot.language_scope_at(offset);
            let language = snapshot.language().cloned();
            let completion_settings = LanguageSettings::for_buffer(&buffer.read(cx), cx)
                .completions
                .clone();
            if !completion_settings.lsp {
                return Task::ready(Ok(Vec::new()));
            }

            let request = GetCompletions {
                position,
                context: context.clone(),
                server_id: None,
            };
            let requested_token = RequestedCompletionToken::new(position, &snapshot);
            let server_ids: Vec<_> = buffer.update(cx, |buffer, cx| {
                local
                    .language_servers_for_buffer(buffer, cx)
                    .filter(|(adapter, server)| {
                        lsp_command_allowed_for_buffer(local, &request, buffer, adapter, server, cx)
                    })
                    .filter(|(adapter, _)| {
                        scope
                            .as_ref()
                            .map(|scope| scope.language_allowed(&adapter.name))
                            .unwrap_or(true)
                    })
                    .map(|(_, server)| server.server_id())
                    .collect()
            });

            let buffer = buffer.clone();
            let lsp_timeout = completion_settings.lsp_fetch_timeout_ms;
            let lsp_timeout = if lsp_timeout > 0 {
                Some(Duration::from_millis(lsp_timeout))
            } else {
                None
            };
            cx.spawn(async move |this,  cx| {
                let mut tasks = Vec::with_capacity(server_ids.len());
                this.update(cx, |lsp_store, cx| {
                    for server_id in server_ids {
                        let lsp_adapter = lsp_store.language_server_adapter_for_id(server_id);
                        let context = lsp_store.completion_context_for_server(
                            buffer.read(cx),
                            server_id,
                            context.clone(),
                            cx,
                        );
                        let lsp_timeout = lsp_timeout
                            .map(|lsp_timeout| cx.background_executor().timer(lsp_timeout));
                        let mut timeout = cx.background_spawn(async move {
                            match lsp_timeout {
                                Some(lsp_timeout) => {
                                    lsp_timeout.await;
                                    true
                                },
                                None => false,
                            }
                        }).fuse();
                        let mut lsp_request = lsp_store.request_lsp(
                            buffer.clone(),
                            LanguageServerToQuery::Other(server_id),
                            GetCompletions {
                                position,
                                context,
                                server_id: Some(server_id),
                            },
                            cx,
                        ).fuse();
                        let new_task = cx.background_spawn(async move {
                            select_biased! {
                                response = lsp_request => anyhow::Ok(Some(response?)),
                                timeout_happened = timeout => {
                                    if timeout_happened {
                                        log::warn!("Fetching completions from server {server_id} timed out, timeout ms: {}", completion_settings.lsp_fetch_timeout_ms);
                                        Ok(None)
                                    } else {
                                        let completions = lsp_request.await?;
                                        Ok(Some(completions))
                                    }
                                },
                            }
                        });
                        tasks.push((lsp_adapter, new_task));
                    }
                })?;

                let futures = tasks.into_iter().map(async |(lsp_adapter, task)| {
                    let completion_response = task.await.ok()??;
                    let completions = populate_labels_for_completions(
                            completion_response.completions,
                            language.clone(),
                            lsp_adapter,
                        )
                        .await;
                    Some(CompletionResponse {
                        completions,
                        display_options: CompletionDisplayOptions::default(),
                        is_incomplete: completion_response.is_incomplete,
                    })
                });

                let responses: Vec<Option<CompletionResponse>> = join_all(futures).await;

                let mut responses = responses.into_iter().flatten().collect::<Vec<_>>();
                buffer.read_with(cx, |buffer, _| {
                    requested_token.retain_valid_completions(&mut responses, &buffer.snapshot())
                });
                Ok(responses)
            })
        } else {
            Task::ready(Err(anyhow!("No upstream client or local language server")))
        }
    }

    fn completion_context_for_server(
        &self,
        buffer: &Buffer,
        server_id: LanguageServerId,
        mut context: CompletionContext,
        cx: &App,
    ) -> CompletionContext {
        if context.trigger_kind != CompletionTriggerKind::TRIGGER_CHARACTER {
            return context;
        }
        let Some(local) = self.as_local() else {
            return context;
        };
        let Some(adapter) = self.language_server_adapter_for_id(server_id) else {
            return context;
        };

        let triggers =
            completion_trigger_characters_for_buffer(local, server_id, &adapter, buffer, cx);
        if !context
            .trigger_character
            .as_ref()
            .is_some_and(|trigger| triggers.contains(trigger))
        {
            context.trigger_kind = CompletionTriggerKind::INVOKED;
            context.trigger_character = None;
        }
        context
    }

    pub fn resolve_completions(
        &self,
        buffer: Entity<Buffer>,
        completion_indices: Vec<usize>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        let client = self.upstream_client();
        let buffer_id = buffer.read(cx).remote_id();
        let buffer_snapshot = buffer.read(cx).snapshot();
        let resolvable_servers = completion_indices
            .iter()
            .filter_map(|&completion_index| {
                completions.borrow()[completion_index].source.server_id()
            })
            .filter(|&server_id| {
                self.text_document_capability_matches_for_server(
                    &buffer,
                    server_id,
                    "textDocument/completion",
                    |capabilities| {
                        GetCompletions::can_resolve_completions(capabilities.server_capabilities)
                    },
                    cx,
                )
            })
            .collect::<HashSet<_>>();

        cx.spawn(async move |lsp_store, cx| {
            let request_timeout = cx.update(|app| {
                ProjectSettings::get_global(app)
                    .global_lsp_settings
                    .get_request_timeout()
            });

            let mut did_resolve = false;
            if let Some((client, project_id)) = client {
                for completion_index in completion_indices {
                    let server_id = {
                        let completion = &completions.borrow()[completion_index];
                        completion.source.server_id()
                    };
                    if let Some(server_id) = server_id {
                        if !resolvable_servers.contains(&server_id) {
                            continue;
                        }
                        if Self::resolve_completion_remote(
                            project_id,
                            server_id,
                            buffer_id,
                            completions.clone(),
                            completion_index,
                            client.clone(),
                        )
                        .await
                        .log_err()
                        .is_some()
                        {
                            did_resolve = true;
                        }
                    } else {
                        resolve_word_completion(
                            &buffer_snapshot,
                            &mut completions.borrow_mut()[completion_index],
                        );
                    }
                }
            } else {
                for completion_index in completion_indices {
                    let server_id = {
                        let completion = &completions.borrow()[completion_index];
                        completion.source.server_id()
                    };
                    if let Some(server_id) = server_id {
                        if !resolvable_servers.contains(&server_id) {
                            continue;
                        }
                        let server_and_adapter = lsp_store
                            .read_with(cx, |lsp_store, _| {
                                let server = lsp_store.language_server_for_id(server_id)?;
                                let adapter =
                                    lsp_store.language_server_adapter_for_id(server.server_id())?;
                                Some((server, adapter))
                            })
                            .ok()
                            .flatten();
                        let Some((server, adapter)) = server_and_adapter else {
                            continue;
                        };

                        let resolved = Self::resolve_completion_local(
                            server,
                            completions.clone(),
                            completion_index,
                            request_timeout,
                            true,
                        )
                        .await
                        .log_err()
                        .is_some();
                        if resolved {
                            Self::regenerate_completion_labels(
                                adapter,
                                &buffer_snapshot,
                                completions.clone(),
                                completion_index,
                            )
                            .await
                            .log_err();
                            did_resolve = true;
                        }
                    } else {
                        resolve_word_completion(
                            &buffer_snapshot,
                            &mut completions.borrow_mut()[completion_index],
                        );
                    }
                }
            }

            Ok(did_resolve)
        })
    }

    async fn resolve_completion_local(
        server: Arc<lsp::LanguageServer>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        completion_index: usize,
        request_timeout: Duration,
        can_resolve: bool,
    ) -> Result<()> {
        let server_id = server.server_id();
        if !can_resolve {
            return Ok(());
        }

        let request = {
            let completion = &completions.borrow()[completion_index];
            match &completion.source {
                CompletionSource::Lsp {
                    lsp_completion,
                    resolved,
                    server_id: completion_server_id,
                    ..
                } => {
                    if *resolved {
                        return Ok(());
                    }
                    anyhow::ensure!(
                        server_id == *completion_server_id,
                        "server_id mismatch, querying completion resolve for {server_id} but completion server id is {completion_server_id}"
                    );
                    server.request::<lsp::request::ResolveCompletionItem>(
                        *lsp_completion.clone(),
                        request_timeout,
                    )
                }
                CompletionSource::BufferWord { .. }
                | CompletionSource::Dap { .. }
                | CompletionSource::Custom => {
                    return Ok(());
                }
            }
        };
        let resolved_completion = request
            .await
            .into_response()
            .context("resolve completion")?;

        let mut completions = completions.borrow_mut();
        let completion = &mut completions[completion_index];
        if let CompletionSource::Lsp {
            lsp_completion,
            resolved,
            server_id: completion_server_id,
            ..
        } = &mut completion.source
        {
            if *resolved {
                return Ok(());
            }
            anyhow::ensure!(
                server_id == *completion_server_id,
                "server_id mismatch, applying completion resolve for {server_id} but completion server id is {completion_server_id}"
            );
            **lsp_completion = resolved_completion;
            *resolved = true;

            // We must not use any data such as sortText, filterText, insertText and textEdit to edit `Completion` since they are not supposed to change during resolve.
            // Refer: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_completion
            //
            // We still re-derive new_text here as a workaround for the specific
            // VS Code TypeScript completion resolve flow that vtsls wraps:
            // https://github.com/microsoft/vscode/blob/838b48504cd9a2338e2ca9e854da9cec990c4d57/extensions/typescript-language-features/src/languageFeatures/completions.ts#L218
            //
            // Some servers (e.g. vtsls with completeFunctionCalls) update
            // insertText/textEdit during resolve to add snippet content like
            // function call parentheses.
            //
            // vtsls resolve flow:
            //   https://github.com/yioneko/vtsls/blob/fecf52324a30e72dfab1537047556076720c1a5f/packages/service/src/service/completion.ts#L228-L244
            // vtsls converter (isSnippet / insertTextFormat):
            //   https://github.com/yioneko/vtsls/blob/28e075105d7711d635ebf8aefc971bb8e1d2fe65/packages/service/src/utils/converter.ts#L149-L200
            //
            // NB: We only update the text content here, NOT the replace/insert
            // ranges on `Completion`. Those ranges were converted to anchors from
            // the original response and stay valid across buffer edits. The LSP
            // ranges in the resolved text_edit are stale when completions are
            // cached across keystrokes (see #34094).
            let resolved_new_text = lsp_completion
                .text_edit
                .as_ref()
                .map(|edit| match edit {
                    lsp::CompletionTextEdit::Edit(e) => e.new_text.clone(),
                    lsp::CompletionTextEdit::InsertAndReplace(e) => e.new_text.clone(),
                })
                .or_else(|| lsp_completion.insert_text.clone());
            if let Some(mut resolved_new_text) = resolved_new_text {
                LineEnding::normalize(&mut resolved_new_text);
                completion.new_text = resolved_new_text;
            }
        }
        Ok(())
    }

    async fn regenerate_completion_labels(
        adapter: Arc<CachedLspAdapter>,
        snapshot: &BufferSnapshot,
        completions: Rc<RefCell<Box<[Completion]>>>,
        completion_index: usize,
    ) -> Result<()> {
        let completion_item = completions.borrow()[completion_index]
            .source
            .lsp_completion(true)
            .map(Cow::into_owned);
        if let Some(lsp_documentation) = completion_item
            .as_ref()
            .and_then(|completion_item| completion_item.documentation.clone())
        {
            let mut completions = completions.borrow_mut();
            let completion = &mut completions[completion_index];
            completion.documentation = Some(lsp_documentation.into());
        } else {
            let mut completions = completions.borrow_mut();
            let completion = &mut completions[completion_index];
            completion.documentation = Some(CompletionDocumentation::Undocumented);
        }

        let mut new_label = match completion_item {
            Some(completion_item) => {
                // Some language servers always return `detail` lazily via resolve, regardless of
                // the resolvable properties Zed advertises. Regenerate labels here to handle this.
                // See: https://github.com/yioneko/vtsls/issues/213
                let language = snapshot.language();
                match language {
                    Some(language) => {
                        adapter
                            .labels_for_completions(
                                std::slice::from_ref(&completion_item),
                                language,
                            )
                            .await?
                    }
                    None => Vec::new(),
                }
                .pop()
                .flatten()
                .unwrap_or_else(|| {
                    CodeLabel::fallback_for_completion(
                        &completion_item,
                        language.map(|language| language.as_ref()),
                    )
                })
            }
            None => CodeLabel::plain(
                completions.borrow()[completion_index].new_text.clone(),
                None,
            ),
        };
        ensure_uniform_list_compatible_label(&mut new_label);

        let mut completions = completions.borrow_mut();
        let completion = &mut completions[completion_index];
        completion.label = new_label;

        Ok(())
    }

    async fn resolve_completion_remote(
        project_id: u64,
        server_id: LanguageServerId,
        buffer_id: BufferId,
        completions: Rc<RefCell<Box<[Completion]>>>,
        completion_index: usize,
        client: AnyProtoClient,
    ) -> Result<()> {
        let lsp_completion = {
            let completion = &completions.borrow()[completion_index];
            match &completion.source {
                CompletionSource::Lsp {
                    lsp_completion,
                    resolved,
                    server_id: completion_server_id,
                    ..
                } => {
                    anyhow::ensure!(
                        server_id == *completion_server_id,
                        "remote server_id mismatch, querying completion resolve for {server_id} but completion server id is {completion_server_id}"
                    );
                    if *resolved {
                        return Ok(());
                    }
                    serde_json::to_string(lsp_completion).unwrap().into_bytes()
                }
                CompletionSource::Custom
                | CompletionSource::Dap { .. }
                | CompletionSource::BufferWord { .. } => {
                    return Ok(());
                }
            }
        };
        let request = proto::ResolveCompletionDocumentation {
            project_id,
            language_server_id: server_id.0 as u64,
            lsp_completion,
            buffer_id: buffer_id.into(),
        };

        let response = client
            .request(request)
            .await
            .context("completion documentation resolve proto request")?;
        let resolved_lsp_completion = serde_json::from_slice(&response.lsp_completion)?;
        let replace_range = response
            .old_replace_start
            .and_then(deserialize_anchor)
            .zip(response.old_replace_end.and_then(deserialize_anchor));

        let documentation = if response.documentation.is_empty() {
            CompletionDocumentation::Undocumented
        } else if response.documentation_is_markdown {
            CompletionDocumentation::MultiLineMarkdown(response.documentation.into())
        } else if response.documentation.lines().count() <= 1 {
            CompletionDocumentation::SingleLine(response.documentation.into())
        } else {
            CompletionDocumentation::MultiLinePlainText(response.documentation.into())
        };

        let mut completions = completions.borrow_mut();
        let completion = &mut completions[completion_index];
        completion.documentation = Some(documentation);
        if let CompletionSource::Lsp {
            insert_range,
            lsp_completion,
            resolved,
            server_id: completion_server_id,
            lsp_defaults: _,
        } = &mut completion.source
        {
            if replace_range.is_some() {
                let completion_insert_range = response
                    .old_insert_start
                    .and_then(deserialize_anchor)
                    .zip(response.old_insert_end.and_then(deserialize_anchor));
                *insert_range = completion_insert_range.map(|(start, end)| start..end);
            }

            if *resolved {
                return Ok(());
            }
            anyhow::ensure!(
                server_id == *completion_server_id,
                "remote server_id mismatch, applying completion resolve for {server_id} but completion server id is {completion_server_id}"
            );
            **lsp_completion = resolved_lsp_completion;
            *resolved = true;
        }

        if let Some((old_replace_start, old_replace_end)) = replace_range
            && !response.new_text.is_empty()
        {
            completion.new_text = response.new_text;
            completion.replace_range = old_replace_start..old_replace_end;
        }

        Ok(())
    }

    pub fn apply_additional_edits_for_completion(
        &self,
        buffer_handle: Entity<Buffer>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        completion_index: usize,
        push_to_history: bool,
        all_commit_ranges: Vec<Range<language::Anchor>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Transaction>>> {
        if let Some((client, project_id)) = self.upstream_client() {
            let buffer = buffer_handle.read(cx);
            let buffer_id = buffer.remote_id();
            cx.spawn(async move |_, cx| {
                let request = {
                    let completion = completions.borrow()[completion_index].clone();
                    proto::ApplyCompletionAdditionalEdits {
                        project_id,
                        buffer_id: buffer_id.into(),
                        completion: Some(Self::serialize_completion(&CoreCompletion {
                            replace_range: completion.replace_range,
                            new_text: completion.new_text,
                            source: completion.source,
                        })),
                        all_commit_ranges: all_commit_ranges
                            .iter()
                            .cloned()
                            .map(language::proto::serialize_anchor_range)
                            .collect(),
                    }
                };

                let Some(transaction) = client.request(request).await?.transaction else {
                    return Ok(None);
                };

                let transaction = language::proto::deserialize_transaction(transaction)?;
                buffer_handle
                    .update(cx, |buffer, _| {
                        buffer.wait_for_edits(transaction.edit_ids.iter().copied())
                    })
                    .await?;
                if push_to_history {
                    buffer_handle.update(cx, |buffer, _| {
                        buffer.push_transaction(transaction.clone(), Instant::now());
                        buffer.finalize_last_transaction();
                    });
                }
                Ok(Some(transaction))
            })
        } else {
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();

            let Some(server_id) = completions.borrow()[completion_index].source.server_id() else {
                return Task::ready(Ok(None));
            };
            let can_resolve = self.text_document_capability_matches_for_server(
                &buffer_handle,
                server_id,
                "textDocument/completion",
                |capabilities| {
                    GetCompletions::can_resolve_completions(capabilities.server_capabilities)
                },
                cx,
            );
            let Some(server) = buffer_handle.update(cx, |buffer, cx| {
                self.language_server_for_local_buffer(buffer, server_id, cx)
                    .map(|(_, server)| server.clone())
            }) else {
                return Task::ready(Ok(None));
            };

            cx.spawn(async move |this, cx| {
                Self::resolve_completion_local(
                    server.clone(),
                    completions.clone(),
                    completion_index,
                    request_timeout,
                    can_resolve,
                )
                .await
                .context("resolving completion")?;
                let completion = completions.borrow()[completion_index].clone();
                let additional_text_edits = completion
                    .source
                    .lsp_completion(true)
                    .as_ref()
                    .and_then(|lsp_completion| lsp_completion.additional_text_edits.clone());
                if let Some(edits) = additional_text_edits {
                    let edits = this
                        .update(cx, |this, cx| {
                            this.as_local_mut().unwrap().edits_from_lsp(
                                &buffer_handle,
                                edits,
                                server.server_id(),
                                None,
                                cx,
                            )
                        })?
                        .await?;

                    buffer_handle.update(cx, |buffer, cx| {
                        buffer.finalize_last_transaction();
                        buffer.start_transaction();

                        for (range, text) in edits {
                            // Zero-width additional edits (e.g. auto-imports at file start, or
                            // rust-analyzer's ref-match `&` insertions) only overlap the primary
                            // edit when they fall strictly inside it. Touching its boundary is fine.
                            //
                            // Ref: https://github.com/zed-industries/zed/issues/26136
                            // Ref: https://github.com/zed-industries/zed/issues/56973
                            let is_insertion = range.start.cmp(&range.end, buffer).is_eq();
                            let has_overlap = if is_insertion {
                                let insert_offset = range.start.to_offset(buffer);
                                all_commit_ranges.iter().any(|commit_range| {
                                    commit_range.start.to_offset(buffer) < insert_offset
                                        && insert_offset < commit_range.end.to_offset(buffer)
                                })
                            } else {
                                all_commit_ranges.iter().any(|commit_range| {
                                    let start_within =
                                        commit_range.start.cmp(&range.start, buffer).is_le()
                                            && commit_range.end.cmp(&range.start, buffer).is_ge();
                                    let end_within =
                                        range.start.cmp(&commit_range.end, buffer).is_le()
                                            && range.end.cmp(&commit_range.end, buffer).is_ge();
                                    start_within || end_within
                                })
                            };

                            // Skip additional edits which overlap with the primary completion edit
                            // https://github.com/zed-industries/zed/pull/1871
                            if !has_overlap {
                                buffer.edit([(range, text)], None, cx);
                            }
                        }

                        let transaction = if buffer.end_transaction(cx).is_some() {
                            let transaction = buffer.finalize_last_transaction().unwrap().clone();
                            if !push_to_history {
                                buffer.forget_transaction(transaction.id);
                            }
                            Some(transaction)
                        } else {
                            None
                        };
                        Ok(transaction)
                    })
                } else {
                    Ok(None)
                }
            })
        }
    }

    pub fn pull_diagnostics(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<LspPullDiagnostics>>>> {
        let buffer_id = buffer.read(cx).remote_id();

        if let Some((client, upstream_project_id)) = self.upstream_client() {
            // We don't really care which caps are passed into the request, as they're ignored by RPC anyways.
            let request = GetDocumentDiagnostics {
                previous_result_id: None,
                identifier: None,
                registration_id: None,
            };
            if !self.is_capable_for_proto_request(&buffer, &request, cx) {
                return Task::ready(Ok(None));
            }
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = client.request_lsp(
                upstream_project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(upstream_project_id, buffer.read(cx)),
            );
            cx.background_spawn(async move {
                // Proto requests cause the diagnostics to be pulled from language server(s) on the local side
                // and then, buffer state updated with the diagnostics received, which will be later propagated to the client.
                // Do not attempt to further process the dummy responses here.
                let _response = request_task.await?;
                Ok(None)
            })
        } else {
            let servers = buffer.update(cx, |buffer, cx| {
                self.running_language_servers_for_local_buffer(buffer, cx)
                    .map(|(adapter, server)| (adapter.clone(), server.clone()))
                    .collect::<Vec<_>>()
            });

            let pull_diagnostics = servers
                .into_iter()
                .flat_map(|(adapter, server)| {
                    let result = maybe!({
                        let local = self.as_local()?;
                        let server_id = server.server_id();
                        let mut providers_with_identifiers = Vec::new();
                        if let Some(provider) = local
                            .initial_server_capabilities
                            .get(&server_id)
                            .and_then(|capabilities| capabilities.diagnostic_provider.clone())
                        {
                            providers_with_identifiers.push((None, provider));
                        }
                        if let Some(diagnostic_registrations) = local
                            .language_server_dynamic_registrations
                            .get(&server_id)
                            .and_then(|registrations| {
                                registrations.text_documents.get("textDocument/diagnostic")
                            })
                        {
                            for (registration_id, registration) in diagnostic_registrations {
                                if !dynamic_text_document_registration_allows_buffer(
                                    registration,
                                    buffer.read(cx),
                                    &adapter,
                                    cx,
                                ) {
                                    continue;
                                }
                                let Some(provider) =
                                    registration.server_capabilities.diagnostic_provider.clone()
                                else {
                                    continue;
                                };
                                providers_with_identifiers
                                    .push((Some(registration_id.clone()), provider));
                            }
                        }
                        Some(
                            providers_with_identifiers
                                .into_iter()
                                .map(|(registration_id, dynamic_caps)| {
                                    let identifier = buffer_diagnostic_identifier(&dynamic_caps);
                                    let registration_id = registration_id.map(SharedString::from);
                                    let result_id = self.result_id_for_buffer_pull(
                                        server_id,
                                        buffer_id,
                                        &registration_id,
                                        cx,
                                    );
                                    self.request_lsp(
                                        buffer.clone(),
                                        LanguageServerToQuery::Other(server_id),
                                        GetDocumentDiagnostics {
                                            previous_result_id: result_id,
                                            registration_id,
                                            identifier,
                                        },
                                        cx,
                                    )
                                })
                                .collect::<Vec<_>>(),
                        )
                    });

                    result.unwrap_or_default()
                })
                .collect::<Vec<_>>();

            cx.background_spawn(async move {
                let mut responses = Vec::new();
                for diagnostics in join_all(pull_diagnostics).await {
                    responses.extend(diagnostics?);
                }
                Ok(Some(responses))
            })
        }
    }

    pub fn applicable_inlay_chunks(
        &mut self,
        buffer: &Entity<Buffer>,
        ranges: &[Range<text::Anchor>],
        cx: &mut Context<Self>,
    ) -> Vec<Range<BufferRow>> {
        let buffer_snapshot = buffer.read(cx).snapshot();
        let ranges = ranges
            .iter()
            .map(|range| range.to_point(&buffer_snapshot))
            .collect::<Vec<_>>();

        self.latest_lsp_data(buffer, cx)
            .inlay_hints
            .applicable_chunks(ranges.as_slice())
            .map(|chunk| chunk.row_range())
            .collect()
    }

    pub fn invalidate_inlay_hints<'a>(
        &'a mut self,
        for_buffers: impl IntoIterator<Item = &'a BufferId> + 'a,
    ) {
        for buffer_id in for_buffers {
            if let Some(lsp_data) = self.lsp_data.get_mut(buffer_id) {
                lsp_data.inlay_hints.clear();
            }
        }
    }

    pub fn inlay_hints(
        &mut self,
        invalidate: InvalidationStrategy,
        buffer: Entity<Buffer>,
        ranges: Vec<Range<text::Anchor>>,
        known_chunks: Option<(clock::Global, HashSet<Range<BufferRow>>)>,
        cx: &mut Context<Self>,
    ) -> HashMap<Range<BufferRow>, Task<Result<CacheInlayHints>>> {
        let next_hint_id = self.next_hint_id.clone();
        let capability_probe = InlayHints {
            range: text::Anchor::min_max_range_for_buffer(buffer.read(cx).remote_id()),
        };
        let current_servers = self.language_server_ids_for_request(&buffer, &capability_probe, cx);
        let lsp_data = self.latest_lsp_data(&buffer, cx);
        let query_version = lsp_data.buffer_version.clone();
        if let InvalidationStrategy::RefreshRequested { server_id } = invalidate {
            lsp_data
                .inlay_hints
                .invalidate_for_server_refresh(server_id);
        }
        let existing_inlay_hints = &mut lsp_data.inlay_hints;
        existing_inlay_hints
            .fetched_servers
            .retain(|server_id| current_servers.contains(server_id));
        let missing_servers = current_servers
            .difference(&existing_inlay_hints.fetched_servers)
            .copied()
            .collect::<HashSet<_>>();
        let known_chunks = known_chunks
            .filter(|(known_version, _)| !query_version.changed_since(known_version))
            .map(|(_, known_chunks)| known_chunks)
            .unwrap_or_default();

        let buffer_snapshot = buffer.read(cx).snapshot();
        let ranges = ranges
            .iter()
            .map(|range| range.to_point(&buffer_snapshot))
            .collect::<Vec<_>>();

        let applicable_chunks = existing_inlay_hints
            .applicable_chunks(ranges.as_slice())
            .filter(|chunk| !known_chunks.contains(&chunk.row_range()))
            .collect::<Vec<_>>();
        if applicable_chunks.is_empty() {
            return HashMap::default();
        }

        let mut chunk_hint_tasks = HashMap::default();
        for chunk in applicable_chunks {
            let cached_hints = existing_inlay_hints.cached_hints(&chunk).cloned();
            let running_fetch = existing_inlay_hints.fetched_hints(&chunk).clone();
            let servers_to_query = if cached_hints.is_none() && running_fetch.is_none() {
                Some(None)
            } else if missing_servers.is_empty() {
                None
            } else {
                Some(Some(missing_servers.clone()))
            };

            let Some(servers_to_query) = servers_to_query else {
                match running_fetch {
                    Some(running_fetch) => chunk_hint_tasks
                        .insert(chunk.row_range(), ChunkFetch::Running(running_fetch)),
                    None => chunk_hint_tasks.insert(
                        chunk.row_range(),
                        ChunkFetch::Cached(cached_hints.unwrap_or_default()),
                    ),
                };
                continue;
            };

            existing_inlay_hints
                .fetched_servers
                .extend(servers_to_query.iter().flatten().copied());
            if servers_to_query.is_none() {
                existing_inlay_hints
                    .fetched_servers
                    .extend(current_servers.iter().copied());
            }
            let queried_servers = match &servers_to_query {
                Some(servers) => servers.clone(),
                None => current_servers.clone(),
            };

            let next_hint_id = next_hint_id.clone();
            let buffer = buffer.clone();
            let query_version = query_version.clone();
            let range_to_query = chunk.anchor_range();
            let new_inlay_hints = cx
                .spawn(async move |lsp_store, cx| {
                    // Let the previous fetch merge its hints into the cache first, so
                    // that the chunk state read below contains its servers' hints too.
                    if let Some(running_fetch) = running_fetch {
                        running_fetch.await.ok();
                    }
                    let new_fetch_task = lsp_store.update(cx, |lsp_store, cx| {
                        lsp_store.fetch_inlay_hints(servers_to_query, &buffer, range_to_query, cx)
                    })?;
                    match new_fetch_task.await {
                        Ok(new_hints_by_server) => lsp_store
                            .update(cx, |lsp_store, cx| {
                                let lsp_data = lsp_store.latest_lsp_data(&buffer, cx);
                                // `chunk` indexes the chunks of the buffer version this fetch
                                // was started for. If the buffer changed meanwhile, the hint
                                // cache has been rebuilt for the new version and may hold fewer
                                // chunks, so the stale id must not be used to index it.
                                if lsp_data.buffer_version != query_version {
                                    return CacheInlayHints::default();
                                }
                                if new_hints_by_server.is_empty() {
                                    lsp_data.inlay_hints.invalidate_for_chunk(chunk);
                                } else {
                                    for (server_id, new_hints) in new_hints_by_server {
                                        let new_hints = new_hints
                                            .into_iter()
                                            .map(|new_hint| {
                                                (
                                                    InlayId::Hint(
                                                        next_hint_id
                                                            .fetch_add(1, atomic::Ordering::AcqRel),
                                                    ),
                                                    new_hint,
                                                )
                                            })
                                            .collect::<Vec<_>>();
                                        lsp_data
                                            .inlay_hints
                                            .insert_new_hints(chunk, server_id, new_hints);
                                    }
                                }
                                lsp_data
                                    .inlay_hints
                                    .cached_hints(&chunk)
                                    .cloned()
                                    .unwrap_or_default()
                            })
                            .map_err(Arc::new),
                        Err(e) => {
                            lsp_store
                                .update(cx, |lsp_store, cx| {
                                    let lsp_data = lsp_store.latest_lsp_data(&buffer, cx);
                                    if lsp_data.buffer_version == query_version {
                                        for server_id in &queried_servers {
                                            lsp_data.inlay_hints.fetched_servers.remove(server_id);
                                        }
                                    }
                                })
                                .ok();
                            Err(Arc::new(e))
                        }
                    }
                })
                .shared();

            *existing_inlay_hints.fetched_hints(&chunk) = Some(new_inlay_hints.clone());
            chunk_hint_tasks.insert(chunk.row_range(), ChunkFetch::Running(new_inlay_hints));
        }

        chunk_hint_tasks
            .into_iter()
            .map(|(row_range, chunk_fetch)| {
                let task = match chunk_fetch {
                    ChunkFetch::Cached(hints) => Task::ready(Ok(hints)),
                    ChunkFetch::Running(hints_fetch) => cx.spawn(async move |_, _| {
                        hints_fetch.await.map_err(|e| {
                            if e.error_code() != ErrorCode::Internal {
                                anyhow!(e.error_code())
                            } else {
                                anyhow!("{e:#}")
                            }
                        })
                    }),
                };
                (row_range, task)
            })
            .collect()
    }

    fn fetch_inlay_hints(
        &mut self,
        for_servers: Option<HashSet<LanguageServerId>>,
        buffer: &Entity<Buffer>,
        range: Range<Anchor>,
        cx: &mut Context<Self>,
    ) -> Task<Result<HashMap<LanguageServerId, Vec<InlayHint>>>> {
        let request = InlayHints {
            range: range.clone(),
        };
        if let Some((upstream_client, project_id)) = self.upstream_client() {
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(HashMap::default()));
            }
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = upstream_client.request_lsp(
                project_id,
                upstream_lsp_query_server_filter(for_servers.as_ref()),
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(HashMap::default());
                };
                let Some(responses) = request_task.await? else {
                    return Ok(HashMap::default());
                };

                let inlay_hints = join_all(responses.payload.into_iter().map(|response| {
                    let lsp_store = lsp_store.clone();
                    let buffer = buffer.clone();
                    let cx = cx.clone();
                    let request = request.clone();
                    async move {
                        (
                            LanguageServerId::from_proto(response.server_id),
                            request
                                .response_from_proto(response.response, lsp_store, buffer, cx)
                                .await,
                        )
                    }
                }))
                .await;

                let buffer_snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
                let mut has_errors = false;
                let inlay_hints = inlay_hints
                    .into_iter()
                    .filter_map(|(server_id, inlay_hints)| match inlay_hints {
                        Ok(inlay_hints) => Some((server_id, inlay_hints)),
                        Err(e) => {
                            has_errors = true;
                            log::error!("{e:#}");
                            None
                        }
                    })
                    .map(|(server_id, new_hints)| {
                        (
                            server_id,
                            inlay_hints::hints_in_range(new_hints, &range, &buffer_snapshot),
                        )
                    })
                    .collect::<HashMap<_, _>>();
                anyhow::ensure!(
                    !has_errors || !inlay_hints.is_empty(),
                    "Failed to fetch inlay hints"
                );
                Ok(inlay_hints)
            })
        } else {
            let inlay_hints_task = self.request_filtered_lsp_locally(
                buffer,
                None::<usize>,
                request,
                for_servers.as_ref(),
                cx,
            );
            let buffer = buffer.clone();
            cx.spawn(async move |_, cx| {
                let inlay_hints = inlay_hints_task.await;
                // Response conversion can anchor hints to edits made while the request was pending.
                let buffer_snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
                cx.background_spawn(async move {
                    Ok(inlay_hints
                        .into_iter()
                        .map(|(server_id, new_hints)| {
                            (
                                server_id,
                                inlay_hints::hints_in_range(new_hints, &range, &buffer_snapshot),
                            )
                        })
                        .collect())
                })
                .await
            })
        }
    }

    fn diagnostic_registration_exists(
        &self,
        server_id: LanguageServerId,
        registration_id: &Option<SharedString>,
    ) -> bool {
        let Some(local) = self.as_local() else {
            return false;
        };
        match registration_id {
            Some(registration_id) => local
                .language_server_dynamic_registrations
                .get(&server_id)
                .and_then(|registrations| {
                    registrations.text_documents.get("textDocument/diagnostic")
                })
                .is_some_and(|registrations| registrations.contains_key(registration_id.as_ref())),
            None => local
                .initial_server_capabilities
                .get(&server_id)
                .is_some_and(|capabilities| capabilities.diagnostic_provider.is_some()),
        }
    }

    pub fn pull_diagnostics_for_buffer(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let mut diagnostics_task = self.pull_diagnostics(buffer.clone(), cx);
        cx.spawn(async move |lsp_store, cx| {
            let mut retriggers_left = DOCUMENT_DIAGNOSTICS_RETRIGGER_LIMIT;
            let diagnostics = loop {
                match diagnostics_task.await {
                    Ok(Some(diagnostics)) => break diagnostics,
                    Ok(None) => return Ok(()),
                    Err(error)
                        if retriggers_left > 0 && lsp_pull_cancelled_with_retrigger(&error) =>
                    {
                        retriggers_left -= 1;
                        cx.background_executor()
                            .timer(DOCUMENT_DIAGNOSTICS_RETRIGGER_DELAY)
                            .await;
                        diagnostics_task = lsp_store.update(cx, |lsp_store, cx| {
                            lsp_store.pull_diagnostics(buffer.clone(), cx)
                        })?;
                    }
                    Err(error)
                        if should_log_lsp_response_error(&error)
                            && should_log_lsp_request_failure(&format!("{error:#}")) =>
                    {
                        return Err(error).context("pulling diagnostics");
                    }
                    Err(_) => return Ok(()),
                }
            };
            lsp_store.update(cx, |lsp_store, cx| {
                if lsp_store.as_local().is_none() {
                    return;
                }

                let mut unchanged_buffers = HashMap::default();
                let server_diagnostics_updates = diagnostics
                    .into_iter()
                    .filter_map(|diagnostics_set| match diagnostics_set {
                        LspPullDiagnostics::Response {
                            server_id,
                            uri,
                            diagnostics,
                            registration_id,
                        } => Some((server_id, uri, diagnostics, registration_id)),
                        LspPullDiagnostics::Default => None,
                    })
                    .filter(|(server_id, _, _, registration_id)| {
                        lsp_store.diagnostic_registration_exists(*server_id, registration_id)
                    })
                    .fold(
                        HashMap::default(),
                        |mut acc, (server_id, uri, diagnostics, new_registration_id)| {
                            let (result_id, diagnostics) = match diagnostics {
                                PulledDiagnostics::Unchanged { result_id } => {
                                    unchanged_buffers
                                        .entry(new_registration_id.clone())
                                        .or_insert_with(HashSet::default)
                                        .insert(uri.clone());
                                    (Some(result_id), Vec::new())
                                }
                                PulledDiagnostics::Changed {
                                    result_id,
                                    diagnostics,
                                } => (result_id, diagnostics),
                            };
                            let disk_based_sources = Cow::Owned(
                                lsp_store
                                    .language_server_adapter_for_id(server_id)
                                    .as_ref()
                                    .map(|adapter| adapter.disk_based_diagnostic_sources.as_slice())
                                    .unwrap_or(&[])
                                    .to_vec(),
                            );
                            acc.entry(server_id)
                                .or_insert_with(HashMap::default)
                                .entry(new_registration_id.clone())
                                .or_insert_with(Vec::new)
                                .push(DocumentDiagnosticsUpdate {
                                    server_id,
                                    diagnostics: lsp::PublishDiagnosticsParams {
                                        uri,
                                        diagnostics,
                                        version: None,
                                    },
                                    result_id: result_id.map(SharedString::new),
                                    disk_based_sources,
                                    registration_id: new_registration_id,
                                });
                            acc
                        },
                    );

                for diagnostic_updates in server_diagnostics_updates.into_values() {
                    for (registration_id, diagnostic_updates) in diagnostic_updates {
                        lsp_store
                            .merge_lsp_diagnostics(
                                DiagnosticSourceKind::Pulled,
                                diagnostic_updates,
                                |document_uri, old_diagnostic, _| match old_diagnostic.source_kind {
                                    DiagnosticSourceKind::Pulled => {
                                        old_diagnostic.registration_id != registration_id
                                            || unchanged_buffers
                                                .get(&old_diagnostic.registration_id)
                                                .is_some_and(|unchanged_buffers| {
                                                    unchanged_buffers.contains(&document_uri)
                                                })
                                    }
                                    DiagnosticSourceKind::Other | DiagnosticSourceKind::Pushed => {
                                        true
                                    }
                                },
                                cx,
                            )
                            .log_err();
                    }
                }
            })
        })
    }

    pub fn signature_help<T: ToPointUtf16>(
        &mut self,
        buffer: &Entity<Buffer>,
        position: T,
        cx: &mut Context<Self>,
    ) -> Task<Option<Vec<SignatureHelp>>> {
        let position = position.to_point_utf16(buffer.read(cx));

        if let Some((client, upstream_project_id)) = self.upstream_client() {
            let request = GetSignatureHelp { position };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(None);
            }
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = client.request_lsp(
                upstream_project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(upstream_project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let lsp_store = weak_lsp_store.upgrade()?;
                let signatures = join_all(
                    request_task
                        .await
                        .log_err()
                        .flatten()
                        .map(|response| response.payload)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|response| {
                            let response = GetSignatureHelp { position }.response_from_proto(
                                response.response,
                                lsp_store.clone(),
                                buffer.clone(),
                                cx.clone(),
                            );
                            async move { response.await.log_err().flatten() }
                        }),
                )
                .await
                .into_iter()
                .flatten()
                .collect();
                Some(signatures)
            })
        } else {
            let all_actions_task = self.request_multiple_lsp_locally(
                buffer,
                Some(position),
                GetSignatureHelp { position },
                cx,
            );
            cx.background_spawn(async move {
                Some(
                    all_actions_task
                        .await
                        .into_iter()
                        .flat_map(|(_, actions)| actions)
                        .collect::<Vec<_>>(),
                )
            })
        }
    }

    pub fn hover(
        &mut self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Option<Vec<Hover>>> {
        if let Some((client, upstream_project_id)) = self.upstream_client() {
            let request = GetHover { position };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(None);
            }
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = client.request_lsp(
                upstream_project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(upstream_project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let lsp_store = weak_lsp_store.upgrade()?;
                let hovers = join_all(
                    request_task
                        .await
                        .log_err()
                        .flatten()
                        .map(|response| response.payload)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|response| {
                            let response = GetHover { position }.response_from_proto(
                                response.response,
                                lsp_store.clone(),
                                buffer.clone(),
                                cx.clone(),
                            );
                            async move {
                                response
                                    .await
                                    .log_err()
                                    .flatten()
                                    .and_then(remove_empty_hover_blocks)
                            }
                        }),
                )
                .await
                .into_iter()
                .flatten()
                .collect();
                Some(deduplicate_hovers(hovers))
            })
        } else {
            let all_actions_task = self.request_multiple_lsp_locally(
                buffer,
                Some(position),
                GetHover { position },
                cx,
            );
            cx.background_spawn(async move {
                Some(deduplicate_hovers(
                    all_actions_task
                        .await
                        .into_iter()
                        .filter_map(|(_, hover)| remove_empty_hover_blocks(hover?))
                        .collect::<Vec<Hover>>(),
                ))
            })
        }
    }

    pub fn symbols(&self, query: &str, cx: &mut Context<Self>) -> Task<Result<Vec<Symbol>>> {
        let language_registry = self.languages.clone();

        if let Some((upstream_client, project_id)) = self.upstream_client().as_ref() {
            let request = upstream_client.request(proto::GetProjectSymbols {
                project_id: *project_id,
                query: query.to_string(),
            });
            cx.foreground_executor().spawn(async move {
                let response = request.await?;
                let mut symbols = Vec::new();
                let core_symbols = response
                    .symbols
                    .into_iter()
                    .filter_map(|symbol| Self::deserialize_symbol(symbol).log_err())
                    .collect::<Vec<_>>();
                populate_labels_for_symbols(core_symbols, &language_registry, None, &mut symbols)
                    .await;
                Ok(symbols)
            })
        } else if let Some(local) = self.as_local() {
            struct WorkspaceSymbolsResult {
                server_id: LanguageServerId,
                lsp_adapter: Arc<CachedLspAdapter>,
                worktree: WeakEntity<Worktree>,
                lsp_symbols: Vec<(String, language::SymbolKind, lsp::Location, Option<String>)>,
            }

            let mut requests = Vec::new();
            let mut requested_servers = BTreeSet::new();
            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();

            for (seed, state) in local.language_server_ids.iter() {
                let Some(worktree_handle) = self
                    .worktree_store
                    .read(cx)
                    .worktree_for_id(seed.worktree_id, cx)
                else {
                    continue;
                };

                let worktree = worktree_handle.read(cx);
                if !worktree.is_visible() {
                    continue;
                }

                if !requested_servers.insert(state.id) {
                    continue;
                }

                let (lsp_adapter, server) = match local.language_servers.get(&state.id) {
                    Some(LanguageServerState::Running {
                        adapter, server, ..
                    }) => (adapter.clone(), server),

                    _ => continue,
                };

                let supports_workspace_symbol_request =
                    match server.capabilities().workspace_symbol_provider {
                        Some(OneOf::Left(supported)) => supported,
                        Some(OneOf::Right(_)) => true,
                        None => false,
                    };

                if !supports_workspace_symbol_request {
                    continue;
                }

                let worktree_handle = worktree_handle.clone();
                let server_id = server.server_id();
                requests.push(
                    server
                        .request::<lsp::request::WorkspaceSymbolRequest>(
                            lsp::WorkspaceSymbolParams {
                                query: query.to_string(),
                                ..Default::default()
                            },
                            request_timeout,
                        )
                        .map(move |response| {
                            let lsp_symbols = response
                                .into_response()
                                .context("workspace symbols request")
                                .log_err()
                                .flatten()
                                .map(|symbol_response| match symbol_response {
                                    lsp::WorkspaceSymbolResponse::Flat(flat_responses) => {
                                        flat_responses
                                            .into_iter()
                                            .map(|lsp_symbol| {
                                                (
                                                    lsp_symbol.name,
                                                    lsp_to_symbol_kind(lsp_symbol.kind),
                                                    lsp_symbol.location,
                                                    lsp_symbol.container_name,
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                    }
                                    lsp::WorkspaceSymbolResponse::Nested(nested_responses) => {
                                        nested_responses
                                            .into_iter()
                                            .filter_map(|lsp_symbol| {
                                                let location = match lsp_symbol.location {
                                                    OneOf::Left(location) => location,
                                                    OneOf::Right(_) => {
                                                        log::error!(
                                                            "Unexpected: client capabilities \
                                                            forbid symbol resolutions in \
                                                            workspace.symbol.resolveSupport"
                                                        );
                                                        return None;
                                                    }
                                                };
                                                Some((
                                                    lsp_symbol.name,
                                                    lsp_to_symbol_kind(lsp_symbol.kind),
                                                    location,
                                                    lsp_symbol.container_name,
                                                ))
                                            })
                                            .collect::<Vec<_>>()
                                    }
                                })
                                .unwrap_or_default();

                            WorkspaceSymbolsResult {
                                server_id,
                                lsp_adapter,
                                worktree: worktree_handle.downgrade(),
                                lsp_symbols,
                            }
                        }),
                );
            }

            cx.spawn(async move |this, cx| {
                let responses = futures::future::join_all(requests).await;
                let this = match this.upgrade() {
                    Some(this) => this,
                    None => return Ok(Vec::new()),
                };

                let mut symbols = Vec::new();
                for result in responses {
                    let core_symbols = this.update(cx, |this, cx| {
                        result
                            .lsp_symbols
                            .into_iter()
                            .filter_map(
                                |(symbol_name, symbol_kind, symbol_location, container_name)| {
                                    let abs_path = symbol_location.uri.to_file_path().ok()?;
                                    let source_worktree = result.worktree.upgrade()?;
                                    let source_worktree_id = source_worktree.read(cx).id();

                                    let path = if let Some((tree, rel_path)) =
                                        this.worktree_store.read(cx).find_worktree(&abs_path, cx)
                                    {
                                        let worktree_id = tree.read(cx).id();
                                        SymbolLocation::InProject(ProjectPath {
                                            worktree_id,
                                            path: rel_path,
                                        })
                                    } else {
                                        SymbolLocation::OutsideProject {
                                            signature: this.symbol_signature(&abs_path),
                                            abs_path: abs_path.into(),
                                        }
                                    };

                                    Some(CoreSymbol {
                                        source_language_server_id: result.server_id,
                                        language_server_name: result.lsp_adapter.name.clone(),
                                        source_worktree_id,
                                        path,
                                        kind: symbol_kind,
                                        name: collapse_newlines(&symbol_name, "↵ "),
                                        range: range_from_lsp(symbol_location.range),
                                        container_name: container_name
                                            .map(|c| collapse_newlines(&c, "↵ ")),
                                    })
                                },
                            )
                            .collect::<Vec<_>>()
                    });

                    populate_labels_for_symbols(
                        core_symbols,
                        &language_registry,
                        Some(result.lsp_adapter),
                        &mut symbols,
                    )
                    .await;
                }

                Ok(symbols)
            })
        } else {
            Task::ready(Err(anyhow!("No upstream client or local language server")))
        }
    }

    pub fn diagnostic_summary(&self, include_ignored: bool, cx: &App) -> DiagnosticSummary {
        let mut summary = DiagnosticSummary::default();
        for (_, _, path_summary) in self.diagnostic_summaries(include_ignored, cx) {
            summary.error_count += path_summary.error_count;
            summary.warning_count += path_summary.warning_count;
        }
        summary
    }

    /// Returns the diagnostic summary for a specific project path.
    pub fn diagnostic_summary_for_path(
        &self,
        project_path: &ProjectPath,
        _: &App,
    ) -> DiagnosticSummary {
        if let Some(summaries) = self
            .diagnostic_summaries
            .get(&project_path.worktree_id)
            .and_then(|map| map.get(&project_path.path))
        {
            let (error_count, warning_count) = summaries.iter().fold(
                (0, 0),
                |(error_count, warning_count), (_language_server_id, summary)| {
                    (
                        error_count + summary.error_count,
                        warning_count + summary.warning_count,
                    )
                },
            );

            DiagnosticSummary {
                error_count,
                warning_count,
            }
        } else {
            DiagnosticSummary::default()
        }
    }

    pub fn diagnostic_summaries<'a>(
        &'a self,
        include_ignored: bool,
        cx: &'a App,
    ) -> impl Iterator<Item = (ProjectPath, LanguageServerId, DiagnosticSummary)> + 'a {
        self.worktree_store
            .read(cx)
            .visible_worktrees(cx)
            .filter_map(|worktree| {
                let worktree = worktree.read(cx);
                Some((worktree, self.diagnostic_summaries.get(&worktree.id())?))
            })
            .flat_map(move |(worktree, summaries)| {
                let worktree_id = worktree.id();
                summaries
                    .iter()
                    .filter(move |(path, _)| {
                        include_ignored
                            || worktree
                                .entry_for_path(path.as_ref())
                                .is_some_and(|entry| !entry.is_ignored)
                    })
                    .flat_map(move |(path, summaries)| {
                        summaries.iter().map(move |(server_id, summary)| {
                            (
                                ProjectPath {
                                    worktree_id,
                                    path: path.clone(),
                                },
                                *server_id,
                                *summary,
                            )
                        })
                    })
            })
    }

    pub fn on_buffer_edited(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let language_servers: Vec<_> = buffer.update(cx, |buffer, cx| {
            let local = self.as_local()?;
            Some(
                local
                    .language_servers_for_buffer(buffer, cx)
                    .map(|(adapter, server)| {
                        let sync_kind =
                            text_document_sync_kind_for_buffer(local, buffer, adapter, server, cx);
                        (server.clone(), sync_kind)
                    })
                    .collect(),
            )
        })?;

        let buffer = buffer.read(cx);
        let file = File::from_dyn(buffer.file())?;
        let abs_path = file.as_local()?.abs_path(cx);
        let uri = lsp::Uri::from_file_path(&abs_path)
            .ok()
            .with_context(|| format!("Failed to convert path to URI: {}", abs_path.display()))
            .log_err()?;
        let next_snapshot = buffer.text_snapshot();
        let line_ending = next_snapshot.line_ending();

        for (language_server, document_sync_kind) in language_servers {
            let buffer_snapshots = self
                .as_local_mut()?
                .buffer_snapshots
                .get_mut(&buffer.remote_id())
                .and_then(|m| m.get_mut(&language_server.server_id()))?;
            let previous_snapshot = buffer_snapshots.last()?;

            // If the line ending differs from what this server was last sent, the LF-normalized
            // rope is byte-identical so `edits_since` yields no diffs. We must resync the whole
            // document, otherwise the server keeps the stale line endings indefinitely.
            let line_ending_changed = line_ending != previous_snapshot.snapshot.line_ending();

            let build_full_change = || {
                vec![lsp::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: next_snapshot.text_with_line_endings(),
                }]
            };

            let build_incremental_change = || {
                buffer
                    .edits_since::<Dimensions<PointUtf16, usize>>(
                        previous_snapshot.snapshot.version(),
                    )
                    .map(|edit| {
                        let edit_start = edit.new.start.0;
                        let edit_end = edit_start + (edit.old.end.0 - edit.old.start.0);
                        let new_text = next_snapshot
                            .text_for_range(edit.new.start.1..edit.new.end.1)
                            .collect();
                        lsp::TextDocumentContentChangeEvent {
                            range: Some(lsp::Range::new(
                                point_to_lsp(edit_start),
                                point_to_lsp(edit_end),
                            )),
                            range_length: None,
                            text: line_ending.apply(new_text),
                        }
                    })
                    .collect()
            };

            let build_change = || {
                if line_ending_changed {
                    build_full_change()
                } else {
                    build_incremental_change()
                }
            };

            let content_changes: Vec<_> = match document_sync_kind {
                Some(lsp::TextDocumentSyncKind::FULL) => build_full_change(),
                Some(lsp::TextDocumentSyncKind::INCREMENTAL) => build_change(),
                _ => {
                    #[cfg(any(test, feature = "test-support"))]
                    {
                        build_change()
                    }

                    #[cfg(not(any(test, feature = "test-support")))]
                    {
                        continue;
                    }
                }
            };

            let next_version = previous_snapshot.version + 1;
            buffer_snapshots.push(LspBufferSnapshot {
                version: next_version,
                snapshot: next_snapshot.clone(),
            });

            language_server
                .notify::<lsp::notification::DidChangeTextDocument>(
                    lsp::DidChangeTextDocumentParams {
                        text_document: lsp::VersionedTextDocumentIdentifier::new(
                            uri.clone(),
                            next_version,
                        ),
                        content_changes,
                    },
                )
                .ok();
            self.pull_workspace_diagnostics(language_server.server_id());
        }

        None
    }

    pub fn on_buffer_saved(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let file = File::from_dyn(buffer.read(cx).file())?;
        let worktree_id = file.worktree_id(cx);
        let abs_path = file.as_local()?.abs_path(cx);
        let text_document = lsp::TextDocumentIdentifier {
            uri: file_path_to_lsp_url(&abs_path).log_err()?,
        };
        let local = self.as_local()?;

        // `didSave` registrations may select documents that were never opened in the server,
        // so every server of the worktree is a candidate.
        let servers_to_notify = local
            .language_servers_for_worktree(worktree_id)
            .filter_map(|server| {
                let LanguageServerState::Running { adapter, .. } =
                    local.language_servers.get(&server.server_id())?
                else {
                    return None;
                };
                let include_text =
                    did_save_include_text_for_buffer(local, buffer.read(cx), adapter, server, cx)?;
                Some((server.clone(), include_text))
            })
            .collect::<Vec<_>>();
        for (server, include_text) in servers_to_notify {
            let text = if include_text {
                Some(buffer.read(cx).text())
            } else {
                None
            };
            server
                .notify::<lsp::notification::DidSaveTextDocument>(lsp::DidSaveTextDocumentParams {
                    text_document: text_document.clone(),
                    text,
                })
                .ok();
        }

        let language_servers = buffer.update(cx, |buffer, cx| {
            local.language_server_ids_for_buffer(buffer, cx)
        });
        for language_server_id in language_servers {
            self.simulate_disk_based_diagnostics_events_if_needed(language_server_id, cx);
        }

        None
    }

    async fn refresh_workspace_configurations(lsp_store: &WeakEntity<Self>, cx: &mut AsyncApp) {
        maybe!(async move {
            let mut refreshed_servers = HashSet::default();
            let servers = lsp_store
                .update(cx, |lsp_store, cx| {
                    let local = lsp_store.as_local()?;

                    let servers = local
                        .language_server_ids
                        .iter()
                        .filter_map(|(seed, state)| {
                            let worktree = lsp_store
                                .worktree_store
                                .read(cx)
                                .worktree_for_id(seed.worktree_id, cx);
                            let delegate: Arc<dyn LspAdapterDelegate> =
                                worktree.map(|worktree| {
                                    LocalLspAdapterDelegate::new(
                                        local.languages.clone(),
                                        &local.environment,
                                        cx.weak_entity(),
                                        &worktree,
                                        local.http_client.clone(),
                                        local.fs.clone(),
                                        cx,
                                    )
                                })?;
                            let server_id = state.id;

                            let states = local.language_servers.get(&server_id)?;

                            match states {
                                LanguageServerState::Starting { .. } => None,
                                LanguageServerState::Running {
                                    adapter, server, ..
                                } => {
                                    let adapter = adapter.clone();
                                    let server = server.clone();
                                    refreshed_servers.insert(server.name());
                                    let toolchain = seed.toolchain.clone();
                                    Some(cx.spawn(async move |_, cx| {
                                        let settings =
                                            LocalLspStore::workspace_configuration_for_adapter(
                                                adapter.adapter.clone(),
                                                &delegate,
                                                toolchain,
                                                None,
                                                cx,
                                            )
                                            .await
                                            .ok()?;
                                        server
                                            .notify::<lsp::notification::DidChangeConfiguration>(
                                                lsp::DidChangeConfigurationParams { settings },
                                            )
                                            .ok()?;
                                        Some(())
                                    }))
                                }
                            }
                        })
                        .collect::<Vec<_>>();

                    Some(servers)
                })
                .ok()
                .flatten()?;

            log::debug!("Refreshing workspace configurations for servers {refreshed_servers:?}");
            // TODO this asynchronous job runs concurrently with extension (de)registration and may take enough time for a certain extension
            // to stop and unregister its language server wrapper.
            // This is racy : an extension might have already removed all `local.language_servers` state, but here we `.clone()` and hold onto it anyway.
            // This now causes errors in the logs, we should find a way to remove such servers from the processing everywhere.
            let _: Vec<Option<()>> = join_all(servers).await;

            Some(())
        })
        .await;
    }

    fn maintain_workspace_config(
        mut external_refresh_requests: watch::Receiver<()>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        // Multiple things can happen when a workspace environment (selected toolchain + settings) change:
        // - We might shut down a language server if it's no longer enabled for a given language (and there are no buffers using it otherwise).
        // - We might also shut it down when the workspace configuration of all of the users of a given language server converges onto that of the other.
        // - In the same vein, we might also decide to start a new language server if the workspace configuration *diverges* from the other.
        // - In the easiest case (where we're not wrangling the lifetime of a language server anyhow), if none of the roots of a single language server diverge in their configuration,
        // but it is still different to what we had before, we're gonna send out a workspace configuration update.
        //
        // Settings-store changes reach this loop via `on_settings_changed` -> `request_workspace_config_refresh`,
        // which writes to `external_refresh_requests`. Observing `SettingsStore` here as well would cause every
        // settings change to drive the loop twice and emit duplicate `workspace/didChangeConfiguration` notifications.
        cx.spawn(async move |this, cx| {
            while let Some(()) = external_refresh_requests.next().await {
                this.update(cx, |this, cx| {
                    this.refresh_server_tree(cx);
                })
                .ok();

                Self::refresh_workspace_configurations(&this, cx).await;
            }

            anyhow::Ok(())
        })
    }

    pub fn running_language_servers_for_local_buffer<'a>(
        &'a self,
        buffer: &Buffer,
        cx: &mut App,
    ) -> impl Iterator<Item = (&'a Arc<CachedLspAdapter>, &'a Arc<LanguageServer>)> {
        let local = self.as_local();
        let language_server_ids = local
            .map(|local| local.language_server_ids_for_buffer(buffer, cx))
            .unwrap_or_default();

        language_server_ids
            .into_iter()
            .filter_map(
                move |server_id| match local?.language_servers.get(&server_id)? {
                    LanguageServerState::Running {
                        adapter, server, ..
                    } => Some((adapter, server)),
                    _ => None,
                },
            )
    }

    pub fn language_servers_for_local_buffer(
        &self,
        buffer: &Buffer,
        cx: &mut App,
    ) -> Vec<LanguageServerId> {
        let local = self.as_local();
        local
            .map(|local| local.language_server_ids_for_buffer(buffer, cx))
            .unwrap_or_default()
    }

    pub fn language_server_ids_for_opened_buffer(
        &self,
        buffer_id: BufferId,
    ) -> Option<&HashSet<LanguageServerId>> {
        self.as_local()?.buffers_opened_in_servers.get(&buffer_id)
    }

    pub fn language_server_for_local_buffer<'a>(
        &'a self,
        buffer: &'a Buffer,
        server_id: LanguageServerId,
        cx: &'a mut App,
    ) -> Option<(&'a Arc<CachedLspAdapter>, &'a Arc<LanguageServer>)> {
        self.as_local()?
            .language_servers_for_buffer(buffer, cx)
            .find(|(_, s)| s.server_id() == server_id)
    }

    pub(crate) fn language_server_capable_of_lsp_request<R: LspCommand>(
        &self,
        buffer: &Entity<Buffer>,
        server_id: LanguageServerId,
        request: &R,
        cx: &mut App,
    ) -> bool {
        self.text_document_capability_matches_for_server(
            buffer,
            server_id,
            <R::LspRequest as lsp::request::Request>::METHOD,
            |capabilities| request.check_capabilities(capabilities),
            cx,
        )
    }

    fn remove_worktree(&mut self, id_to_remove: WorktreeId, cx: &mut Context<Self>) {
        self.diagnostic_summaries.remove(&id_to_remove);
        if let Some(local) = self.as_local_mut() {
            let to_remove = local.remove_worktree(id_to_remove, cx);
            for server in to_remove {
                self.language_server_statuses.remove(&server);
                self.cleanup_lsp_data(server);
            }
        }
    }

    fn invalidate_diagnostic_summaries_for_removed_entries(
        &mut self,
        worktree_id: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        // A removed path takes its stored diagnostics with it, or reopening a file
        // recreated at the same path replays them from the worktree store via
        // initialize_buffer, showing verdicts about content that no longer exists.
        if let Some(local) = self.as_local_mut()
            && let Some(diagnostics_for_tree) = local.diagnostics.get_mut(&worktree_id)
        {
            for (path, _, _) in changes
                .iter()
                .filter(|(_, _, change)| *change == PathChange::Removed)
            {
                diagnostics_for_tree.remove(path);
            }
        }

        let Some(summaries_for_tree) = self.diagnostic_summaries.get_mut(&worktree_id) else {
            return;
        };

        let mut cleared_paths: Vec<ProjectPath> = Vec::new();
        let mut cleared_server_ids: HashSet<LanguageServerId> = HashSet::default();
        let downstream = self.downstream_client.clone();

        for (path, _, _) in changes
            .iter()
            .filter(|(_, _, change)| *change == PathChange::Removed)
        {
            if let Some(summaries_by_server_id) = summaries_for_tree.remove(path) {
                for (server_id, _) in &summaries_by_server_id {
                    cleared_server_ids.insert(*server_id);
                    if let Some((client, project_id)) = &downstream {
                        client
                            .send(proto::UpdateDiagnosticSummary {
                                project_id: *project_id,
                                worktree_id: worktree_id.to_proto(),
                                summary: Some(proto::DiagnosticSummary {
                                    path: path.as_ref().as_unix_str().to_owned(),
                                    language_server_id: server_id.0 as u64,
                                    error_count: 0,
                                    warning_count: 0,
                                }),
                                more_summaries: Vec::new(),
                            })
                            .ok();
                    }
                }
                cleared_paths.push(ProjectPath {
                    worktree_id,
                    path: path.clone(),
                });
            }
        }

        if !cleared_paths.is_empty() {
            for server_id in cleared_server_ids {
                cx.emit(LspStoreEvent::DiagnosticsUpdated {
                    server_id,
                    paths: cleared_paths.clone(),
                });
            }
        }
    }

    pub fn shared(
        &mut self,
        project_id: u64,
        downstream_client: AnyProtoClient,
        _: &mut Context<Self>,
    ) {
        self.downstream_client = Some((downstream_client.clone(), project_id));

        for (server_id, status) in &self.language_server_statuses {
            if let Some(server) = self.language_server_for_id(*server_id)
                && let Some(capabilities) =
                    self.serialize_synced_server_capabilities(&server).log_err()
            {
                downstream_client
                    .send(proto::StartLanguageServer {
                        project_id,
                        server: Some(proto::LanguageServer {
                            id: server_id.to_proto(),
                            name: status.name.to_string(),
                            worktree_id: status.worktree.map(|id| id.to_proto()),
                            language_name: status
                                .language_name
                                .as_ref()
                                .map(|name| name.to_proto()),
                        }),
                        capabilities,
                    })
                    .log_err();
            }
        }
    }

    pub fn disconnected_from_host(&mut self) {
        self.downstream_client.take();
    }

    pub fn disconnected_from_ssh_remote(&mut self) {
        if let LspStoreMode::Remote(RemoteLspStore {
            upstream_client, ..
        }) = &mut self.mode
        {
            upstream_client.take();
        }
    }

    pub(crate) fn set_language_server_statuses_from_proto(
        &mut self,
        project: WeakEntity<Project>,
        language_servers: Vec<proto::LanguageServer>,
        server_capabilities: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let lsp_logs = cx
            .try_global::<GlobalLogStore>()
            .map(|lsp_store| lsp_store.0.clone());

        self.language_server_statuses = language_servers
            .into_iter()
            .zip(server_capabilities)
            .map(|(server, server_capabilities)| {
                let server_id = LanguageServerId(server.id as usize);
                self.insert_synced_server_capabilities(server_id, &server_capabilities);

                let name = LanguageServerName::from_proto(server.name);
                let worktree = server.worktree_id.map(WorktreeId::from_proto);
                let language_name = server.language_name.map(LanguageName::from_proto);

                if let Some(lsp_logs) = &lsp_logs {
                    lsp_logs.update(cx, |lsp_logs, cx| {
                        lsp_logs.add_language_server(
                            // Only remote clients get their language servers set from proto
                            LanguageServerKind::Remote {
                                project: project.clone(),
                            },
                            server_id,
                            Some(name.clone()),
                            worktree,
                            None,
                            cx,
                        );
                    });
                }

                if let Some(ref lang_name) = language_name {
                    self.try_register_remote_adapter_locally(&name, lang_name);
                }

                (
                    server_id,
                    LanguageServerStatus {
                        name,
                        language_name: language_name,
                        server_version: None,
                        server_readable_version: None,
                        pending_work: Default::default(),
                        has_pending_diagnostic_updates: false,
                        progress_tokens: Default::default(),
                        worktree,
                        binary: None,
                        configuration: None,
                        workspace_folders: BTreeSet::new(),
                        process_id: None,
                    },
                )
            })
            .collect();
    }

    fn try_register_remote_adapter_locally(
        &self,
        server_name: &LanguageServerName,
        language_name: &LanguageName,
    ) {
        let already_registered = self
            .languages
            .lsp_adapters(language_name)
            .iter()
            .any(|adapter| adapter.name() == *server_name);

        if already_registered {
            return;
        }

        if let Some(adapter) = self.languages.load_available_lsp_adapter(server_name) {
            log::info!(
                "Registering LSP adapter '{}' for language '{}' on local client",
                server_name.0,
                language_name.0
            );
            self.languages
                .register_lsp_adapter(language_name.clone(), adapter.adapter.clone());
        } else {
            log::warn!(
                "LSP adapter '{}' for language '{}' not available locally",
                server_name.0,
                language_name.0
            );
        }
    }

    #[cfg(feature = "test-support")]
    pub fn update_diagnostic_entries(
        &mut self,
        server_id: LanguageServerId,
        abs_path: PathBuf,
        result_id: Option<SharedString>,
        version: Option<i32>,
        diagnostics: Vec<DiagnosticEntry<Unclipped<PointUtf16>>>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        self.merge_diagnostic_entries(
            vec![DocumentDiagnosticsUpdate {
                diagnostics: DocumentDiagnostics {
                    diagnostics,
                    document_abs_path: abs_path,
                    version,
                },
                result_id,
                server_id,
                disk_based_sources: Cow::Borrowed(&[]),
                registration_id: None,
            }],
            |_, _, _| false,
            cx,
        )?;
        Ok(())
    }

    // A path's diagnostics are dropped per server, through the same merge machinery that
    // applies them: buffer sets, worktree diagnostics, summaries, downstream propagation
    // and the DiagnosticsUpdated event all follow from one call.
    fn clear_path_diagnostics_for_servers(
        &mut self,
        abs_path: PathBuf,
        server_ids: Vec<LanguageServerId>,
        retain_diagnostic: impl Fn(&lsp::Uri, &Diagnostic, &App) -> bool + Clone,
        cx: &mut Context<Self>,
    ) {
        if server_ids.is_empty() {
            return;
        }
        let diagnostic_updates = server_ids
            .into_iter()
            .map(|server_id| DocumentDiagnosticsUpdate {
                diagnostics: DocumentDiagnostics {
                    document_abs_path: abs_path.clone(),
                    version: None,
                    diagnostics: Vec::new(),
                },
                result_id: None,
                registration_id: None,
                server_id,
                disk_based_sources: Cow::Borrowed(&[]),
            })
            .collect::<Vec<_>>();
        self.merge_diagnostic_entries(diagnostic_updates, retain_diagnostic, cx)
            .context("clearing path diagnostics")
            .log_err();
    }

    pub fn merge_diagnostic_entries<'a>(
        &mut self,
        diagnostic_updates: Vec<DocumentDiagnosticsUpdate<'a, DocumentDiagnostics>>,
        merge: impl Fn(&lsp::Uri, &Diagnostic, &App) -> bool + Clone,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let mut diagnostics_summary = None::<proto::UpdateDiagnosticSummary>;
        let mut updated_diagnostics_paths = HashMap::default();
        for mut update in diagnostic_updates {
            let abs_path = &update.diagnostics.document_abs_path;
            let server_id = update.server_id;
            let Some((worktree, relative_path)) =
                self.worktree_store.read(cx).find_worktree(abs_path, cx)
            else {
                log::warn!("skipping diagnostics update, no worktree found for path {abs_path:?}");
                continue;
            };

            let worktree_id = worktree.read(cx).id();
            let project_path = ProjectPath {
                worktree_id,
                path: relative_path,
            };

            let document_uri = lsp::Uri::from_file_path(abs_path)
                .map_err(|()| anyhow!("Failed to convert buffer path {abs_path:?} to lsp Uri"))?;
            if let Some(buffer_handle) = self.buffer_store.read(cx).get_by_path(&project_path) {
                let snapshot = buffer_handle.read(cx).snapshot();
                let buffer = buffer_handle.read(cx);
                let reused_diagnostics = buffer
                    .buffer_diagnostics(Some(server_id))
                    .iter()
                    .filter(|v| merge(&document_uri, &v.diagnostic, cx))
                    .map(|v| {
                        (*v).clone().map_coordinates(|range| {
                            Unclipped(range.start.to_point_utf16(&snapshot))
                                ..Unclipped(range.end.to_point_utf16(&snapshot))
                        })
                    })
                    .collect::<Vec<_>>();

                self.as_local_mut()
                    .context("cannot merge diagnostics on a remote LspStore")?
                    .update_buffer_diagnostics(
                        &buffer_handle,
                        server_id,
                        Some(update.registration_id),
                        update.result_id,
                        update.diagnostics.version,
                        update.diagnostics.diagnostics.clone(),
                        reused_diagnostics.clone(),
                        cx,
                    )?;

                update.diagnostics.diagnostics.extend(reused_diagnostics);
            } else if let Some(local) = self.as_local() {
                let reused_diagnostics = local
                    .diagnostics
                    .get(&worktree_id)
                    .and_then(|diagnostics_for_tree| diagnostics_for_tree.get(&project_path.path))
                    .and_then(|diagnostics_by_server_id| {
                        diagnostics_by_server_id
                            .binary_search_by_key(&server_id, |e| e.0)
                            .ok()
                            .map(|ix| &diagnostics_by_server_id[ix].1)
                    })
                    .into_iter()
                    .flatten()
                    .filter(|v| merge(&document_uri, &v.diagnostic, cx));

                update
                    .diagnostics
                    .diagnostics
                    .extend(reused_diagnostics.cloned());
            }

            let updated = worktree.update(cx, |worktree, cx| {
                self.update_worktree_diagnostics(
                    worktree.id(),
                    server_id,
                    project_path.path.clone(),
                    update.diagnostics.diagnostics,
                    cx,
                )
            })?;
            match updated {
                ControlFlow::Continue(new_summary) => {
                    if let Some((project_id, new_summary)) = new_summary {
                        match &mut diagnostics_summary {
                            Some(diagnostics_summary) => {
                                diagnostics_summary
                                    .more_summaries
                                    .push(proto::DiagnosticSummary {
                                        path: project_path.path.as_ref().as_unix_str().to_owned(),
                                        language_server_id: server_id.0 as u64,
                                        error_count: new_summary.error_count,
                                        warning_count: new_summary.warning_count,
                                    })
                            }
                            None => {
                                diagnostics_summary = Some(proto::UpdateDiagnosticSummary {
                                    project_id,
                                    worktree_id: worktree_id.to_proto(),
                                    summary: Some(proto::DiagnosticSummary {
                                        path: project_path.path.as_ref().as_unix_str().to_owned(),
                                        language_server_id: server_id.0 as u64,
                                        error_count: new_summary.error_count,
                                        warning_count: new_summary.warning_count,
                                    }),
                                    more_summaries: Vec::new(),
                                })
                            }
                        }
                    }
                    updated_diagnostics_paths
                        .entry(server_id)
                        .or_insert_with(Vec::new)
                        .push(project_path);
                }
                ControlFlow::Break(()) => {}
            }
        }

        if let Some((diagnostics_summary, (downstream_client, _))) =
            diagnostics_summary.zip(self.downstream_client.as_ref())
        {
            downstream_client.send(diagnostics_summary).log_err();
        }
        for (server_id, paths) in updated_diagnostics_paths {
            cx.emit(LspStoreEvent::DiagnosticsUpdated { server_id, paths });
        }
        Ok(())
    }

    fn update_worktree_diagnostics(
        &mut self,
        worktree_id: WorktreeId,
        server_id: LanguageServerId,
        path_in_worktree: Arc<RelPath>,
        diagnostics: Vec<DiagnosticEntry<Unclipped<PointUtf16>>>,
        _: &mut Context<Worktree>,
    ) -> Result<ControlFlow<(), Option<(u64, proto::DiagnosticSummary)>>> {
        let local = match &mut self.mode {
            LspStoreMode::Local(local_lsp_store) => local_lsp_store,
            _ => anyhow::bail!("update_worktree_diagnostics called on remote"),
        };

        let summaries_for_tree = self.diagnostic_summaries.entry(worktree_id).or_default();
        let diagnostics_for_tree = local.diagnostics.entry(worktree_id).or_default();
        let summaries_by_server_id = summaries_for_tree
            .entry(path_in_worktree.clone())
            .or_default();

        let old_summary = summaries_by_server_id
            .remove(&server_id)
            .unwrap_or_default();

        let new_summary = DiagnosticSummary::new(&diagnostics);
        if diagnostics.is_empty() {
            if let Some(diagnostics_by_server_id) = diagnostics_for_tree.get_mut(&path_in_worktree)
            {
                if let Ok(ix) = diagnostics_by_server_id.binary_search_by_key(&server_id, |e| e.0) {
                    diagnostics_by_server_id.remove(ix);
                }
                if diagnostics_by_server_id.is_empty() {
                    diagnostics_for_tree.remove(&path_in_worktree);
                }
            }
        } else {
            summaries_by_server_id.insert(server_id, new_summary);
            let diagnostics_by_server_id = diagnostics_for_tree
                .entry(path_in_worktree.clone())
                .or_default();
            match diagnostics_by_server_id.binary_search_by_key(&server_id, |e| e.0) {
                Ok(ix) => {
                    diagnostics_by_server_id[ix] = (server_id, diagnostics);
                }
                Err(ix) => {
                    diagnostics_by_server_id.insert(ix, (server_id, diagnostics));
                }
            }
        }

        if !old_summary.is_empty() || !new_summary.is_empty() {
            if let Some((_, project_id)) = &self.downstream_client {
                Ok(ControlFlow::Continue(Some((
                    *project_id,
                    proto::DiagnosticSummary {
                        path: path_in_worktree.as_unix_str().to_owned(),
                        language_server_id: server_id.0 as u64,
                        error_count: new_summary.error_count as u32,
                        warning_count: new_summary.warning_count as u32,
                    },
                ))))
            } else {
                Ok(ControlFlow::Continue(None))
            }
        } else {
            Ok(ControlFlow::Break(()))
        }
    }

    pub fn open_buffer_for_symbol(
        &mut self,
        symbol: &Symbol,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Buffer>>> {
        if let Some((client, project_id)) = self.upstream_client() {
            let request = client.request(proto::OpenBufferForSymbol {
                project_id,
                symbol: Some(Self::serialize_symbol(symbol)),
            });
            cx.spawn(async move |this, cx| {
                let response = request.await?;
                let buffer_id = BufferId::new(response.buffer_id)?;
                this.update(cx, |this, cx| this.wait_for_remote_buffer(buffer_id, cx))?
                    .await
            })
        } else if let Some(local) = self.as_local() {
            let is_valid = local.language_server_ids.iter().any(|(seed, state)| {
                seed.worktree_id == symbol.source_worktree_id
                    && state.id == symbol.source_language_server_id
                    && symbol.language_server_name == seed.name
            });
            if !is_valid {
                return Task::ready(Err(anyhow!(
                    "language server for worktree and language not found"
                )));
            };

            let symbol_abs_path = match &symbol.path {
                SymbolLocation::InProject(project_path) => self
                    .worktree_store
                    .read(cx)
                    .absolutize(&project_path, cx)
                    .context("no such worktree"),
                SymbolLocation::OutsideProject {
                    abs_path,
                    signature: _,
                } => Ok(abs_path.to_path_buf()),
            };
            let symbol_abs_path = match symbol_abs_path {
                Ok(abs_path) => abs_path,
                Err(err) => return Task::ready(Err(err)),
            };
            let symbol_uri = if let Ok(uri) = lsp::Uri::from_file_path(symbol_abs_path) {
                uri
            } else {
                return Task::ready(Err(anyhow!("invalid symbol path")));
            };

            self.open_local_buffer_via_lsp(symbol_uri, symbol.source_language_server_id, cx)
        } else {
            Task::ready(Err(anyhow!("no upstream client or local store")))
        }
    }

    pub(crate) fn open_local_buffer_via_lsp(
        &mut self,
        abs_path: lsp::Uri,
        language_server_id: LanguageServerId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Buffer>>> {
        let path_style = self.worktree_store.read(cx).path_style();
        cx.spawn(async move |lsp_store, cx| {
            // Escape percent-encoded string.
            let current_scheme = abs_path.scheme().to_owned();
            // Uri is immutable, so we can't modify the scheme

            let abs_path = abs_path
                .to_file_path_ext(path_style)
                .map_err(|()| anyhow!("can't convert URI to path"))?;
            let p = abs_path.clone();
            let yarn_worktree = lsp_store
                .update(cx, move |lsp_store, cx| match lsp_store.as_local() {
                    Some(local_lsp_store) => local_lsp_store.yarn.update(cx, |_, cx| {
                        cx.spawn(async move |this, cx| {
                            let t = this
                                .update(cx, |this, cx| this.process_path(&p, &current_scheme, cx))
                                .ok()?;
                            t.await
                        })
                    }),
                    None => Task::ready(None),
                })?
                .await;
            let (worktree_root_target, known_relative_path) =
                if let Some((zip_root, relative_path)) = yarn_worktree {
                    (zip_root, Some(relative_path))
                } else {
                    (Arc::<Path>::from(abs_path.as_path()), None)
                };
            let worktree = if known_relative_path.is_some() {
                lsp_store.read_with(cx, |lsp_store, cx| {
                    lsp_store
                        .worktree_store
                        .read(cx)
                        .find_worktree(&worktree_root_target, cx)
                })?
            } else {
                find_worktree_for_lsp_path(&lsp_store, &abs_path, cx).await?
            };
            let (worktree, relative_path, source_ws) = if let Some(result) = worktree {
                let relative_path = known_relative_path.unwrap_or_else(|| result.1.clone());
                (result.0, relative_path, None)
            } else {
                let worktree = lsp_store
                    .update(cx, |lsp_store, cx| {
                        lsp_store.worktree_store.update(cx, |worktree_store, cx| {
                            worktree_store.create_worktree(&worktree_root_target, false, cx)
                        })
                    })?
                    .await?;
                let worktree_root = worktree.read_with(cx, |worktree, _| worktree.abs_path());
                let source_ws = if worktree.read_with(cx, |worktree, _| worktree.is_local()) {
                    lsp_store
                        .update(cx, |lsp_store, cx| {
                            if let Some(local) = lsp_store.as_local_mut() {
                                local.register_language_server_for_invisible_worktree(
                                    &worktree,
                                    language_server_id,
                                    cx,
                                )
                            }
                            match lsp_store.language_server_statuses.get(&language_server_id) {
                                Some(status) => status.worktree,
                                None => None,
                            }
                        })
                        .ok()
                        .flatten()
                        .zip(Some(worktree_root.clone()))
                } else {
                    None
                };
                let relative_path = if let Some(known_path) = known_relative_path {
                    known_path
                } else {
                    RelPath::new(abs_path.strip_prefix(worktree_root)?, PathStyle::local())?
                        .into_arc()
                };
                (worktree, relative_path, source_ws)
            };
            let project_path = ProjectPath {
                worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
                path: relative_path,
            };
            let buffer = lsp_store
                .update(cx, |lsp_store, cx| {
                    lsp_store.buffer_store().update(cx, |buffer_store, cx| {
                        buffer_store.open_buffer(project_path, cx)
                    })
                })?
                .await?;
            // we want to adhere to the read-only settings of the worktree we came from in case we opened an invisible one
            if let Some((source_ws, worktree_root)) = source_ws {
                buffer.update(cx, |buffer, cx| {
                    let settings = WorktreeSettings::get(
                        Some(
                            (&ProjectPath {
                                worktree_id: source_ws,
                                path: Arc::from(RelPath::empty()),
                            })
                                .into(),
                        ),
                        cx,
                    );
                    let is_read_only = settings.is_std_path_read_only(&worktree_root);
                    if is_read_only {
                        buffer.set_capability(Capability::ReadOnly, cx);
                    }
                });
            }
            Ok(buffer)
        })
    }

    fn language_server_ids_for_request<R>(
        &self,
        buffer: &Entity<Buffer>,
        request: &R,
        cx: &mut App,
    ) -> HashSet<LanguageServerId>
    where
        R: LspCommand,
    {
        let Some(local) = self.as_local() else {
            return self
                .relevant_server_ids_for_capability_check(buffer, cx)
                .into_iter()
                .filter(|server_id| {
                    self.remote_text_document_capability_matches(
                        buffer,
                        *server_id,
                        <R::LspRequest as lsp::request::Request>::METHOD,
                        |capabilities| request.check_capabilities(capabilities),
                        cx,
                    )
                })
                .collect();
        };
        let buffer_id = buffer.read(cx).remote_id();
        buffer.update(cx, |buffer, cx| {
            local
                .language_servers_for_buffer(buffer, cx)
                .filter(|(adapter, server)| {
                    lsp_command_allowed_for_buffer(local, request, buffer, adapter, server, cx)
                })
                .map(|(_, server)| server.server_id())
                .filter(|server_id| {
                    local
                        .buffers_opened_in_servers
                        .get(&buffer_id)
                        .is_some_and(|servers| servers.contains(server_id))
                })
                .collect()
        })
    }

    fn request_multiple_lsp_locally<P, R>(
        &mut self,
        buffer: &Entity<Buffer>,
        position: Option<P>,
        request: R,
        cx: &mut Context<Self>,
    ) -> Task<Vec<(LanguageServerId, R::Response)>>
    where
        P: ToOffset,
        R: LspCommand + Clone,
        <R::LspRequest as lsp::request::Request>::Result: Send,
        <R::LspRequest as lsp::request::Request>::Params: Send,
    {
        self.request_filtered_lsp_locally(buffer, position, request, None, cx)
    }

    fn request_filtered_lsp_locally<P, R>(
        &mut self,
        buffer: &Entity<Buffer>,
        position: Option<P>,
        request: R,
        only_servers: Option<&HashSet<LanguageServerId>>,
        cx: &mut Context<Self>,
    ) -> Task<Vec<(LanguageServerId, R::Response)>>
    where
        P: ToOffset,
        R: LspCommand + Clone,
        <R::LspRequest as lsp::request::Request>::Result: Send,
        <R::LspRequest as lsp::request::Request>::Params: Send,
    {
        let Some(local) = self.as_local() else {
            return Task::ready(Vec::new());
        };

        let snapshot = buffer.read(cx).snapshot();
        let scope = position.and_then(|position| snapshot.language_scope_at(position));

        let server_ids = buffer.update(cx, |buffer, cx| {
            local
                .language_servers_for_buffer(buffer, cx)
                .filter(|(adapter, server)| {
                    lsp_command_allowed_for_buffer(local, &request, buffer, adapter, server, cx)
                })
                .filter(|(adapter, _)| {
                    scope
                        .as_ref()
                        .map(|scope| scope.language_allowed(&adapter.name))
                        .unwrap_or(true)
                })
                .map(|(_, server)| server.server_id())
                .filter(|server_id| {
                    only_servers.is_none_or(|only_servers| only_servers.contains(server_id))
                })
                .filter(|server_id| {
                    self.as_local().is_none_or(|local| {
                        local
                            .buffers_opened_in_servers
                            .get(&snapshot.remote_id())
                            .is_some_and(|servers| servers.contains(server_id))
                    })
                })
                .collect::<Vec<_>>()
        });

        let mut response_results = server_ids
            .into_iter()
            .map(|server_id| {
                let task = self.request_lsp(
                    buffer.clone(),
                    LanguageServerToQuery::Other(server_id),
                    request.clone(),
                    cx,
                );
                async move { (server_id, task.await) }
            })
            .collect::<FuturesUnordered<_>>();

        cx.background_spawn(async move {
            let mut responses = Vec::with_capacity(response_results.len());
            while let Some((server_id, response_result)) = response_results.next().await {
                match response_result {
                    Ok(response) => responses.push((server_id, response)),
                    // rust-analyzer likes to error with this when its still loading up
                    Err(e)
                        if !should_log_lsp_response_error(&e)
                            || !should_log_lsp_request_failure(&format!("{e:#}")) => {}
                    Err(e) => log::error!("Error handling response for request {request:?}: {e:#}"),
                }
            }
            responses
        })
    }

    async fn handle_lsp_get_completions(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetCompletions>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetCompletionsResponse> {
        let sender_id = envelope.original_sender_id().unwrap_or_default();

        let buffer_id = GetCompletions::buffer_id_from_proto(&envelope.payload)?;
        let buffer_handle = this.update(&mut cx, |this, cx| {
            this.buffer_store.read(cx).get_existing(buffer_id)
        })?;
        let mut request = GetCompletions::from_proto(
            envelope.payload,
            this.clone(),
            buffer_handle.clone(),
            cx.clone(),
        )
        .await?;

        let response = this
            .update(&mut cx, |lsp_store, cx| {
                let server_to_query = match request.server_id {
                    Some(server_id) => {
                        request.context = lsp_store.completion_context_for_server(
                            buffer_handle.read(cx),
                            server_id,
                            request.context.clone(),
                            cx,
                        );
                        LanguageServerToQuery::Other(server_id)
                    }
                    None => LanguageServerToQuery::FirstCapable,
                };
                lsp_store.request_lsp(buffer_handle.clone(), server_to_query, request, cx)
            })
            .await?;
        this.update(&mut cx, |this, cx| {
            Ok(GetCompletions::response_to_proto(
                response,
                this,
                sender_id,
                &buffer_handle.read(cx).version(),
                cx,
            ))
        })
    }

    async fn handle_lsp_command<T: LspCommand>(
        this: Entity<Self>,
        envelope: TypedEnvelope<T::ProtoRequest>,
        cx: AsyncApp,
    ) -> Result<<T::ProtoRequest as proto::RequestMessage>::Response>
    where
        <T::LspRequest as lsp::request::Request>::Params: Send,
        <T::LspRequest as lsp::request::Request>::Result: Send,
    {
        Self::handle_routed_lsp_command(this, envelope, cx, |request: &T| {
            request.language_server_to_query()
        })
        .await
    }

    async fn handle_routed_lsp_command<T: LspCommand>(
        this: Entity<Self>,
        envelope: TypedEnvelope<T::ProtoRequest>,
        mut cx: AsyncApp,
        server_to_query: impl FnOnce(&T) -> LanguageServerToQuery,
    ) -> Result<<T::ProtoRequest as proto::RequestMessage>::Response>
    where
        <T::LspRequest as lsp::request::Request>::Params: Send,
        <T::LspRequest as lsp::request::Request>::Result: Send,
    {
        let sender_id = envelope.original_sender_id().unwrap_or_default();
        let buffer_id = T::buffer_id_from_proto(&envelope.payload)?;
        let buffer_handle = this.update(&mut cx, |this, cx| {
            this.buffer_store.read(cx).get_existing(buffer_id)
        })?;
        let request = T::from_proto(
            envelope.payload,
            this.clone(),
            buffer_handle.clone(),
            cx.clone(),
        )
        .await?;
        let server_to_query = server_to_query(&request);
        let response = this
            .update(&mut cx, |this, cx| {
                this.request_lsp(buffer_handle.clone(), server_to_query, request, cx)
            })
            .await?;
        this.update(&mut cx, |this, cx| {
            Ok(T::response_to_proto(
                response,
                this,
                sender_id,
                &buffer_handle.read(cx).version(),
                cx,
            ))
        })
    }

    async fn handle_lsp_query(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::LspQuery>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        use proto::lsp_query::Request;
        let sender_id = envelope.original_sender_id().unwrap_or_default();
        let lsp_query = envelope.payload;
        let lsp_request_id = LspRequestId(lsp_query.lsp_request_id);
        let server_id = lsp_query.server_id.map(LanguageServerId::from_proto);
        match lsp_query.request.context("invalid LSP query request")? {
            Request::GetReferences(get_references) => {
                let position = get_references.position.and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetReferences>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_references,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetDocumentColor(get_document_color) => {
                Self::query_lsp_locally::<GetDocumentColor>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_document_color,
                    None,
                    &mut cx,
                )
                .await?;
            }
            Request::GetFoldingRanges(get_folding_ranges) => {
                Self::query_lsp_locally::<GetFoldingRanges>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_folding_ranges,
                    None,
                    &mut cx,
                )
                .await?;
            }
            Request::GetDocumentSymbols(get_document_symbols) => {
                Self::query_lsp_locally::<GetDocumentSymbols>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_document_symbols,
                    None,
                    &mut cx,
                )
                .await?;
            }
            Request::GetDocumentLinks(get_document_links) => {
                let (buffer_version, buffer) = Self::wait_for_buffer_version::<GetDocumentLinks>(
                    &lsp_store,
                    &get_document_links,
                    &mut cx,
                )
                .await?;
                lsp_store.update(&mut cx, |lsp_store, cx| {
                    let document_links_task = lsp_store.fetch_document_links(&buffer, cx);
                    let fetch_task = cx.background_spawn(async move {
                        document_links_task
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|(server_id, links)| {
                                (server_id, links.into_values().collect::<Vec<_>>())
                            })
                            .collect()
                    });
                    lsp_store.serve_lsp_query::<GetDocumentLinks>(
                        server_id,
                        sender_id,
                        lsp_request_id,
                        &buffer,
                        buffer_version,
                        fetch_task,
                        cx,
                    );
                });
            }
            Request::GetHover(get_hover) => {
                let position = get_hover.position.and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetHover>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_hover,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetCodeActions(get_code_actions) => {
                Self::query_lsp_locally::<GetCodeActions>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_code_actions,
                    None,
                    &mut cx,
                )
                .await?;
            }
            Request::GetSignatureHelp(get_signature_help) => {
                let position = get_signature_help.position.and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetSignatureHelp>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_signature_help,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetCodeLens(get_code_lens) => {
                Self::query_lsp_locally::<GetCodeLens>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_code_lens,
                    None,
                    &mut cx,
                )
                .await?;
            }
            Request::GetDefinition(get_definition) => {
                let position = get_definition.position.and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetDefinitions>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_definition,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetEditPredictionDefinition(get_edit_prediction_definition) => {
                let position = get_edit_prediction_definition
                    .position
                    .and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetEditPredictionDefinitions>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_edit_prediction_definition,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetDeclaration(get_declaration) => {
                let position = get_declaration.position.and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetDeclarations>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_declaration,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetTypeDefinition(get_type_definition) => {
                let position = get_type_definition.position.and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetTypeDefinitions>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_type_definition,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetEditPredictionTypeDefinition(get_edit_prediction_type_definition) => {
                let position = get_edit_prediction_type_definition
                    .position
                    .and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetEditPredictionTypeDefinitions>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_edit_prediction_type_definition,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetImplementation(get_implementation) => {
                let position = get_implementation.position.and_then(deserialize_anchor);
                Self::query_lsp_locally::<GetImplementations>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    get_implementation,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::InlayHints(inlay_hints) => {
                let query_start = inlay_hints
                    .start
                    .and_then(deserialize_anchor)
                    .context("invalid inlay hints range start")?;
                let query_end = inlay_hints
                    .end
                    .and_then(deserialize_anchor)
                    .context("invalid inlay hints range end")?;
                Self::deduplicate_range_based_lsp_requests::<InlayHints>(
                    &lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    &inlay_hints,
                    query_start..query_end,
                    &mut cx,
                )
                .await
                .context("preparing inlay hints request")?;
                Self::query_lsp_locally::<InlayHints>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    inlay_hints,
                    None,
                    &mut cx,
                )
                .await
                .context("querying for inlay hints")?
            }
            Request::PrepareCallHierarchy(prepare_call_hierarchy) => {
                let position = prepare_call_hierarchy.position.and_then(deserialize_anchor);
                Self::query_lsp_locally::<PrepareCallHierarchy>(
                    lsp_store,
                    server_id,
                    sender_id,
                    lsp_request_id,
                    prepare_call_hierarchy,
                    position,
                    &mut cx,
                )
                .await?;
            }
            Request::GetIncomingCalls(get_incoming_calls) => {
                let item_server_id = get_incoming_calls
                    .item
                    .as_ref()
                    .map(|item| LanguageServerId::from_proto(item.server_id))
                    .context("missing call hierarchy item")?;
                Self::query_lsp_locally::<GetIncomingCalls>(
                    lsp_store,
                    Some(item_server_id),
                    sender_id,
                    lsp_request_id,
                    get_incoming_calls,
                    None,
                    &mut cx,
                )
                .await?;
            }
            Request::GetOutgoingCalls(get_outgoing_calls) => {
                let item_server_id = get_outgoing_calls
                    .item
                    .as_ref()
                    .map(|item| LanguageServerId::from_proto(item.server_id))
                    .context("missing call hierarchy item")?;
                Self::query_lsp_locally::<GetOutgoingCalls>(
                    lsp_store,
                    Some(item_server_id),
                    sender_id,
                    lsp_request_id,
                    get_outgoing_calls,
                    None,
                    &mut cx,
                )
                .await?;
            }
            //////////////////////////////
            // Below are LSP queries that need to fetch more data,
            // hence cannot just proxy the request to language server with `query_lsp_locally`.
            Request::GetDocumentDiagnostics(get_document_diagnostics) => {
                let (_, buffer) = Self::wait_for_buffer_version::<GetDocumentDiagnostics>(
                    &lsp_store,
                    &get_document_diagnostics,
                    &mut cx,
                )
                .await?;
                lsp_store.update(&mut cx, |lsp_store, cx| {
                    let lsp_data = lsp_store.latest_lsp_data(&buffer, cx);
                    let key = LspKey {
                        request_type: TypeId::of::<GetDocumentDiagnostics>(),
                        server_queried: server_id,
                        sender_id,
                    };
                    if <GetDocumentDiagnostics as LspCommand>::ProtoRequest::stop_previous_requests(
                    ) {
                        if let Some(lsp_requests) = lsp_data.lsp_requests.get_mut(&key) {
                            lsp_requests.clear();
                        };
                    }

                    lsp_data.lsp_requests.entry(key).or_default().insert(
                        lsp_request_id,
                        cx.spawn(async move |lsp_store, cx| {
                            let diagnostics_pull = lsp_store
                                .update(cx, |lsp_store, cx| {
                                    lsp_store.pull_diagnostics_for_buffer(buffer, cx)
                                })
                                .ok();
                            if let Some(diagnostics_pull) = diagnostics_pull {
                                match diagnostics_pull.await {
                                    Ok(()) => {}
                                    Err(e) => log::error!("Failed to pull diagnostics: {e:#}"),
                                };
                            }
                        }),
                    );
                });
            }
            Request::SemanticTokens(semantic_tokens) => {
                let (buffer_version, buffer) = Self::wait_for_buffer_version::<SemanticTokensFull>(
                    &lsp_store,
                    &semantic_tokens,
                    &mut cx,
                )
                .await?;
                let for_server = semantic_tokens.for_server.map(LanguageServerId::from_proto);
                lsp_store.update(&mut cx, |lsp_store, cx| {
                    let semantic_tokens_task =
                        lsp_store.fetch_semantic_tokens_for_buffer(&buffer, for_server, cx);
                    lsp_store.serve_lsp_query::<SemanticTokensFull>(
                        server_id,
                        sender_id,
                        lsp_request_id,
                        &buffer,
                        buffer_version,
                        cx.background_spawn(async move {
                            semantic_tokens_task.await.unwrap_or_default()
                        }),
                        cx,
                    );
                });
            }
        }
        Ok(proto::Ack {})
    }

    async fn handle_lsp_query_response(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::LspQueryResponse>,
        cx: AsyncApp,
    ) -> Result<()> {
        lsp_store.read_with(&cx, |lsp_store, _| {
            if let Some((upstream_client, _)) = lsp_store.upstream_client() {
                upstream_client.handle_lsp_response(envelope.clone());
            }
        });
        Ok(())
    }

    async fn handle_apply_code_action(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ApplyCodeAction>,
        mut cx: AsyncApp,
    ) -> Result<proto::ApplyCodeActionResponse> {
        let sender_id = envelope.original_sender_id().unwrap_or_default();
        let action =
            Self::deserialize_code_action(envelope.payload.action.context("invalid action")?)?;
        let apply_code_action = this.update(&mut cx, |this, cx| {
            let buffer_id = BufferId::new(envelope.payload.buffer_id)?;
            let buffer = this.buffer_store.read(cx).get_existing(buffer_id)?;
            anyhow::Ok(this.apply_code_action(buffer, action, false, cx))
        })?;

        let project_transaction = apply_code_action.await?;
        let project_transaction = this.update(&mut cx, |this, cx| {
            this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.serialize_project_transaction_for_peer(
                    project_transaction,
                    sender_id,
                    cx,
                )
            })
        });
        Ok(proto::ApplyCodeActionResponse {
            transaction: Some(project_transaction),
        })
    }

    async fn handle_register_buffer_with_language_servers(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RegisterBufferWithLanguageServers>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let buffer_id = BufferId::new(envelope.payload.buffer_id)?;
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        this.update(&mut cx, |this, cx| {
            if let Some((upstream_client, upstream_project_id)) = this.upstream_client() {
                return upstream_client.send(proto::RegisterBufferWithLanguageServers {
                    project_id: upstream_project_id,
                    buffer_id: buffer_id.to_proto(),
                    only_servers: envelope.payload.only_servers,
                });
            }

            let Some(buffer) = this.buffer_store().read(cx).get(buffer_id) else {
                anyhow::bail!("buffer is not open");
            };

            let handle = this.register_buffer_with_language_servers(
                &buffer,
                envelope
                    .payload
                    .only_servers
                    .into_iter()
                    .filter_map(|selector| {
                        Some(match selector.selector? {
                            proto::language_server_selector::Selector::ServerId(server_id) => {
                                LanguageServerSelector::Id(LanguageServerId::from_proto(server_id))
                            }
                            proto::language_server_selector::Selector::Name(name) => {
                                LanguageServerSelector::Name(LanguageServerName(
                                    SharedString::from(name),
                                ))
                            }
                        })
                    })
                    .collect(),
                cx,
            );
            // Pull diagnostics for the buffer even if it was already registered.
            // This is needed to make test_streamed_lsp_pull_diagnostics pass,
            // but it's unclear if we need it.
            this.pull_diagnostics_for_buffer(buffer.clone(), cx)
                .detach();
            this.buffer_store().update(cx, |buffer_store, _| {
                buffer_store.register_shared_lsp_handle(peer_id, buffer_id, handle);
            });

            Ok(())
        })?;
        Ok(proto::Ack {})
    }

    async fn handle_rename_project_entry(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RenameProjectEntry>,
        mut cx: AsyncApp,
    ) -> Result<proto::ProjectEntryResponse> {
        let entry_id = ProjectEntryId::from_proto(envelope.payload.entry_id);
        let new_worktree_id = WorktreeId::from_proto(envelope.payload.new_worktree_id);
        let new_path =
            RelPath::from_unix_str(&envelope.payload.new_path).context("invalid relative path")?;

        let (worktree_store, old_worktree, new_worktree, old_entry) = this
            .update(&mut cx, |this, cx| {
                let (worktree, entry) = this
                    .worktree_store
                    .read(cx)
                    .worktree_and_entry_for_id(entry_id, cx)?;
                let new_worktree = this
                    .worktree_store
                    .read(cx)
                    .worktree_for_id(new_worktree_id, cx)?;
                Some((
                    this.worktree_store.clone(),
                    worktree,
                    new_worktree,
                    entry.clone(),
                ))
            })
            .context("worktree not found")?;
        let (old_abs_path, old_worktree_id) = old_worktree.read_with(&cx, |worktree, _| {
            (worktree.absolutize(&old_entry.path), worktree.id())
        });
        let new_abs_path =
            new_worktree.read_with(&cx, |worktree, _| worktree.absolutize(&new_path));

        let _transaction = Self::will_rename_entry(
            this.downgrade(),
            old_worktree_id,
            &old_abs_path,
            &new_abs_path,
            old_entry.is_dir(),
            cx.clone(),
        )
        .await;
        let response = WorktreeStore::handle_rename_project_entry(
            worktree_store,
            envelope.payload,
            cx.clone(),
        )
        .await;
        this.read_with(&cx, |this, _| {
            this.did_rename_entry(
                old_worktree_id,
                &old_abs_path,
                &new_abs_path,
                old_entry.is_dir(),
            );
        });
        response
    }

    async fn handle_update_diagnostic_summary(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateDiagnosticSummary>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |lsp_store, cx| {
            let worktree_id = WorktreeId::from_proto(envelope.payload.worktree_id);
            let mut updated_diagnostics_paths = HashMap::default();
            let mut diagnostics_summary = None::<proto::UpdateDiagnosticSummary>;
            for message_summary in envelope
                .payload
                .summary
                .into_iter()
                .chain(envelope.payload.more_summaries)
            {
                let project_path = ProjectPath {
                    worktree_id,
                    path: RelPath::from_unix_str(&message_summary.path)
                        .context("invalid path")?
                        .into(),
                };
                let path = project_path.path.clone();
                let server_id = LanguageServerId(message_summary.language_server_id as usize);
                let summary = DiagnosticSummary {
                    error_count: message_summary.error_count as usize,
                    warning_count: message_summary.warning_count as usize,
                };

                if summary.is_empty() {
                    if let Some(worktree_summaries) =
                        lsp_store.diagnostic_summaries.get_mut(&worktree_id)
                        && let Some(summaries) = worktree_summaries.get_mut(&path)
                    {
                        summaries.remove(&server_id);
                        if summaries.is_empty() {
                            worktree_summaries.remove(&path);
                        }
                    }
                } else {
                    lsp_store
                        .diagnostic_summaries
                        .entry(worktree_id)
                        .or_default()
                        .entry(path)
                        .or_default()
                        .insert(server_id, summary);
                }

                if let Some((_, project_id)) = &lsp_store.downstream_client {
                    match &mut diagnostics_summary {
                        Some(diagnostics_summary) => {
                            diagnostics_summary
                                .more_summaries
                                .push(proto::DiagnosticSummary {
                                    path: project_path.path.as_ref().as_unix_str().to_owned(),
                                    language_server_id: server_id.0 as u64,
                                    error_count: summary.error_count as u32,
                                    warning_count: summary.warning_count as u32,
                                })
                        }
                        None => {
                            diagnostics_summary = Some(proto::UpdateDiagnosticSummary {
                                project_id: *project_id,
                                worktree_id: worktree_id.to_proto(),
                                summary: Some(proto::DiagnosticSummary {
                                    path: project_path.path.as_ref().as_unix_str().to_owned(),
                                    language_server_id: server_id.0 as u64,
                                    error_count: summary.error_count as u32,
                                    warning_count: summary.warning_count as u32,
                                }),
                                more_summaries: Vec::new(),
                            })
                        }
                    }
                }
                updated_diagnostics_paths
                    .entry(server_id)
                    .or_insert_with(Vec::new)
                    .push(project_path);
            }

            if let Some((diagnostics_summary, (downstream_client, _))) =
                diagnostics_summary.zip(lsp_store.downstream_client.as_ref())
            {
                downstream_client.send(diagnostics_summary).log_err();
            }
            for (server_id, paths) in updated_diagnostics_paths {
                cx.emit(LspStoreEvent::DiagnosticsUpdated { server_id, paths });
            }
            Ok(())
        })
    }

    async fn handle_start_language_server(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::StartLanguageServer>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let server = envelope.payload.server.context("invalid server")?;
        lsp_store.update(&mut cx, |lsp_store, cx| {
            let server_id = LanguageServerId(server.id as usize);
            let server_name = LanguageServerName::from_proto(server.name.clone());
            let language_name = server.language_name.map(LanguageName::from_proto);
            lsp_store.insert_synced_server_capabilities(server_id, &envelope.payload.capabilities);

            if let Some(ref lang_name) = language_name {
                lsp_store.try_register_remote_adapter_locally(&server_name, lang_name);
            }

            lsp_store.language_server_statuses.insert(
                server_id,
                LanguageServerStatus {
                    name: server_name.clone(),
                    language_name,
                    server_version: None,
                    server_readable_version: None,
                    pending_work: Default::default(),
                    has_pending_diagnostic_updates: false,
                    progress_tokens: Default::default(),
                    worktree: server.worktree_id.map(WorktreeId::from_proto),
                    binary: None,
                    configuration: None,
                    workspace_folders: BTreeSet::new(),
                    process_id: None,
                },
            );
            cx.emit(LspStoreEvent::LanguageServerAdded(
                server_id,
                server_name,
                server.worktree_id.map(WorktreeId::from_proto),
            ));
            cx.notify();
        });
        Ok(())
    }

    async fn handle_update_language_server(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateLanguageServer>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        lsp_store.update(&mut cx, |lsp_store, cx| {
            let language_server_id = LanguageServerId(envelope.payload.language_server_id as usize);

            match envelope.payload.variant.context("invalid variant")? {
                proto::update_language_server::Variant::WorkStart(payload) => {
                    lsp_store.on_lsp_work_start(
                        language_server_id,
                        ProgressToken::from_proto(payload.token.context("missing progress token")?)
                            .context("invalid progress token value")?,
                        LanguageServerProgress {
                            title: payload.title,
                            is_disk_based_diagnostics_progress: false,
                            is_cancellable: payload.is_cancellable.unwrap_or(false),
                            message: payload.message,
                            percentage: payload.percentage.map(|p| p as usize),
                            last_update_at: cx.background_executor().now(),
                        },
                        cx,
                    );
                }
                proto::update_language_server::Variant::WorkProgress(payload) => {
                    lsp_store.on_lsp_work_progress(
                        language_server_id,
                        ProgressToken::from_proto(payload.token.context("missing progress token")?)
                            .context("invalid progress token value")?,
                        LanguageServerProgress {
                            title: None,
                            is_disk_based_diagnostics_progress: false,
                            is_cancellable: payload.is_cancellable.unwrap_or(false),
                            message: payload.message,
                            percentage: payload.percentage.map(|p| p as usize),
                            last_update_at: cx.background_executor().now(),
                        },
                        cx,
                    );
                }

                proto::update_language_server::Variant::WorkEnd(payload) => {
                    lsp_store.on_lsp_work_end(
                        language_server_id,
                        ProgressToken::from_proto(payload.token.context("missing progress token")?)
                            .context("invalid progress token value")?,
                        cx,
                    );
                }

                proto::update_language_server::Variant::DiskBasedDiagnosticsUpdating(_) => {
                    lsp_store.disk_based_diagnostics_started(language_server_id, cx);
                }

                proto::update_language_server::Variant::DiskBasedDiagnosticsUpdated(_) => {
                    lsp_store.disk_based_diagnostics_finished(language_server_id, cx)
                }

                proto::update_language_server::Variant::Removed(_) => {
                    lsp_store
                        .language_server_statuses
                        .remove(&language_server_id);
                    lsp_store.cleanup_lsp_data(language_server_id);
                    cx.emit(LspStoreEvent::LanguageServerRemoved(language_server_id));
                    cx.notify();
                }

                non_lsp @ proto::update_language_server::Variant::StatusUpdate(_)
                | non_lsp @ proto::update_language_server::Variant::RegisteredForBuffer(_)
                | non_lsp @ proto::update_language_server::Variant::MetadataUpdated(_) => {
                    cx.emit(LspStoreEvent::LanguageServerUpdate {
                        language_server_id,
                        name: envelope
                            .payload
                            .server_name
                            .map(SharedString::new)
                            .map(LanguageServerName),
                        message: non_lsp,
                    });
                }
            }

            Ok(())
        })
    }

    async fn handle_language_server_log(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::LanguageServerLog>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let language_server_id = LanguageServerId(envelope.payload.language_server_id as usize);
        let log_type = envelope
            .payload
            .log_type
            .map(LanguageServerLogType::from_proto)
            .context("invalid language server log type")?;

        let message = envelope.payload.message;

        this.update(&mut cx, |_, cx| {
            cx.emit(LspStoreEvent::LanguageServerLog(
                language_server_id,
                log_type,
                message,
            ));
        });
        Ok(())
    }

    async fn handle_lsp_ext_cancel_flycheck(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::LspExtCancelFlycheck>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let server_id = LanguageServerId(envelope.payload.language_server_id as usize);
        let task = lsp_store.read_with(&cx, |lsp_store, _| {
            if let Some(server) = lsp_store.language_server_for_id(server_id) {
                Some(server.notify::<lsp_store::lsp_ext_command::LspExtCancelFlycheck>(()))
            } else {
                None
            }
        });
        if let Some(task) = task {
            task.context("handling lsp ext cancel flycheck")?;
        }

        Ok(proto::Ack {})
    }

    async fn handle_execute_lsp_command(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::ExecuteLspCommand>,
        mut cx: AsyncApp,
    ) -> Result<proto::ExecuteLspCommandResponse> {
        let server_id = LanguageServerId::from_proto(envelope.payload.language_server_id);
        let arguments = envelope
            .payload
            .arguments
            .iter()
            .map(|argument| serde_json::from_str(argument))
            .collect::<Result<Vec<serde_json::Value>, _>>()
            .context("deserializing executeCommand arguments")?;
        let result = lsp_store
            .update(&mut cx, |lsp_store, cx| {
                lsp_store.execute_lsp_command(server_id, envelope.payload.command, arguments, cx)
            })
            .await?;
        Ok(proto::ExecuteLspCommandResponse {
            result: result.map(|result| result.to_string()),
        })
    }

    async fn handle_lsp_ext_run_flycheck(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::LspExtRunFlycheck>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let server_id = LanguageServerId(envelope.payload.language_server_id as usize);
        lsp_store.update(&mut cx, |lsp_store, cx| {
            if let Some(server) = lsp_store.language_server_for_id(server_id) {
                let text_document = if envelope.payload.current_file_only {
                    let buffer_id = envelope
                        .payload
                        .buffer_id
                        .map(|id| BufferId::new(id))
                        .transpose()?;
                    buffer_id
                        .and_then(|buffer_id| {
                            lsp_store
                                .buffer_store()
                                .read(cx)
                                .get(buffer_id)
                                .and_then(|buffer| {
                                    Some(buffer.read(cx).file()?.as_local()?.abs_path(cx))
                                })
                                .map(|path| make_text_document_identifier(&path))
                        })
                        .transpose()?
                } else {
                    None
                };
                server.notify::<lsp_store::lsp_ext_command::LspExtRunFlycheck>(
                    lsp_store::lsp_ext_command::RunFlycheckParams { text_document },
                )?;
            }
            anyhow::Ok(())
        })?;

        Ok(proto::Ack {})
    }

    async fn handle_lsp_ext_clear_flycheck(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::LspExtClearFlycheck>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let server_id = LanguageServerId(envelope.payload.language_server_id as usize);
        lsp_store.read_with(&cx, |lsp_store, _| {
            if let Some(server) = lsp_store.language_server_for_id(server_id) {
                Some(server.notify::<lsp_store::lsp_ext_command::LspExtClearFlycheck>(()))
            } else {
                None
            }
        });

        Ok(proto::Ack {})
    }

    pub fn disk_based_diagnostics_started(
        &mut self,
        language_server_id: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        if let Some(language_server_status) =
            self.language_server_statuses.get_mut(&language_server_id)
        {
            language_server_status.has_pending_diagnostic_updates = true;
        }

        cx.emit(LspStoreEvent::DiskBasedDiagnosticsStarted { language_server_id });
        cx.emit(LspStoreEvent::LanguageServerUpdate {
            language_server_id,
            name: self
                .language_server_adapter_for_id(language_server_id)
                .map(|adapter| adapter.name()),
            message: proto::update_language_server::Variant::DiskBasedDiagnosticsUpdating(
                Default::default(),
            ),
        })
    }

    pub fn disk_based_diagnostics_finished(
        &mut self,
        language_server_id: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        if let Some(language_server_status) =
            self.language_server_statuses.get_mut(&language_server_id)
        {
            language_server_status.has_pending_diagnostic_updates = false;
        }

        cx.emit(LspStoreEvent::DiskBasedDiagnosticsFinished { language_server_id });
        cx.emit(LspStoreEvent::LanguageServerUpdate {
            language_server_id,
            name: self
                .language_server_adapter_for_id(language_server_id)
                .map(|adapter| adapter.name()),
            message: proto::update_language_server::Variant::DiskBasedDiagnosticsUpdated(
                Default::default(),
            ),
        })
    }

    // After saving a buffer using a language server that doesn't provide a disk-based progress token,
    // kick off a timer that will reset every time the buffer is saved. If the timer eventually fires,
    // simulate disk-based diagnostics being finished so that other pieces of UI (e.g., project
    // diagnostics view, diagnostic status bar) can update. We don't emit an event right away because
    // the language server might take some time to publish diagnostics.
    fn simulate_disk_based_diagnostics_events_if_needed(
        &mut self,
        language_server_id: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        const DISK_BASED_DIAGNOSTICS_DEBOUNCE: Duration = Duration::from_secs(1);

        let Some(LanguageServerState::Running {
            simulate_disk_based_diagnostics_completion,
            adapter,
            ..
        }) = self
            .as_local_mut()
            .and_then(|local_store| local_store.language_servers.get_mut(&language_server_id))
        else {
            return;
        };

        if adapter.disk_based_diagnostics_progress_token.is_some() {
            return;
        }

        let prev_task =
            simulate_disk_based_diagnostics_completion.replace(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(DISK_BASED_DIAGNOSTICS_DEBOUNCE)
                    .await;

                this.update(cx, |this, cx| {
                    this.disk_based_diagnostics_finished(language_server_id, cx);

                    if let Some(LanguageServerState::Running {
                        simulate_disk_based_diagnostics_completion,
                        ..
                    }) = this.as_local_mut().and_then(|local_store| {
                        local_store.language_servers.get_mut(&language_server_id)
                    }) {
                        *simulate_disk_based_diagnostics_completion = None;
                    }
                })
                .ok();
            }));

        if prev_task.is_none() {
            self.disk_based_diagnostics_started(language_server_id, cx);
        }
    }

    pub fn language_server_statuses(
        &self,
    ) -> impl DoubleEndedIterator<Item = (LanguageServerId, &LanguageServerStatus)> {
        self.language_server_statuses
            .iter()
            .map(|(key, value)| (*key, value))
    }

    fn should_forward_untagged_binary_status(&self, server_name: &LanguageServerName) -> bool {
        self.as_local().is_some_and(|local| {
            local
                .language_server_ids
                .keys()
                .any(|seed| &seed.name == server_name)
                || self
                    .language_server_statuses
                    .values()
                    .any(|status| &status.name == server_name)
        })
    }

    #[cfg(feature = "test-support")]
    pub fn has_language_server_seed_for_worktree(&self, worktree_id: WorktreeId) -> bool {
        self.as_local().is_some_and(|local| {
            local
                .language_server_ids
                .keys()
                .any(|seed| seed.worktree_id == worktree_id)
        })
    }

    pub(super) fn did_rename_entry(
        &self,
        worktree_id: WorktreeId,
        old_path: &Path,
        new_path: &Path,
        is_dir: bool,
    ) {
        maybe!({
            let local_store = self.as_local()?;

            let old_uri = lsp::Uri::from_file_path(old_path)
                .ok()
                .map(|uri| uri.to_string())?;
            let new_uri = lsp::Uri::from_file_path(new_path)
                .ok()
                .map(|uri| uri.to_string())?;

            for language_server in local_store.language_servers_for_worktree(worktree_id) {
                let Some(filter) = local_store
                    .language_server_paths_watched_for_rename
                    .get(&language_server.server_id())
                else {
                    continue;
                };

                if filter.should_send_did_rename(&old_uri, is_dir) {
                    language_server
                        .notify::<DidRenameFiles>(RenameFilesParams {
                            files: vec![FileRename {
                                old_uri: old_uri.clone(),
                                new_uri: new_uri.clone(),
                            }],
                        })
                        .ok();
                }
            }
            Some(())
        });
    }

    pub(super) fn will_rename_entry(
        this: WeakEntity<Self>,
        worktree_id: WorktreeId,
        old_path: &Path,
        new_path: &Path,
        is_dir: bool,
        cx: AsyncApp,
    ) -> Task<ProjectTransaction> {
        let old_uri = lsp::Uri::from_file_path(old_path)
            .ok()
            .map(|uri| uri.to_string());
        let new_uri = lsp::Uri::from_file_path(new_path)
            .ok()
            .map(|uri| uri.to_string());
        cx.spawn(async move |cx| {
            let mut tasks = vec![];
            this.update(cx, |this, cx| {
                let local_store = this.as_local()?;
                let old_uri = old_uri?;
                let new_uri = new_uri?;
                for language_server in local_store.language_servers_for_worktree(worktree_id) {
                    let Some(filter) = local_store
                        .language_server_paths_watched_for_rename
                        .get(&language_server.server_id())
                    else {
                        continue;
                    };

                    if !filter.should_send_will_rename(&old_uri, is_dir) {
                        continue;
                    }
                    let request_timeout = ProjectSettings::get_global(cx)
                        .global_lsp_settings
                        .get_request_timeout();

                    let apply_edit = cx.spawn({
                        let old_uri = old_uri.clone();
                        let new_uri = new_uri.clone();
                        let language_server = language_server.clone();
                        async move |this, cx| {
                            let edit = language_server
                                .request::<WillRenameFiles>(
                                    RenameFilesParams {
                                        files: vec![FileRename { old_uri, new_uri }],
                                    },
                                    request_timeout,
                                )
                                .await
                                .into_response()
                                .context("will rename files")
                                .log_err()
                                .flatten()?;

                            LocalLspStore::deserialize_workspace_edit(
                                this.upgrade()?,
                                edit,
                                false,
                                language_server.clone(),
                                cx,
                            )
                            .await
                            .ok()
                        }
                    });
                    tasks.push(apply_edit);
                }
                Some(())
            })
            .ok()
            .flatten();
            let mut merged_transaction = ProjectTransaction::default();
            for task in tasks {
                // Await on tasks sequentially so that the order of application of edits is deterministic
                // (at least with regards to the order of registration of language servers)
                if let Some(transaction) = task.await {
                    for (buffer, buffer_transaction) in transaction.0 {
                        merged_transaction.0.insert(buffer, buffer_transaction);
                    }
                }
            }
            merged_transaction
        })
    }

    fn lsp_notify_abs_paths_changed(
        &mut self,
        server_id: LanguageServerId,
        changes: Vec<PathEvent>,
    ) {
        maybe!({
            let server = self.language_server_for_id(server_id)?;
            let changes = changes
                .into_iter()
                .filter_map(|event| {
                    let typ = match event.kind? {
                        PathEventKind::Created => lsp::FileChangeType::CREATED,
                        PathEventKind::Removed => lsp::FileChangeType::DELETED,
                        PathEventKind::Changed | PathEventKind::Rescan => {
                            lsp::FileChangeType::CHANGED
                        }
                    };
                    Some(lsp::FileEvent {
                        uri: file_path_to_lsp_url(&event.path).log_err()?,
                        typ,
                    })
                })
                .collect::<Vec<_>>();
            if !changes.is_empty() {
                server
                    .notify::<lsp::notification::DidChangeWatchedFiles>(
                        lsp::DidChangeWatchedFilesParams { changes },
                    )
                    .ok();
            }
            Some(())
        });
    }

    pub fn language_server_for_id(&self, id: LanguageServerId) -> Option<Arc<LanguageServer>> {
        self.as_local()?.language_server_for_id(id)
    }

    fn on_lsp_progress(
        &mut self,
        progress_params: lsp::ProgressParams,
        language_server_id: LanguageServerId,
        disk_based_diagnostics_progress_token: Option<String>,
        cx: &mut Context<Self>,
    ) {
        match progress_params.value {
            lsp::ProgressParamsValue::WorkDone(progress) => {
                self.handle_work_done_progress(
                    progress,
                    language_server_id,
                    disk_based_diagnostics_progress_token,
                    ProgressToken::from_lsp(progress_params.token),
                    cx,
                );
            }
            lsp::ProgressParamsValue::WorkspaceDiagnostic(report) => {
                let lsp::NumberOrString::String(token) = progress_params.token else {
                    return;
                };
                let registration_id = token
                    .split_once(WORKSPACE_DIAGNOSTICS_TOKEN_START)
                    .map(|(_, id)| id.to_owned());
                if let Some(LanguageServerState::Running {
                    workspace_diagnostics_refresh_tasks,
                    ..
                }) = self
                    .as_local_mut()
                    .and_then(|local| local.language_servers.get_mut(&language_server_id))
                    && let Some(workspace_diagnostics) =
                        workspace_diagnostics_refresh_tasks.get_mut(&registration_id)
                    && workspace_diagnostics.current_request_token.as_deref()
                        == Some(token.as_str())
                {
                    workspace_diagnostics.progress_tx.try_send(()).ok();
                    self.apply_workspace_diagnostic_report(
                        language_server_id,
                        report,
                        registration_id.map(SharedString::from),
                        cx,
                    )
                }
            }
        }
    }

    fn handle_work_done_progress(
        &mut self,
        progress: lsp::WorkDoneProgress,
        language_server_id: LanguageServerId,
        disk_based_diagnostics_progress_token: Option<String>,
        token: ProgressToken,
        cx: &mut Context<Self>,
    ) {
        let language_server_status =
            if let Some(status) = self.language_server_statuses.get_mut(&language_server_id) {
                status
            } else {
                return;
            };

        if !language_server_status.progress_tokens.contains(&token) {
            return;
        }

        let is_disk_based_diagnostics_progress =
            if let (Some(disk_based_token), ProgressToken::String(token)) =
                (&disk_based_diagnostics_progress_token, &token)
            {
                token.starts_with(disk_based_token)
            } else {
                false
            };

        match progress {
            lsp::WorkDoneProgress::Begin(report) => {
                if is_disk_based_diagnostics_progress {
                    self.disk_based_diagnostics_started(language_server_id, cx);
                }
                self.on_lsp_work_start(
                    language_server_id,
                    token.clone(),
                    LanguageServerProgress {
                        title: Some(report.title),
                        is_disk_based_diagnostics_progress,
                        is_cancellable: report.cancellable.unwrap_or(false),
                        message: report.message.clone(),
                        percentage: report.percentage.map(|p| p as usize),
                        last_update_at: cx.background_executor().now(),
                    },
                    cx,
                );
            }
            lsp::WorkDoneProgress::Report(report) => self.on_lsp_work_progress(
                language_server_id,
                token,
                LanguageServerProgress {
                    title: None,
                    is_disk_based_diagnostics_progress,
                    is_cancellable: report.cancellable.unwrap_or(false),
                    message: report.message,
                    percentage: report.percentage.map(|p| p as usize),
                    last_update_at: cx.background_executor().now(),
                },
                cx,
            ),
            lsp::WorkDoneProgress::End(_) => {
                language_server_status.progress_tokens.remove(&token);
                self.on_lsp_work_end(language_server_id, token.clone(), cx);
                if is_disk_based_diagnostics_progress {
                    self.disk_based_diagnostics_finished(language_server_id, cx);
                }
            }
        }
    }

    fn on_lsp_work_start(
        &mut self,
        language_server_id: LanguageServerId,
        token: ProgressToken,
        progress: LanguageServerProgress,
        cx: &mut Context<Self>,
    ) {
        if let Some(status) = self.language_server_statuses.get_mut(&language_server_id) {
            status.pending_work.insert(token.clone(), progress.clone());
            cx.notify();
        }
        cx.emit(LspStoreEvent::LanguageServerUpdate {
            language_server_id,
            name: self
                .language_server_adapter_for_id(language_server_id)
                .map(|adapter| adapter.name()),
            message: proto::update_language_server::Variant::WorkStart(proto::LspWorkStart {
                token: Some(token.to_proto()),
                title: progress.title,
                message: progress.message,
                percentage: progress.percentage.map(|p| p as u32),
                is_cancellable: Some(progress.is_cancellable),
            }),
        })
    }

    fn on_lsp_work_progress(
        &mut self,
        language_server_id: LanguageServerId,
        token: ProgressToken,
        progress: LanguageServerProgress,
        cx: &mut Context<Self>,
    ) {
        let mut did_update = false;
        if let Some(status) = self.language_server_statuses.get_mut(&language_server_id) {
            match status.pending_work.entry(token.clone()) {
                btree_map::Entry::Vacant(entry) => {
                    entry.insert(progress.clone());
                    did_update = true;
                }
                btree_map::Entry::Occupied(mut entry) => {
                    let entry = entry.get_mut();
                    if (progress.last_update_at - entry.last_update_at)
                        >= SERVER_PROGRESS_THROTTLE_TIMEOUT
                    {
                        entry.last_update_at = progress.last_update_at;
                        if progress.message.is_some() {
                            entry.message = progress.message.clone();
                        }
                        if progress.percentage.is_some() {
                            entry.percentage = progress.percentage;
                        }
                        entry.is_cancellable = progress.is_cancellable;
                        did_update = true;
                    }
                }
            }
        }

        if did_update {
            cx.emit(LspStoreEvent::LanguageServerUpdate {
                language_server_id,
                name: self
                    .language_server_adapter_for_id(language_server_id)
                    .map(|adapter| adapter.name()),
                message: proto::update_language_server::Variant::WorkProgress(
                    proto::LspWorkProgress {
                        token: Some(token.to_proto()),
                        message: progress.message,
                        percentage: progress.percentage.map(|p| p as u32),
                        is_cancellable: Some(progress.is_cancellable),
                    },
                ),
            })
        }
    }

    fn on_lsp_work_end(
        &mut self,
        language_server_id: LanguageServerId,
        token: ProgressToken,
        cx: &mut Context<Self>,
    ) {
        if let Some(status) = self.language_server_statuses.get_mut(&language_server_id) {
            let refresh_inlay_hints = status
                .pending_work
                .remove(&token)
                .is_some_and(|work| !work.is_disk_based_diagnostics_progress);
            if refresh_inlay_hints {
                self.refresh_inlay_hints_on_work_end(language_server_id, cx);
            }
            cx.notify();
        }

        cx.emit(LspStoreEvent::LanguageServerUpdate {
            language_server_id,
            name: self
                .language_server_adapter_for_id(language_server_id)
                .map(|adapter| adapter.name()),
            message: proto::update_language_server::Variant::WorkEnd(proto::LspWorkEnd {
                token: Some(token.to_proto()),
            }),
        })
    }

    pub async fn handle_resolve_completion_documentation(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ResolveCompletionDocumentation>,
        mut cx: AsyncApp,
    ) -> Result<proto::ResolveCompletionDocumentationResponse> {
        let lsp_completion = serde_json::from_slice(&envelope.payload.lsp_completion)?;
        let server_id = LanguageServerId(envelope.payload.language_server_id as usize);

        let (server_name, completion_task) = this.update(&mut cx, |this, cx| {
            let buffer_id = BufferId::new(envelope.payload.buffer_id)?;
            let buffer = this.buffer_store.read(cx).get_existing(buffer_id)?;
            let can_resolve = this.text_document_capability_matches_for_server(
                &buffer,
                server_id,
                "textDocument/completion",
                |capabilities| {
                    GetCompletions::can_resolve_completions(capabilities.server_capabilities)
                },
                cx,
            );
            let server = this
                .language_server_for_id(server_id)
                .with_context(|| format!("No language server {server_id}"))?;
            let server_name = server.name();

            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();

            let task = cx.background_spawn(async move {
                if can_resolve {
                    server
                        .request::<lsp::request::ResolveCompletionItem>(
                            lsp_completion,
                            request_timeout,
                        )
                        .await
                        .into_response()
                        .context("resolve completion item")
                } else {
                    anyhow::Ok(lsp_completion)
                }
            });
            anyhow::Ok((server_name, task))
        })?;
        let completion = completion_task.await?;

        let mut documentation_is_markdown = false;
        let lsp_completion = serde_json::to_string(&completion)?.into_bytes();
        let documentation = match completion.documentation {
            Some(lsp::Documentation::String(text)) => text,

            Some(lsp::Documentation::MarkupContent(lsp::MarkupContent { kind, value })) => {
                documentation_is_markdown = kind == lsp::MarkupKind::Markdown;
                value
            }

            _ => String::new(),
        };

        // If we have a new buffer_id, that means we're talking to a new client
        // and want to check for new text_edits in the completion too.
        let mut old_replace_start = None;
        let mut old_replace_end = None;
        let mut old_insert_start = None;
        let mut old_insert_end = None;
        let mut new_text = String::default();
        if let Ok(buffer_id) = BufferId::new(envelope.payload.buffer_id) {
            let buffer_snapshot = this.update(&mut cx, |this, cx| {
                let buffer = this.buffer_store.read(cx).get_existing(buffer_id)?;
                anyhow::Ok(buffer.read(cx).snapshot())
            })?;

            if let Some(text_edit) = completion.text_edit.as_ref() {
                match parse_completion_text_edit(text_edit, &buffer_snapshot) {
                    Ok(mut edit) => {
                        LineEnding::normalize(&mut edit.new_text);

                        new_text = edit.new_text;
                        old_replace_start = Some(serialize_anchor(&edit.replace_range.start));
                        old_replace_end = Some(serialize_anchor(&edit.replace_range.end));
                        if let Some(insert_range) = edit.insert_range {
                            old_insert_start = Some(serialize_anchor(&insert_range.start));
                            old_insert_end = Some(serialize_anchor(&insert_range.end));
                        }
                    }
                    Err(out_of_range) => {
                        log::debug!(
                            "resolved completion from {server_name} (server {server_id}) out of expected range: {out_of_range}"
                        );
                    }
                }
            }
        }

        Ok(proto::ResolveCompletionDocumentationResponse {
            documentation,
            documentation_is_markdown,
            old_replace_start,
            old_replace_end,
            new_text,
            lsp_completion,
            old_insert_start,
            old_insert_end,
        })
    }

    async fn handle_on_type_formatting(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::OnTypeFormatting>,
        mut cx: AsyncApp,
    ) -> Result<proto::OnTypeFormattingResponse> {
        let on_type_formatting = this.update(&mut cx, |this, cx| {
            let buffer_id = BufferId::new(envelope.payload.buffer_id)?;
            let buffer = this.buffer_store.read(cx).get_existing(buffer_id)?;
            let position = envelope
                .payload
                .position
                .and_then(deserialize_anchor)
                .context("invalid position")?;
            anyhow::Ok(this.apply_on_type_formatting(
                buffer,
                position,
                envelope.payload.trigger.clone(),
                cx,
            ))
        })?;

        let transaction = on_type_formatting
            .await?
            .as_ref()
            .map(language::proto::serialize_transaction);
        Ok(proto::OnTypeFormattingResponse { transaction })
    }

    async fn handle_pull_workspace_diagnostics(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::PullWorkspaceDiagnostics>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let server_id = LanguageServerId::from_proto(envelope.payload.server_id);
        lsp_store.update(&mut cx, |lsp_store, _| {
            lsp_store.pull_workspace_diagnostics(server_id);
        });
        Ok(proto::Ack {})
    }

    async fn handle_open_buffer_for_symbol(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::OpenBufferForSymbol>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferForSymbolResponse> {
        let peer_id = envelope.original_sender_id().unwrap_or_default();
        let symbol = envelope.payload.symbol.context("invalid symbol")?;
        let symbol = Self::deserialize_symbol(symbol)?;
        this.read_with(&cx, |this, _| {
            if let SymbolLocation::OutsideProject {
                abs_path,
                signature,
            } = &symbol.path
            {
                let new_signature = this.symbol_signature(&abs_path);
                anyhow::ensure!(&new_signature == signature, "invalid symbol signature");
            }
            Ok(())
        })?;
        let buffer = this
            .update(&mut cx, |this, cx| {
                this.open_buffer_for_symbol(
                    &Symbol {
                        language_server_name: symbol.language_server_name,
                        source_worktree_id: symbol.source_worktree_id,
                        source_language_server_id: symbol.source_language_server_id,
                        path: symbol.path,
                        name: symbol.name,
                        kind: symbol.kind,
                        range: symbol.range,
                        label: CodeLabel::default(),
                        container_name: symbol.container_name,
                    },
                    cx,
                )
            })
            .await?;

        this.update(&mut cx, |this, cx| {
            let is_private = buffer
                .read(cx)
                .file()
                .map(|f| f.is_private())
                .unwrap_or_default();
            if is_private {
                Err(anyhow!(rpc::ErrorCode::UnsharedItem))
            } else {
                this.buffer_store
                    .update(cx, |buffer_store, cx| {
                        buffer_store.create_buffer_for_peer(&buffer, peer_id, cx)
                    })
                    .detach_and_log_err(cx);
                let buffer_id = buffer.read(cx).remote_id().to_proto();
                Ok(proto::OpenBufferForSymbolResponse { buffer_id })
            }
        })
    }

    fn symbol_signature(&self, abs_path: &Path) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(abs_path.to_string_lossy().as_bytes());
        hasher.update(self.nonce.to_be_bytes());
        hasher.finalize().as_slice().try_into().unwrap()
    }

    pub async fn handle_get_project_symbols(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetProjectSymbols>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetProjectSymbolsResponse> {
        let symbols = this
            .update(&mut cx, |this, cx| {
                this.symbols(&envelope.payload.query, cx)
            })
            .await?;

        Ok(proto::GetProjectSymbolsResponse {
            symbols: symbols.iter().map(Self::serialize_symbol).collect(),
        })
    }

    pub async fn handle_restart_language_servers(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RestartLanguageServers>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        this.update(&mut cx, |lsp_store, cx| {
            let buffers =
                lsp_store.buffer_ids_to_buffers(envelope.payload.buffer_ids.into_iter(), cx);
            lsp_store.restart_language_servers_for_buffers(
                buffers,
                envelope
                    .payload
                    .only_servers
                    .into_iter()
                    .filter_map(|selector| {
                        Some(match selector.selector? {
                            proto::language_server_selector::Selector::ServerId(server_id) => {
                                LanguageServerSelector::Id(LanguageServerId::from_proto(server_id))
                            }
                            proto::language_server_selector::Selector::Name(name) => {
                                LanguageServerSelector::Name(LanguageServerName(
                                    SharedString::from(name),
                                ))
                            }
                        })
                    })
                    .collect(),
                cx,
            );
        });

        Ok(proto::Ack {})
    }

    pub async fn handle_stop_language_servers(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::StopLanguageServers>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        lsp_store.update(&mut cx, |lsp_store, cx| {
            if envelope.payload.all
                && envelope.payload.also_servers.is_empty()
                && envelope.payload.buffer_ids.is_empty()
            {
                lsp_store.stop_all_language_servers(cx);
            } else {
                let buffers =
                    lsp_store.buffer_ids_to_buffers(envelope.payload.buffer_ids.into_iter(), cx);
                lsp_store
                    .stop_language_servers_for_buffers(
                        buffers,
                        envelope
                            .payload
                            .also_servers
                            .into_iter()
                            .filter_map(|selector| {
                                Some(match selector.selector? {
                                    proto::language_server_selector::Selector::ServerId(
                                        server_id,
                                    ) => LanguageServerSelector::Id(LanguageServerId::from_proto(
                                        server_id,
                                    )),
                                    proto::language_server_selector::Selector::Name(name) => {
                                        LanguageServerSelector::Name(LanguageServerName(
                                            SharedString::from(name),
                                        ))
                                    }
                                })
                            })
                            .collect(),
                        cx,
                    )
                    .detach_and_log_err(cx);
            }
        });

        Ok(proto::Ack {})
    }

    pub async fn handle_cancel_language_server_work(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::CancelLanguageServerWork>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        lsp_store.update(&mut cx, |lsp_store, cx| {
            if let Some(work) = envelope.payload.work {
                match work {
                    proto::cancel_language_server_work::Work::Buffers(buffers) => {
                        let buffers =
                            lsp_store.buffer_ids_to_buffers(buffers.buffer_ids.into_iter(), cx);
                        lsp_store.cancel_language_server_work_for_buffers(buffers, cx);
                    }
                    proto::cancel_language_server_work::Work::LanguageServerWork(work) => {
                        let server_id = LanguageServerId::from_proto(work.language_server_id);
                        let token = work
                            .token
                            .map(|token| {
                                ProgressToken::from_proto(token)
                                    .context("invalid work progress token")
                            })
                            .transpose()?;
                        lsp_store.cancel_language_server_work(server_id, token, cx);
                    }
                }
            }
            anyhow::Ok(())
        })?;

        Ok(proto::Ack {})
    }

    fn buffer_ids_to_buffers(
        &mut self,
        buffer_ids: impl Iterator<Item = u64>,
        cx: &mut Context<Self>,
    ) -> Vec<Entity<Buffer>> {
        buffer_ids
            .into_iter()
            .flat_map(|buffer_id| {
                self.buffer_store
                    .read(cx)
                    .get(BufferId::new(buffer_id).log_err()?)
            })
            .collect::<Vec<_>>()
    }

    async fn handle_apply_additional_edits_for_completion(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ApplyCompletionAdditionalEdits>,
        mut cx: AsyncApp,
    ) -> Result<proto::ApplyCompletionAdditionalEditsResponse> {
        let (buffer, completion, all_commit_ranges) = this.update(&mut cx, |this, cx| {
            let buffer_id = BufferId::new(envelope.payload.buffer_id)?;
            let buffer = this.buffer_store.read(cx).get_existing(buffer_id)?;
            let completion = Self::deserialize_completion(
                envelope.payload.completion.context("invalid completion")?,
            )?;
            let all_commit_ranges = envelope
                .payload
                .all_commit_ranges
                .into_iter()
                .map(language::proto::deserialize_anchor_range)
                .collect::<Result<Vec<_>, _>>()?;
            anyhow::Ok((buffer, completion, all_commit_ranges))
        })?;

        let apply_additional_edits = this.update(&mut cx, |this, cx| {
            this.apply_additional_edits_for_completion(
                buffer,
                Rc::new(RefCell::new(Box::new([Completion {
                    replace_range: completion.replace_range,
                    new_text: completion.new_text,
                    source: completion.source,
                    documentation: None,
                    label: CodeLabel::default(),
                    match_start: None,
                    snippet_deduplication_key: None,
                    insert_text_mode: None,
                    icon_path: None,
                    icon_color: None,
                    confirm: None,
                    group: None,
                }]))),
                0,
                false,
                all_commit_ranges,
                cx,
            )
        });

        Ok(proto::ApplyCompletionAdditionalEditsResponse {
            transaction: apply_additional_edits
                .await?
                .as_ref()
                .map(language::proto::serialize_transaction),
        })
    }

    pub fn last_formatting_failure(&self) -> Option<&str> {
        self.last_formatting_failure.as_deref()
    }

    pub fn reset_last_formatting_failure(&mut self) {
        self.last_formatting_failure = None;
    }

    pub fn environment_for_buffer(
        &self,
        buffer: &Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(environment) = &self.as_local().map(|local| local.environment.clone()) {
            environment.update(cx, |env, cx| {
                env.buffer_environment(buffer, &self.worktree_store, cx)
            })
        } else {
            Task::ready(None).shared()
        }
    }

    pub fn format(
        &mut self,
        buffers: HashSet<Entity<Buffer>>,
        target: LspFormatTarget,
        push_to_history: bool,
        trigger: FormatTrigger,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<ProjectTransaction>> {
        let format = self.format_buffers(buffers, target, push_to_history, trigger, None, cx);
        cx.spawn(async move |_, _| {
            let FormattedBuffers { transaction, error } = format.await?;
            error.map_or(Ok(transaction), Err)
        })
    }

    /// Like [`Self::format`], but stops after `timeout`, and returns the edits that formatting made
    /// before that or before a failure too.
    pub fn format_buffers(
        &mut self,
        buffers: HashSet<Entity<Buffer>>,
        target: LspFormatTarget,
        push_to_history: bool,
        trigger: FormatTrigger,
        timeout: Option<Duration>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<FormattedBuffers>> {
        let logger = zlog::scoped!("format");
        if self.as_local().is_some() {
            zlog::trace!(logger => "Formatting locally");
            let logger = zlog::scoped!(logger => "local");
            let buffers = buffers
                .into_iter()
                .map(|buffer_handle| {
                    let buffer = buffer_handle.read(cx);
                    let buffer_abs_path = File::from_dyn(buffer.file())
                        .and_then(|file| file.as_local().map(|f| f.abs_path(cx)));

                    let (id, version) = (buffer.remote_id(), buffer.version());
                    (buffer_handle, buffer_abs_path, id, version)
                })
                .collect::<Vec<_>>();

            let mut timeout = optional_timer(timeout, cx.background_executor());
            cx.spawn(async move |lsp_store, cx| {
                let mut formattable_buffers = Vec::with_capacity(buffers.len());

                for (handle, abs_path, id, version) in buffers {
                    let env = lsp_store.update(cx, |lsp_store, cx| {
                        lsp_store.environment_for_buffer(&handle, cx)
                    })?;
                    let env = futures::select_biased! {
                        env = env.fuse() => env,
                        () = timeout => {
                            zlog::warn!(logger => "timed out waiting for the environment");
                            return Ok(FormattedBuffers::default());
                        }
                    };

                    let ranges = match &target {
                        LspFormatTarget::Buffers => None,
                        LspFormatTarget::Ranges(ranges) => {
                            Some(ranges.get(&id).context("No format ranges provided for buffer")?.clone())
                        }
                    };

                    formattable_buffers.push(FormattableBuffer {
                        handle,
                        abs_path,
                        env,
                        ranges,
                        version,
                    });
                }
                zlog::trace!(logger => "Formatting {:?} buffers", formattable_buffers.len());

                let format_timer = zlog::time!(logger => "Formatting buffers");
                let result = LocalLspStore::format_locally(
                    lsp_store.clone(),
                    formattable_buffers,
                    push_to_history,
                    trigger,
                    timeout,
                    logger,
                    cx,
                )
                .await;
                format_timer.end();

                zlog::trace!(logger => "Formatting completed with result {:?}", result.as_ref().map(|_| "<project-transaction>"));

                lsp_store.update(cx, |lsp_store, _| {
                    let error = match &result {
                        Ok(formatted) => formatted.error.as_ref(),
                        Err(error) => Some(error),
                    };
                    lsp_store.update_last_formatting_failure(error);
                })?;

                result
            })
        } else if let Some((client, project_id)) = self.upstream_client() {
            zlog::trace!(logger => "Formatting remotely");
            let logger = zlog::scoped!(logger => "remote");

            let buffer_ranges = match &target {
                LspFormatTarget::Buffers => Vec::new(),
                LspFormatTarget::Ranges(ranges) => ranges
                    .iter()
                    .map(|(buffer_id, ranges)| proto::BufferFormatRanges {
                        buffer_id: buffer_id.to_proto(),
                        ranges: ranges.iter().cloned().map(serialize_anchor_range).collect(),
                    })
                    .collect(),
            };
            // The ranges are from these versions, so later edits can make them stale.
            let buffer_versions = Vec::from_iter(buffers.iter().map(|buffer| {
                let buffer = buffer.read(cx);
                proto::BufferVersion {
                    id: buffer.remote_id().to_proto(),
                    version: serialize_version(&buffer.version()),
                }
            }));

            // The response doesn't say when the transaction's edits arrived. As when formatting
            // locally, typing before them and typing after them are undone separately.
            let remote_edits = Rc::new(RefCell::new(Vec::new()));
            let subscriptions = Vec::from_iter(buffers.iter().map(|buffer| {
                let remote_edits = remote_edits.clone();
                cx.subscribe(buffer, move |_, buffer, event, cx| {
                    if let language::BufferEvent::Edited { source } = event
                        && !source.is_local()
                    {
                        buffer.update(cx, |buffer, _| {
                            buffer.finalize_last_transaction();
                        });
                        let version = buffer.read(cx).version();
                        let remote_edit = (buffer, version, Instant::now());
                        remote_edits.borrow_mut().push(remote_edit);
                    }
                })
            }));

            // The host stops at the timeout, so give its reply and edits time to arrive.
            let response_timeout = timeout.map(|timeout| timeout + Duration::from_secs(1));
            let mut response_timeout = optional_timer(response_timeout, cx.background_executor());
            let buffer_store = self.buffer_store();
            cx.spawn(async move |lsp_store, cx| {
                let _subscriptions = subscriptions;
                zlog::trace!(logger => "Sending remote format request");
                let request_timer = zlog::time!(logger => "remote format request");
                let request = client
                    .request(proto::FormatBuffers {
                        project_id,
                        trigger: trigger as i32,
                        buffer_ids: buffers
                            .iter()
                            .map(|buffer| buffer.read_with(cx, |buffer, _| buffer.remote_id().to_proto()))
                            .collect(),
                        buffer_ranges,
                        buffer_versions,
                        timeout_ms: timeout.map(|timeout| timeout.as_millis() as u64),
                    });
                let response = futures::select_biased! {
                    response = request.fuse() => response,
                    () = response_timeout => {
                        zlog::warn!(logger => "timed out waiting for the formatting response");
                        return Ok(FormattedBuffers::default());
                    }
                };
                let result = response
                    .and_then(|response| {
                        let transaction = response.transaction.context("missing transaction")?;
                        Ok((transaction, response.error.map(|error| anyhow!(error))))
                    });
                request_timer.end();

                zlog::trace!(logger => "Remote format request resolved to {:?}", result.as_ref().map(|_| "<project_transaction>"));

                lsp_store.update(cx, |lsp_store, _| {
                    let error = match &result {
                        Ok((_, error)) => error.as_ref(),
                        Err(error) => Some(error),
                    };
                    lsp_store.update_last_formatting_failure(error);
                })?;

                let (transaction_response, error) = result?;
                let _timer = zlog::time!(logger => "deserializing project transaction");
                let transaction = buffer_store.update(cx, |buffer_store, cx| {
                    buffer_store.deserialize_project_transaction(transaction_response, false, cx)
                });
                let transaction = futures::select_biased! {
                    transaction = transaction.fuse() => transaction?,
                    () = response_timeout => {
                        zlog::warn!(logger => "timed out waiting for the formatting edits");
                        return Ok(FormattedBuffers { error, ..Default::default() });
                    }
                };
                if push_to_history {
                    let remote_edits = remote_edits.take();
                    for (buffer, transaction) in &transaction.0 {
                        let first_edit = remote_edits.iter().find(|(edited, version, _)| {
                            let mut edit_ids = transaction.edit_ids.iter();
                            edited == buffer && edit_ids.any(|edit_id| version.observed(*edit_id))
                        });
                        let first_edit_at = first_edit.map_or_else(Instant::now, |edit| edit.2);
                        buffer.update(cx, |buffer, _| {
                            buffer.push_transaction(transaction.clone(), first_edit_at)
                        });
                    }
                }
                Ok(FormattedBuffers { transaction, error })
            })
        } else {
            zlog::trace!(logger => "Not formatting");
            Task::ready(Ok(FormattedBuffers::default()))
        }
    }

    async fn handle_format_buffers(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FormatBuffers>,
        mut cx: AsyncApp,
    ) -> Result<proto::FormatBuffersResponse> {
        let sender_id = envelope.original_sender_id().unwrap_or_default();
        let executor = cx.background_executor().clone();
        let started_at = executor.now();
        let timeout = envelope.payload.timeout_ms.map(Duration::from_millis);
        let mut deadline = optional_timer(timeout, &executor);
        // Edits made before the request can arrive after it, because a collaborator sends its next
        // edits only after the previous ones are acknowledged.
        for buffer_version in &envelope.payload.buffer_versions {
            let buffer_id = BufferId::new(buffer_version.id)?;
            let buffer = this.read_with(&cx, |this, cx| {
                this.buffer_store.read(cx).get_existing(buffer_id)
            })?;
            let received = buffer.update(&mut cx, |buffer, _| {
                buffer.wait_for_version(deserialize_version(&buffer_version.version))
            });
            futures::select_biased! {
                received = received.fuse() => received?,
                () = deadline => {
                    log::warn!("timed out waiting for the edits made before a formatting request");
                    return Ok(proto::FormatBuffersResponse {
                        transaction: Some(proto::ProjectTransaction::default()),
                        error: None,
                    });
                }
            }
        }
        let format = this.update(&mut cx, |this, cx| {
            let mut buffers = HashSet::default();
            for buffer_id in &envelope.payload.buffer_ids {
                let buffer_id = BufferId::new(*buffer_id)?;
                buffers.insert(this.buffer_store.read(cx).get_existing(buffer_id)?);
            }

            let target = if envelope.payload.buffer_ranges.is_empty() {
                LspFormatTarget::Buffers
            } else {
                let mut ranges_map = BTreeMap::new();
                for buffer_range in &envelope.payload.buffer_ranges {
                    let buffer_id = BufferId::new(buffer_range.buffer_id)?;
                    let ranges: Result<Vec<_>> = buffer_range
                        .ranges
                        .iter()
                        .map(|range| {
                            deserialize_anchor_range(*range).context("invalid anchor range")
                        })
                        .collect();
                    ranges_map.insert(buffer_id, ranges?);
                }
                for buffer in &envelope.payload.buffer_versions {
                    let buffer_id = BufferId::new(buffer.id)?;
                    if let Some(ranges) = ranges_map.get_mut(&buffer_id) {
                        let version = deserialize_version(&buffer.version);
                        let buffer = this.buffer_store.read(cx).get_existing(buffer_id)?;
                        retain_unedited_ranges(ranges, &version, buffer.read(cx));
                    }
                }
                LspFormatTarget::Ranges(ranges_map)
            };

            let trigger = FormatTrigger::from_proto(envelope.payload.trigger);
            let waited = executor.now() - started_at;
            let timeout = timeout.map(|timeout| timeout.saturating_sub(waited));
            anyhow::Ok(this.format_buffers(buffers, target, false, trigger, timeout, cx))
        })?;

        let FormattedBuffers {
            transaction: project_transaction,
            error,
        } = format.await?;
        // Clients that predate `error` ignore it, so a failure without edits stays an error
        // response.
        let error = match error {
            Some(error) if project_transaction.0.is_empty() => return Err(error),
            error => error.map(|error| format!("{error:#}")),
        };
        let project_transaction = this.update(&mut cx, |this, cx| {
            this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.serialize_project_transaction_for_peer(
                    project_transaction,
                    sender_id,
                    cx,
                )
            })
        });
        Ok(proto::FormatBuffersResponse {
            transaction: Some(project_transaction),
            error,
        })
    }

    async fn handle_apply_code_action_kind(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ApplyCodeActionKind>,
        mut cx: AsyncApp,
    ) -> Result<proto::ApplyCodeActionKindResponse> {
        let sender_id = envelope.original_sender_id().unwrap_or_default();
        let format = this.update(&mut cx, |this, cx| {
            let mut buffers = HashSet::default();
            for buffer_id in &envelope.payload.buffer_ids {
                let buffer_id = BufferId::new(*buffer_id)?;
                buffers.insert(this.buffer_store.read(cx).get_existing(buffer_id)?);
            }
            let kind = match envelope.payload.kind.as_str() {
                "" => CodeActionKind::EMPTY,
                "quickfix" => CodeActionKind::QUICKFIX,
                "refactor" => CodeActionKind::REFACTOR,
                "refactor.extract" => CodeActionKind::REFACTOR_EXTRACT,
                "refactor.inline" => CodeActionKind::REFACTOR_INLINE,
                "refactor.rewrite" => CodeActionKind::REFACTOR_REWRITE,
                "source" => CodeActionKind::SOURCE,
                "source.organizeImports" => CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                "source.fixAll" => CodeActionKind::SOURCE_FIX_ALL,
                _ => anyhow::bail!(
                    "Invalid code action kind {}",
                    envelope.payload.kind.as_str()
                ),
            };
            anyhow::Ok(this.apply_code_action_kind(buffers, kind, false, cx))
        })?;

        let project_transaction = format.await?;
        let project_transaction = this.update(&mut cx, |this, cx| {
            this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.serialize_project_transaction_for_peer(
                    project_transaction,
                    sender_id,
                    cx,
                )
            })
        });
        Ok(proto::ApplyCodeActionKindResponse {
            transaction: Some(project_transaction),
        })
    }

    async fn shutdown_language_server(
        server_state: Option<LanguageServerState>,
        name: LanguageServerName,
        cx: &mut AsyncApp,
    ) {
        let server = match server_state {
            Some(LanguageServerState::Starting { startup, .. }) => {
                let mut timer = cx
                    .background_executor()
                    .timer(SERVER_LAUNCHING_BEFORE_SHUTDOWN_TIMEOUT)
                    .fuse();

                select! {
                    server = startup.fuse() => server,
                    () = timer => {
                        log::info!("timeout waiting for language server {name} to finish launching before stopping");
                        None
                    },
                }
            }

            Some(LanguageServerState::Running { server, .. }) => Some(server),

            None => None,
        };

        let Some(server) = server else { return };
        if let Some(shutdown) = server.shutdown() {
            shutdown.await;
        }
    }

    // Returns a list of all of the worktrees which no longer have a language server and the root path
    // for the stopped server
    fn stop_local_language_server(
        &mut self,
        server_id: LanguageServerId,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let local = match &mut self.mode {
            LspStoreMode::Local(local) => local,
            _ => {
                return Task::ready(());
            }
        };

        // Remove this server ID from all entries in the given worktree.
        local
            .language_server_ids
            .retain(|_, state| state.id != server_id);
        self.buffer_store.update(cx, |buffer_store, cx| {
            for buffer in buffer_store.buffers() {
                buffer.update(cx, |buffer, cx| {
                    buffer.update_diagnostics(server_id, DiagnosticSet::new([], buffer), cx);
                    buffer.set_completion_triggers(server_id, Default::default(), cx);
                });
            }
        });

        let mut cleared_paths: Vec<ProjectPath> = Vec::new();
        for (worktree_id, summaries) in self.diagnostic_summaries.iter_mut() {
            summaries.retain(|path, summaries_by_server_id| {
                if summaries_by_server_id.remove(&server_id).is_some() {
                    if let Some((client, project_id)) = self.downstream_client.clone() {
                        client
                            .send(proto::UpdateDiagnosticSummary {
                                project_id,
                                worktree_id: worktree_id.to_proto(),
                                summary: Some(proto::DiagnosticSummary {
                                    path: path.as_ref().as_unix_str().to_owned(),
                                    language_server_id: server_id.0 as u64,
                                    error_count: 0,
                                    warning_count: 0,
                                }),
                                more_summaries: Vec::new(),
                            })
                            .log_err();
                    }
                    cleared_paths.push(ProjectPath {
                        worktree_id: *worktree_id,
                        path: path.clone(),
                    });
                    !summaries_by_server_id.is_empty()
                } else {
                    true
                }
            });
        }
        if !cleared_paths.is_empty() {
            cx.emit(LspStoreEvent::DiagnosticsUpdated {
                server_id,
                paths: cleared_paths,
            });
        }

        let local = self.as_local_mut().unwrap();
        for diagnostics in local.diagnostics.values_mut() {
            diagnostics.retain(|_, diagnostics_by_server_id| {
                if let Ok(ix) = diagnostics_by_server_id.binary_search_by_key(&server_id, |e| e.0) {
                    diagnostics_by_server_id.remove(ix);
                    !diagnostics_by_server_id.is_empty()
                } else {
                    true
                }
            });
        }
        local.language_server_watched_paths.remove(&server_id);
        local
            .language_server_paths_watched_for_rename
            .remove(&server_id);
        local
            .language_server_dynamic_registrations
            .remove(&server_id);
        local.initial_server_capabilities.remove(&server_id);

        let server_state = local.language_servers.remove(&server_id);
        self.cleanup_lsp_data(server_id);
        let name = self
            .language_server_statuses
            .remove(&server_id)
            .map(|status| status.name)
            .or_else(|| {
                if let Some(LanguageServerState::Running { adapter, .. }) = server_state.as_ref() {
                    Some(adapter.name())
                } else {
                    None
                }
            });

        if let Some(name) = name {
            log::info!("stopping language server {name}");
            if let Some(local) = self.as_local() {
                local.update_binary_status(name.clone(), BinaryStatus::Stopping);
            }
            cx.notify();

            return cx.spawn(async move |lsp_store, cx| {
                Self::shutdown_language_server(server_state, name.clone(), cx).await;
                lsp_store
                    .update(cx, |lsp_store, cx| {
                        if let Some(local) = lsp_store.as_local() {
                            local.update_binary_status(name, BinaryStatus::Stopped);
                        }
                        cx.emit(LspStoreEvent::LanguageServerRemoved(server_id));
                        cx.notify();
                    })
                    .ok();
            });
        }

        if server_state.is_some() {
            cx.emit(LspStoreEvent::LanguageServerRemoved(server_id));
        }
        Task::ready(())
    }

    pub fn stop_all_language_servers(&mut self, cx: &mut Context<Self>) {
        if let Some(local) = self.as_local_mut() {
            local.auto_start_language_servers = false;
            local.language_server_start_overrides.clear();
        }
        self.shutdown_all_language_servers(cx).detach();
    }

    pub fn shutdown_all_language_servers(&mut self, cx: &mut Context<Self>) -> Task<()> {
        if let Some((client, project_id)) = self.upstream_client() {
            let request = client.request(proto::StopLanguageServers {
                project_id,
                buffer_ids: Vec::new(),
                also_servers: Vec::new(),
                all: true,
            });
            cx.background_spawn(async move {
                request.await.ok();
            })
        } else {
            let Some(local) = self.as_local_mut() else {
                return Task::ready(());
            };
            local.language_server_restart_tasks.clear();
            let language_servers_to_stop = local
                .language_server_ids
                .values()
                .map(|state| state.id)
                .collect();
            local.lsp_tree.remove_nodes(&language_servers_to_stop);
            let tasks = language_servers_to_stop
                .into_iter()
                .map(|server| self.stop_local_language_server(server, cx))
                .collect::<Vec<_>>();
            cx.background_spawn(async move {
                futures::future::join_all(tasks).await;
            })
        }
    }

    pub fn restart_all_language_servers(&mut self, cx: &mut Context<Self>) {
        if let Some(local) = self.as_local_mut() {
            local.auto_start_language_servers = true;
            local.language_server_start_overrides.clear();
        }
        let buffers = self.buffer_store.read(cx).buffers().collect();
        self.restart_language_servers_for_buffers(buffers, HashSet::default(), cx);
    }

    pub fn restart_language_servers_for_buffers(
        &mut self,
        buffers: Vec<Entity<Buffer>>,
        only_restart_servers: HashSet<LanguageServerSelector>,
        cx: &mut Context<Self>,
    ) {
        if let Some((client, project_id)) = self.upstream_client() {
            let request = client.request(proto::RestartLanguageServers {
                project_id,
                buffer_ids: buffers
                    .into_iter()
                    .map(|b| b.read(cx).remote_id().to_proto())
                    .collect(),
                only_servers: only_restart_servers
                    .into_iter()
                    .map(|selector| {
                        let selector = match selector {
                            LanguageServerSelector::Id(language_server_id) => {
                                proto::language_server_selector::Selector::ServerId(
                                    language_server_id.to_proto(),
                                )
                            }
                            LanguageServerSelector::Name(language_server_name) => {
                                proto::language_server_selector::Selector::Name(
                                    language_server_name.to_string(),
                                )
                            }
                        };
                        proto::LanguageServerSelector {
                            selector: Some(selector),
                        }
                    })
                    .collect(),
                all: false,
            });
            cx.background_spawn(request).detach_and_log_err(cx);
        } else {
            self.restart_local_language_servers_for_buffers(
                buffers,
                only_restart_servers,
                LanguageServerStartMode::Explicit,
                cx,
            );
        }
    }

    pub fn stop_language_servers_for_buffers(
        &mut self,
        buffers: Vec<Entity<Buffer>>,
        also_stop_servers: HashSet<LanguageServerSelector>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if let Some((client, project_id)) = self.upstream_client() {
            let request = client.request(proto::StopLanguageServers {
                project_id,
                buffer_ids: buffers
                    .into_iter()
                    .map(|b| b.read(cx).remote_id().to_proto())
                    .collect(),
                also_servers: also_stop_servers
                    .into_iter()
                    .map(|selector| {
                        let selector = match selector {
                            LanguageServerSelector::Id(language_server_id) => {
                                proto::language_server_selector::Selector::ServerId(
                                    language_server_id.to_proto(),
                                )
                            }
                            LanguageServerSelector::Name(language_server_name) => {
                                proto::language_server_selector::Selector::Name(
                                    language_server_name.to_string(),
                                )
                            }
                        };
                        proto::LanguageServerSelector {
                            selector: Some(selector),
                        }
                    })
                    .collect(),
                all: false,
            });
            cx.background_spawn(async move {
                let _ = request.await?;
                Ok(())
            })
        } else {
            let (stopped_names, task) =
                self.stop_local_language_servers_for_buffers(&buffers, also_stop_servers, cx);
            if let Some(local) = self.as_local_mut() {
                local
                    .language_server_start_overrides
                    .extend(stopped_names.into_iter().map(|name| (name, false)));
            }
            cx.background_spawn(async move {
                task.await;
                Ok(())
            })
        }
    }

    fn restart_local_language_servers_for_buffers(
        &mut self,
        buffers: Vec<Entity<Buffer>>,
        only_restart_servers: HashSet<LanguageServerSelector>,
        start_mode: LanguageServerStartMode,
        cx: &mut Context<Self>,
    ) {
        let Some(local) = self.as_local_mut() else {
            return;
        };
        local
            .language_server_restart_tasks
            .retain(|task| !task.is_ready());
        let (_, stop_task) = if only_restart_servers.is_empty() {
            self.stop_local_language_servers_for_buffers(&buffers, HashSet::default(), cx)
        } else {
            self.stop_local_language_servers_for_buffers(&[], only_restart_servers.clone(), cx)
        };
        let stop_task = stop_task.shared();
        cx.background_spawn(stop_task.clone()).detach();
        let task = cx.spawn(async move |lsp_store, cx| {
            stop_task.await;
            lsp_store
                .update(cx, |lsp_store, cx| {
                    let Some(local) = lsp_store.as_local_mut() else {
                        return;
                    };
                    for buffer in buffers {
                        if local
                            .registered_buffers
                            .contains_key(&buffer.read(cx).remote_id())
                        {
                            local.register_buffer_with_language_servers(
                                &buffer,
                                only_restart_servers.clone(),
                                start_mode,
                                cx,
                            );
                        }
                    }
                })
                .ok();
        });
        if let Some(local) = self.as_local_mut() {
            local.language_server_restart_tasks.push(task);
        }
    }

    fn stop_local_language_servers_for_buffers(
        &mut self,
        buffers: &[Entity<Buffer>],
        also_stop_servers: HashSet<LanguageServerSelector>,
        cx: &mut Context<Self>,
    ) -> (HashSet<LanguageServerName>, Task<()>) {
        let Some(local) = self.as_local_mut() else {
            return (HashSet::default(), Task::ready(()));
        };
        let mut language_server_names_to_stop = BTreeSet::default();
        let mut language_servers_to_stop = also_stop_servers
            .into_iter()
            .flat_map(|selector| match selector {
                LanguageServerSelector::Id(id) => Some(id),
                LanguageServerSelector::Name(name) => {
                    language_server_names_to_stop.insert(name);
                    None
                }
            })
            .collect::<BTreeSet<_>>();

        let mut covered_worktrees = HashSet::default();
        for buffer in buffers {
            buffer.update(cx, |buffer, cx| {
                language_servers_to_stop.extend(local.language_server_ids_for_buffer(buffer, cx));
                if let Some(worktree_id) = buffer.file().map(|f| f.worktree_id(cx))
                    && covered_worktrees.insert(worktree_id)
                {
                    language_server_names_to_stop.retain(|name| {
                        let old_ids_count = language_servers_to_stop.len();
                        let all_language_servers_with_this_name = local
                            .language_server_ids
                            .iter()
                            .filter_map(|(seed, state)| seed.name.eq(name).then(|| state.id));
                        language_servers_to_stop.extend(all_language_servers_with_this_name);
                        old_ids_count == language_servers_to_stop.len()
                    });
                }
            });
        }
        for name in language_server_names_to_stop {
            language_servers_to_stop.extend(
                local
                    .language_server_ids
                    .iter()
                    .filter_map(|(seed, v)| seed.name.eq(&name).then(|| v.id)),
            );
        }

        let stopped_names: HashSet<LanguageServerName> = language_servers_to_stop
            .iter()
            .filter_map(|id| {
                local
                    .language_server_ids
                    .iter()
                    .find(|(_, state)| state.id == *id)
                    .map(|(seed, _)| seed.name.clone())
            })
            .collect();

        local.lsp_tree.remove_nodes(&language_servers_to_stop);
        let tasks = language_servers_to_stop
            .into_iter()
            .map(|server| self.stop_local_language_server(server, cx))
            .collect::<Vec<_>>();

        (
            stopped_names,
            cx.background_spawn(futures::future::join_all(tasks).map(|_| ())),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn update_diagnostics(
        &mut self,
        server_id: LanguageServerId,
        diagnostics: lsp::PublishDiagnosticsParams,
        result_id: Option<SharedString>,
        source_kind: DiagnosticSourceKind,
        disk_based_sources: &[String],
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.merge_lsp_diagnostics(
            source_kind,
            vec![DocumentDiagnosticsUpdate {
                diagnostics,
                result_id,
                server_id,
                disk_based_sources: Cow::Borrowed(disk_based_sources),
                registration_id: None,
            }],
            |_, _, _| false,
            cx,
        )
    }

    pub fn merge_lsp_diagnostics(
        &mut self,
        source_kind: DiagnosticSourceKind,
        lsp_diagnostics: Vec<DocumentDiagnosticsUpdate<lsp::PublishDiagnosticsParams>>,
        merge: impl Fn(&lsp::Uri, &Diagnostic, &App) -> bool + Clone,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        anyhow::ensure!(self.mode.is_local(), "called update_diagnostics on remote");
        let updates = lsp_diagnostics
            .into_iter()
            .filter_map(|update| {
                let abs_path = update.diagnostics.uri.to_file_path().ok()?;
                Some(DocumentDiagnosticsUpdate {
                    diagnostics: self.lsp_to_document_diagnostics(
                        abs_path,
                        source_kind,
                        update.server_id,
                        update.diagnostics,
                        &update.disk_based_sources,
                        update.registration_id.clone(),
                    ),
                    result_id: update.result_id,
                    server_id: update.server_id,
                    disk_based_sources: update.disk_based_sources,
                    registration_id: update.registration_id,
                })
            })
            .collect();
        self.merge_diagnostic_entries(updates, merge, cx)?;
        Ok(())
    }

    fn lsp_to_document_diagnostics(
        &mut self,
        document_abs_path: PathBuf,
        source_kind: DiagnosticSourceKind,
        server_id: LanguageServerId,
        mut lsp_diagnostics: lsp::PublishDiagnosticsParams,
        disk_based_sources: &[String],
        registration_id: Option<SharedString>,
    ) -> DocumentDiagnostics {
        let mut diagnostics = Vec::default();
        let mut primary_diagnostic_group_ids = HashMap::default();
        let mut sources_by_group_id = HashMap::default();
        let mut supporting_diagnostics = HashMap::default();

        let adapter = self.language_server_adapter_for_id(server_id);

        // Ensure that primary diagnostics are always the most severe
        lsp_diagnostics
            .diagnostics
            .sort_by_key(|item| item.severity);

        for diagnostic in &lsp_diagnostics.diagnostics {
            let source = diagnostic.source.as_ref();
            let range = range_from_lsp(diagnostic.range);
            let is_supporting = diagnostic
                .related_information
                .as_ref()
                .is_some_and(|infos| {
                    infos.iter().any(|info| {
                        primary_diagnostic_group_ids.contains_key(&(
                            source,
                            diagnostic.code.clone(),
                            range_from_lsp(info.location.range),
                        ))
                    })
                });

            let is_unnecessary = diagnostic
                .tags
                .as_ref()
                .is_some_and(|tags| tags.contains(&DiagnosticTag::UNNECESSARY));

            let underline = self
                .language_server_adapter_for_id(server_id)
                .is_none_or(|adapter| adapter.underline_diagnostic(diagnostic));

            if is_supporting {
                supporting_diagnostics.insert(
                    (source, diagnostic.code.clone(), range),
                    (
                        diagnostic.severity,
                        is_unnecessary,
                        related_information_from_lsp(diagnostic, &lsp_diagnostics.uri),
                    ),
                );
            } else {
                let group_id = post_inc(&mut self.as_local_mut().unwrap().next_diagnostic_group_id);
                let is_disk_based =
                    source.is_some_and(|source| disk_based_sources.contains(source));

                sources_by_group_id.insert(group_id, source);
                primary_diagnostic_group_ids
                    .insert((source, diagnostic.code.clone(), range.clone()), group_id);

                let message = match &diagnostic.message {
                    lsp::DiagnosticMessage::String(message) => {
                        DiagnosticMessage::plain_with_adapter_markdown(
                            message.trim(),
                            adapter
                                .as_ref()
                                .and_then(|adapter| adapter.diagnostic_message_to_markdown(message))
                                .map(SharedString::from),
                        )
                    }
                    lsp::DiagnosticMessage::MarkupContent(markup) => {
                        DiagnosticMessage::from_lsp_markup(markup)
                    }
                };
                diagnostics.push(DiagnosticEntry {
                    range,
                    related_information: related_information_from_lsp(
                        diagnostic,
                        &lsp_diagnostics.uri,
                    ),
                    diagnostic: Diagnostic {
                        source: diagnostic.source.clone(),
                        source_kind,
                        code: diagnostic.code.clone(),
                        code_description: diagnostic
                            .code_description
                            .as_ref()
                            .and_then(|d| d.href.clone()),
                        severity: diagnostic.severity.unwrap_or(DiagnosticSeverity::ERROR),
                        message,
                        group_id,
                        is_primary: true,
                        is_disk_based,
                        is_unnecessary,
                        underline,
                        data: diagnostic.data.clone(),
                        registration_id: registration_id.clone(),
                    },
                });
                if let Some(infos) = &diagnostic.related_information {
                    for info in infos {
                        if info.location.uri == lsp_diagnostics.uri && !info.message.is_empty() {
                            let range = range_from_lsp(info.location.range);
                            diagnostics.push(DiagnosticEntry {
                                range,
                                related_information: None,
                                diagnostic: Diagnostic {
                                    source: diagnostic.source.clone(),
                                    source_kind,
                                    code: diagnostic.code.clone(),
                                    code_description: diagnostic
                                        .code_description
                                        .as_ref()
                                        .and_then(|d| d.href.clone()),
                                    severity: DiagnosticSeverity::INFORMATION,
                                    message: DiagnosticMessage::plain_with_adapter_markdown(
                                        info.message.trim(),
                                        adapter
                                            .as_ref()
                                            .and_then(|adapter| {
                                                adapter
                                                    .diagnostic_message_to_markdown(&info.message)
                                            })
                                            .map(SharedString::from),
                                    ),
                                    group_id,
                                    is_primary: false,
                                    is_disk_based,
                                    is_unnecessary: false,
                                    underline,
                                    data: diagnostic.data.clone(),
                                    registration_id: registration_id.clone(),
                                },
                            });
                        }
                    }
                }
            }
        }

        for entry in &mut diagnostics {
            if !entry.diagnostic.is_primary {
                let source = *sources_by_group_id.get(&entry.diagnostic.group_id).unwrap();
                if let Some((severity, is_unnecessary, related_information)) =
                    supporting_diagnostics.get(&(
                        source,
                        entry.diagnostic.code.clone(),
                        entry.range.clone(),
                    ))
                {
                    if let Some(severity) = severity {
                        entry.diagnostic.severity = *severity;
                    }
                    entry.diagnostic.is_unnecessary = *is_unnecessary;
                    entry.related_information = related_information.clone();
                }
            }
        }

        DocumentDiagnostics {
            diagnostics,
            document_abs_path,
            version: lsp_diagnostics.version,
        }
    }

    fn insert_newly_running_language_server(
        &mut self,
        adapter: Arc<CachedLspAdapter>,
        language_server: Arc<LanguageServer>,
        server_id: LanguageServerId,
        key: LanguageServerSeed,
        language_name: LanguageName,
        workspace_folders: Arc<Mutex<BTreeSet<Uri>>>,
        cx: &mut Context<Self>,
    ) {
        let Some(local) = self.as_local_mut() else {
            return;
        };
        // If the language server for this key doesn't match the server id, don't store the
        // server. Which will cause it to be dropped, killing the process
        if local
            .language_server_ids
            .get(&key)
            .map(|state| state.id != server_id)
            .unwrap_or(false)
        {
            return;
        }

        // Update language_servers collection with Running variant of LanguageServerState
        // indicating that the server is up and running and ready
        let workspace_folders = workspace_folders.lock().clone();
        language_server.set_workspace_folders(workspace_folders);
        let server_capabilities = language_server.capabilities();
        local
            .initial_server_capabilities
            .insert(server_id, server_capabilities.clone());

        let workspace_diagnostics_refresh_tasks = server_capabilities
            .diagnostic_provider
            .clone()
            .and_then(|provider| {
                let workspace_refresher =
                    lsp_workspace_diagnostics_refresh(None, provider, language_server.clone(), cx)?;

                Some((None, workspace_refresher))
            })
            .into_iter()
            .collect();
        local.language_servers.insert(
            server_id,
            LanguageServerState::Running {
                workspace_diagnostics_refresh_tasks,
                adapter: adapter.clone(),
                server: language_server.clone(),
                simulate_disk_based_diagnostics_completion: None,
            },
        );
        local.update_binary_status(adapter.name(), BinaryStatus::None);
        if let Some(file_ops_caps) = language_server
            .capabilities()
            .workspace
            .as_ref()
            .and_then(|ws| ws.file_operations.as_ref())
        {
            let did_rename_caps = file_ops_caps.did_rename.as_ref();
            let will_rename_caps = file_ops_caps.will_rename.as_ref();
            if did_rename_caps.or(will_rename_caps).is_some() {
                let watcher = RenamePathsWatchedForServer::default()
                    .with_did_rename_patterns(did_rename_caps)
                    .with_will_rename_patterns(will_rename_caps);
                local
                    .language_server_paths_watched_for_rename
                    .insert(server_id, watcher);
            }
        }

        self.language_server_statuses.insert(
            server_id,
            LanguageServerStatus {
                name: language_server.name(),
                language_name: Some(language_name.clone()),
                server_version: language_server.version(),
                server_readable_version: language_server.readable_version(),
                pending_work: Default::default(),
                has_pending_diagnostic_updates: false,
                progress_tokens: Default::default(),
                worktree: Some(key.worktree_id),
                binary: Some(language_server.binary().clone()),
                configuration: Some(language_server.configuration().clone()),
                workspace_folders: language_server.workspace_folders(),
                process_id: language_server.process_id(),
            },
        );

        cx.emit(LspStoreEvent::LanguageServerAdded(
            server_id,
            language_server.name(),
            Some(key.worktree_id),
        ));

        if let Some((downstream_client, project_id)) = self.downstream_client.as_ref()
            && let Some(capabilities) = self
                .serialize_synced_server_capabilities(&language_server)
                .log_err()
        {
            downstream_client
                .send(proto::StartLanguageServer {
                    project_id: *project_id,
                    server: Some(proto::LanguageServer {
                        id: server_id.to_proto(),
                        name: language_server.name().to_string(),
                        worktree_id: Some(key.worktree_id.to_proto()),
                        language_name: Some(language_name.to_proto()),
                    }),
                    capabilities,
                })
                .log_err();
        }
        self.lsp_server_capabilities
            .insert(server_id, server_capabilities);

        // Tell the language server about every open buffer in the worktree that matches the language.
        // Also check for buffers in worktrees that reused this server
        let mut worktrees_using_server = vec![key.worktree_id];
        if let Some(local) = self.as_local() {
            // Find all worktrees that have this server in their language server tree
            for (worktree_id, servers) in &local.lsp_tree.instances {
                if *worktree_id != key.worktree_id {
                    for server_map in servers.roots.values() {
                        if server_map
                            .values()
                            .any(|(node, _)| node.id() == Some(server_id))
                        {
                            worktrees_using_server.push(*worktree_id);
                        }
                    }
                }
            }
        }

        let mut buffer_paths_registered = Vec::new();
        self.buffer_store.clone().update(cx, |buffer_store, cx| {
            let mut lsp_adapters = HashMap::default();
            for buffer_handle in buffer_store.buffers() {
                let buffer = buffer_handle.read(cx);
                let file = match File::from_dyn(buffer.file()) {
                    Some(file) => file,
                    None => continue,
                };
                let language = match buffer.language() {
                    Some(language) => language,
                    None => continue,
                };
                if LocalLspStore::language_server_line_length_limit_exceeded(buffer, cx).is_some() {
                    continue;
                }

                if !worktrees_using_server.contains(&file.worktree.read(cx).id())
                    || !lsp_adapters
                        .entry(language.name())
                        .or_insert_with(|| self.languages.lsp_adapters(&language.name()))
                        .iter()
                        .any(|a| a.name == key.name)
                {
                    continue;
                }
                // didOpen
                let file = match file.as_local() {
                    Some(file) => file,
                    None => continue,
                };

                let local = self.as_local_mut().unwrap();

                let buffer_id = buffer.remote_id();
                if local.registered_buffers.contains_key(&buffer_id) {
                    let abs_path = file.abs_path(cx);
                    let uri = match lsp::Uri::from_file_path(&abs_path) {
                        Ok(uri) => uri,
                        Err(()) => {
                            log::error!("failed to convert path to URI: {:?}", abs_path);
                            continue;
                        }
                    };

                    let versions = local
                        .buffer_snapshots
                        .entry(buffer_id)
                        .or_default()
                        .entry(server_id)
                        .and_modify(|_| {
                            assert!(
                            false,
                            "There should not be an existing snapshot for a newly inserted buffer"
                        )
                        })
                        .or_insert_with(|| {
                            vec![LspBufferSnapshot {
                                version: 0,
                                snapshot: buffer.text_snapshot(),
                            }]
                        });

                    let snapshot = versions.last().unwrap();
                    let version = snapshot.version;
                    let initial_snapshot = &snapshot.snapshot;
                    language_server.register_buffer(
                        uri,
                        adapter.language_id(&language.name()),
                        version,
                        initial_snapshot.text_with_line_endings(),
                    );
                    buffer_paths_registered.push((buffer_id, abs_path));
                    local
                        .buffers_opened_in_servers
                        .entry(buffer_id)
                        .or_default()
                        .insert(server_id);
                }
                buffer_handle.update(cx, |buffer, cx| {
                    buffer.set_completion_triggers(
                        server_id,
                        language_server
                            .capabilities()
                            .completion_provider
                            .as_ref()
                            .and_then(|provider| {
                                provider
                                    .trigger_characters
                                    .as_ref()
                                    .map(|characters| characters.iter().cloned().collect())
                            })
                            .unwrap_or_default(),
                        cx,
                    )
                });
            }
        });

        for (buffer_id, abs_path) in buffer_paths_registered {
            cx.emit(LspStoreEvent::LanguageServerUpdate {
                language_server_id: server_id,
                name: Some(adapter.name()),
                message: proto::update_language_server::Variant::RegisteredForBuffer(
                    proto::RegisteredForBuffer {
                        buffer_abs_path: abs_path.to_string_lossy().into_owned(),
                        buffer_id: buffer_id.to_proto(),
                    },
                ),
            });
        }

        cx.notify();
    }

    pub fn language_servers_running_disk_based_diagnostics(
        &self,
    ) -> impl Iterator<Item = LanguageServerId> + '_ {
        self.language_server_statuses
            .iter()
            .filter_map(|(id, status)| {
                if status.has_pending_diagnostic_updates {
                    Some(*id)
                } else {
                    None
                }
            })
    }

    pub(crate) fn cancel_language_server_work_for_buffers(
        &mut self,
        buffers: impl IntoIterator<Item = Entity<Buffer>>,
        cx: &mut Context<Self>,
    ) {
        if let Some((client, project_id)) = self.upstream_client() {
            let request = client.request(proto::CancelLanguageServerWork {
                project_id,
                work: Some(proto::cancel_language_server_work::Work::Buffers(
                    proto::cancel_language_server_work::Buffers {
                        buffer_ids: buffers
                            .into_iter()
                            .map(|b| b.read(cx).remote_id().to_proto())
                            .collect(),
                    },
                )),
            });
            cx.background_spawn(request).detach_and_log_err(cx);
        } else if let Some(local) = self.as_local() {
            let servers = buffers
                .into_iter()
                .flat_map(|buffer| {
                    buffer.update(cx, |buffer, cx| {
                        local.language_server_ids_for_buffer(buffer, cx).into_iter()
                    })
                })
                .collect::<HashSet<_>>();
            for server_id in servers {
                self.cancel_language_server_work(server_id, None, cx);
            }
        }
    }

    pub(crate) fn cancel_language_server_work(
        &mut self,
        server_id: LanguageServerId,
        token_to_cancel: Option<ProgressToken>,
        cx: &mut Context<Self>,
    ) {
        if let Some(local) = self.as_local() {
            let status = self.language_server_statuses.get(&server_id);
            let server = local.language_servers.get(&server_id);
            if let Some((LanguageServerState::Running { server, .. }, status)) = server.zip(status)
            {
                for (token, progress) in &status.pending_work {
                    if let Some(token_to_cancel) = token_to_cancel.as_ref()
                        && token != token_to_cancel
                    {
                        continue;
                    }
                    if progress.is_cancellable {
                        server
                            .notify::<lsp::notification::WorkDoneProgressCancel>(
                                WorkDoneProgressCancelParams {
                                    token: token.to_lsp(),
                                },
                            )
                            .ok();
                    }
                }
            }
        } else if let Some((client, project_id)) = self.upstream_client() {
            let request = client.request(proto::CancelLanguageServerWork {
                project_id,
                work: Some(
                    proto::cancel_language_server_work::Work::LanguageServerWork(
                        proto::cancel_language_server_work::LanguageServerWork {
                            language_server_id: server_id.to_proto(),
                            token: token_to_cancel.map(|token| token.to_proto()),
                        },
                    ),
                ),
            });
            cx.background_spawn(request).detach_and_log_err(cx);
        }
    }

    fn register_supplementary_language_server(
        &mut self,
        id: LanguageServerId,
        name: LanguageServerName,
        server: Arc<LanguageServer>,
        cx: &mut Context<Self>,
    ) {
        if let Some(local) = self.as_local_mut() {
            local
                .initial_server_capabilities
                .insert(id, server.capabilities());
            local
                .supplementary_language_servers
                .insert(id, (name.clone(), server));
            cx.emit(LspStoreEvent::SupplementaryLanguageServerAdded(id, name));
        }
    }

    #[cfg(feature = "test-support")]
    pub fn register_supplementary_language_server_for_test(
        &mut self,
        id: LanguageServerId,
        name: LanguageServerName,
        server: Arc<LanguageServer>,
        cx: &mut Context<Self>,
    ) {
        self.register_supplementary_language_server(id, name, server, cx);
    }

    fn unregister_supplementary_language_server(
        &mut self,
        id: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        if let Some(local) = self.as_local_mut() {
            local.supplementary_language_servers.remove(&id);
            local.initial_server_capabilities.remove(&id);
            cx.emit(LspStoreEvent::SupplementaryLanguageServerRemoved(id));
        }
    }

    #[cfg(feature = "test-support")]
    pub fn unregister_supplementary_language_server_for_test(
        &mut self,
        id: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        self.unregister_supplementary_language_server(id, cx);
    }

    pub fn language_server_adapter_for_id(
        &self,
        id: LanguageServerId,
    ) -> Option<Arc<CachedLspAdapter>> {
        if let Some(local) = self.as_local()
            && let Some(LanguageServerState::Running { adapter, .. }) =
                local.language_servers.get(&id)
        {
            return Some(adapter.clone());
        }
        // In remote (SSH/collab) mode there are no local `language_servers`, but
        // `language_server_statuses` is kept in sync with the upstream and carries each
        // server's registered name, which is enough to look the adapter up in the registry.
        let name = &self.language_server_statuses.get(&id)?.name;
        self.languages.adapter_for_name(name)
    }

    pub(super) fn update_local_worktree_language_servers(
        &mut self,
        worktree_handle: &Entity<Worktree>,
        changes: &[(Arc<RelPath>, ProjectEntryId, PathChange)],
        cx: &mut Context<Self>,
    ) {
        if changes.is_empty() {
            return;
        }

        let Some(local) = self.as_local_mut() else {
            return;
        };

        local.prettier_store.update(cx, |prettier_store, cx| {
            prettier_store.update_prettier_settings(worktree_handle, changes, cx)
        });

        let worktree_id = worktree_handle.read(cx).id();
        let mut language_server_ids = local
            .language_server_ids
            .iter()
            .filter_map(|(seed, v)| seed.worktree_id.eq(&worktree_id).then(|| v.id))
            .collect::<Vec<_>>();
        language_server_ids.sort_unstable();
        language_server_ids.dedup();

        // let abs_path = worktree_handle.read(cx).abs_path();
        for server_id in &language_server_ids {
            if let Some(LanguageServerState::Running { server, .. }) =
                local.language_servers.get(server_id)
                && let Some(watched_paths) = local
                    .language_server_watched_paths
                    .get_mut(server_id)
                    .and_then(|paths| paths.worktree_paths.get_mut(&worktree_id))
            {
                let params = lsp::DidChangeWatchedFilesParams {
                    changes: changes
                        .iter()
                        .filter_map(|(path, _, change)| {
                            let typ = match change {
                                PathChange::Loaded => return None,
                                PathChange::Added => lsp::FileChangeType::CREATED,
                                PathChange::Removed => lsp::FileChangeType::DELETED,
                                PathChange::Updated => lsp::FileChangeType::CHANGED,
                                PathChange::AddedOrUpdated => lsp::FileChangeType::CHANGED,
                            };
                            if !watched_paths.is_match(path.as_std_path()) {
                                return None;
                            }
                            let uri = lsp::Uri::from_file_path(
                                worktree_handle.read(cx).absolutize(&path),
                            )
                            .ok()?;
                            Some(lsp::FileEvent { uri, typ })
                        })
                        .collect(),
                };
                if !params.changes.is_empty() {
                    server
                        .notify::<lsp::notification::DidChangeWatchedFiles>(params)
                        .ok();
                }
            }
        }
        for (path, _, _) in changes {
            if let Some(file_name) = path.file_name()
                && local.watched_manifest_filenames.contains(file_name)
            {
                self.request_workspace_config_refresh();
                break;
            }
        }
    }

    pub fn wait_for_remote_buffer(
        &mut self,
        id: BufferId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Buffer>>> {
        self.buffer_store.update(cx, |buffer_store, cx| {
            buffer_store.wait_for_remote_buffer(id, cx)
        })
    }

    fn serialize_symbol(symbol: &Symbol) -> proto::Symbol {
        let mut result = proto::Symbol {
            language_server_name: symbol.language_server_name.0.to_string(),
            source_worktree_id: symbol.source_worktree_id.to_proto(),
            language_server_id: symbol.source_language_server_id.to_proto(),
            name: symbol.name.clone(),
            kind: symbol.kind.to_proto(),
            start: Some(proto::PointUtf16 {
                row: symbol.range.start.0.row,
                column: symbol.range.start.0.column,
            }),
            end: Some(proto::PointUtf16 {
                row: symbol.range.end.0.row,
                column: symbol.range.end.0.column,
            }),
            worktree_id: Default::default(),
            path: Default::default(),
            signature: Default::default(),
            container_name: symbol.container_name.clone(),
        };
        match &symbol.path {
            SymbolLocation::InProject(path) => {
                result.worktree_id = path.worktree_id.to_proto();
                result.path = path.path.as_unix_str().to_owned();
            }
            SymbolLocation::OutsideProject {
                abs_path,
                signature,
            } => {
                result.path = abs_path.to_string_lossy().into_owned();
                result.signature = signature.to_vec();
            }
        }
        result
    }

    fn deserialize_symbol(serialized_symbol: proto::Symbol) -> Result<CoreSymbol> {
        let source_worktree_id = WorktreeId::from_proto(serialized_symbol.source_worktree_id);
        let worktree_id = WorktreeId::from_proto(serialized_symbol.worktree_id);
        let kind = language::SymbolKind::from_proto(serialized_symbol.kind);

        let path = if serialized_symbol.signature.is_empty() {
            SymbolLocation::InProject(ProjectPath {
                worktree_id,
                path: RelPath::from_unix_str(&serialized_symbol.path)
                    .context("invalid symbol path")?
                    .into(),
            })
        } else {
            SymbolLocation::OutsideProject {
                abs_path: Path::new(&serialized_symbol.path).into(),
                signature: serialized_symbol
                    .signature
                    .try_into()
                    .map_err(|_| anyhow!("invalid signature"))?,
            }
        };

        let start = serialized_symbol.start.context("invalid start")?;
        let end = serialized_symbol.end.context("invalid end")?;
        Ok(CoreSymbol {
            language_server_name: LanguageServerName(serialized_symbol.language_server_name.into()),
            source_worktree_id,
            source_language_server_id: LanguageServerId::from_proto(
                serialized_symbol.language_server_id,
            ),
            path,
            name: serialized_symbol.name,
            range: Unclipped(PointUtf16::new(start.row, start.column))
                ..Unclipped(PointUtf16::new(end.row, end.column)),
            kind,
            container_name: serialized_symbol.container_name,
        })
    }

    pub(crate) fn serialize_completion(completion: &CoreCompletion) -> proto::Completion {
        let mut serialized_completion = proto::Completion {
            old_replace_start: Some(serialize_anchor(&completion.replace_range.start)),
            old_replace_end: Some(serialize_anchor(&completion.replace_range.end)),
            new_text: completion.new_text.clone(),
            ..proto::Completion::default()
        };
        match &completion.source {
            CompletionSource::Lsp {
                insert_range,
                server_id,
                lsp_completion,
                lsp_defaults,
                resolved,
            } => {
                let (old_insert_start, old_insert_end) = insert_range
                    .as_ref()
                    .map(|range| (serialize_anchor(&range.start), serialize_anchor(&range.end)))
                    .unzip();

                serialized_completion.old_insert_start = old_insert_start;
                serialized_completion.old_insert_end = old_insert_end;
                serialized_completion.source = proto::completion::Source::Lsp as i32;
                serialized_completion.server_id = server_id.0 as u64;
                serialized_completion.lsp_completion = serde_json::to_vec(lsp_completion).unwrap();
                serialized_completion.lsp_defaults = lsp_defaults
                    .as_deref()
                    .map(|lsp_defaults| serde_json::to_vec(lsp_defaults).unwrap());
                serialized_completion.resolved = *resolved;
            }
            CompletionSource::BufferWord {
                word_range,
                resolved,
            } => {
                serialized_completion.source = proto::completion::Source::BufferWord as i32;
                serialized_completion.buffer_word_start = Some(serialize_anchor(&word_range.start));
                serialized_completion.buffer_word_end = Some(serialize_anchor(&word_range.end));
                serialized_completion.resolved = *resolved;
            }
            CompletionSource::Custom => {
                serialized_completion.source = proto::completion::Source::Custom as i32;
                serialized_completion.resolved = true;
            }
            CompletionSource::Dap { sort_text } => {
                serialized_completion.source = proto::completion::Source::Dap as i32;
                serialized_completion.sort_text = Some(sort_text.clone());
            }
        }

        serialized_completion
    }

    pub(crate) fn deserialize_completion(completion: proto::Completion) -> Result<CoreCompletion> {
        let old_replace_start = completion
            .old_replace_start
            .and_then(deserialize_anchor)
            .context("invalid old start")?;
        let old_replace_end = completion
            .old_replace_end
            .and_then(deserialize_anchor)
            .context("invalid old end")?;
        let insert_range = {
            match completion.old_insert_start.zip(completion.old_insert_end) {
                Some((start, end)) => {
                    let start = deserialize_anchor(start).context("invalid insert old start")?;
                    let end = deserialize_anchor(end).context("invalid insert old end")?;
                    Some(start..end)
                }
                None => None,
            }
        };
        Ok(CoreCompletion {
            replace_range: old_replace_start..old_replace_end,
            new_text: completion.new_text,
            source: match proto::completion::Source::try_from(completion.source).ok() {
                Some(proto::completion::Source::Custom) => CompletionSource::Custom,
                Some(proto::completion::Source::Lsp) => CompletionSource::Lsp {
                    insert_range,
                    server_id: LanguageServerId::from_proto(completion.server_id),
                    lsp_completion: serde_json::from_slice(&completion.lsp_completion)?,
                    lsp_defaults: completion
                        .lsp_defaults
                        .as_deref()
                        .map(serde_json::from_slice)
                        .transpose()?,
                    resolved: completion.resolved,
                },
                Some(proto::completion::Source::BufferWord) => {
                    let word_range = completion
                        .buffer_word_start
                        .and_then(deserialize_anchor)
                        .context("invalid buffer word start")?
                        ..completion
                            .buffer_word_end
                            .and_then(deserialize_anchor)
                            .context("invalid buffer word end")?;
                    CompletionSource::BufferWord {
                        word_range,
                        resolved: completion.resolved,
                    }
                }
                Some(proto::completion::Source::Dap) => CompletionSource::Dap {
                    sort_text: completion
                        .sort_text
                        .context("expected sort text to exist")?,
                },
                _ => anyhow::bail!("Unexpected completion source {}", completion.source),
            },
        })
    }

    pub(crate) fn serialize_code_action(action: &CodeAction) -> proto::CodeAction {
        let (kind, lsp_action) = match &action.lsp_action {
            LspAction::Action(code_action) => (
                proto::code_action::Kind::Action as i32,
                serde_json::to_vec(code_action).unwrap(),
            ),
            LspAction::Command(command) => (
                proto::code_action::Kind::Command as i32,
                serde_json::to_vec(command).unwrap(),
            ),
            LspAction::CodeLens(code_lens) => (
                proto::code_action::Kind::CodeLens as i32,
                serde_json::to_vec(code_lens).unwrap(),
            ),
        };

        proto::CodeAction {
            server_id: action.server_id.0 as u64,
            start: Some(serialize_anchor(&action.range.start)),
            end: Some(serialize_anchor(&action.range.end)),
            lsp_action,
            kind,
            resolved: action.resolved,
        }
    }

    pub(crate) fn deserialize_code_action(action: proto::CodeAction) -> Result<CodeAction> {
        let start = action
            .start
            .and_then(deserialize_anchor)
            .context("invalid start")?;
        let end = action
            .end
            .and_then(deserialize_anchor)
            .context("invalid end")?;
        let lsp_action = match proto::code_action::Kind::try_from(action.kind).ok() {
            Some(proto::code_action::Kind::Action) => {
                LspAction::Action(serde_json::from_slice(&action.lsp_action)?)
            }
            Some(proto::code_action::Kind::Command) => {
                LspAction::Command(serde_json::from_slice(&action.lsp_action)?)
            }
            Some(proto::code_action::Kind::CodeLens) => {
                LspAction::CodeLens(serde_json::from_slice(&action.lsp_action)?)
            }
            None => anyhow::bail!("Unknown action kind {}", action.kind),
        };
        Ok(CodeAction {
            server_id: LanguageServerId(action.server_id as usize),
            range: start..end,
            resolved: action.resolved,
            lsp_action,
        })
    }

    fn update_last_formatting_failure(&mut self, error: Option<&anyhow::Error>) {
        match error {
            None => self.last_formatting_failure = None,
            Some(error) => {
                let error_string = format!("{error:#}");
                log::error!("Formatting failed: {error_string}");
                self.last_formatting_failure
                    .replace(error_string.lines().join(" "));
            }
        }
    }

    fn cleanup_lsp_data(&mut self, for_server: LanguageServerId) {
        self.lsp_server_capabilities.remove(&for_server);
        self.lsp_server_initial_capabilities.remove(&for_server);
        self.lsp_server_text_document_registrations
            .remove(&for_server);
        self.semantic_token_config.remove_server_data(for_server);
        for lsp_data in self.lsp_data.values_mut() {
            lsp_data.remove_server_data(for_server);
        }
        if let Some(local) = self.as_local_mut() {
            local.buffer_pull_diagnostics_result_ids.remove(&for_server);
            local
                .workspace_pull_diagnostics_result_ids
                .remove(&for_server);
            for buffer_servers in local.buffers_opened_in_servers.values_mut() {
                buffer_servers.remove(&for_server);
            }
        }
    }

    fn cleanup_buffer_lsp_data(&mut self, buffer_id: BufferId) {
        self.lsp_data.remove(&buffer_id);
        self.buffer_reload_tasks.remove(&buffer_id);
    }

    pub fn result_id_for_buffer_pull(
        &self,
        server_id: LanguageServerId,
        buffer_id: BufferId,
        registration_id: &Option<SharedString>,
        cx: &App,
    ) -> Option<SharedString> {
        let abs_path = self
            .buffer_store
            .read(cx)
            .get(buffer_id)
            .and_then(|b| File::from_dyn(b.read(cx).file()))
            .map(|f| f.abs_path(cx))?;
        self.as_local()?
            .buffer_pull_diagnostics_result_ids
            .get(&server_id)?
            .get(registration_id)?
            .get(&abs_path)?
            .clone()
    }

    /// Gets all result_ids for a workspace diagnostics pull request.
    /// First, it tries to find buffer's result_id retrieved via the diagnostics pull; if it fails, it falls back to the workspace disagnostics pull result_id.
    /// The latter is supposed to be of lower priority as we keep on pulling diagnostics for open buffers eagerly.
    fn set_workspace_refresh_token(
        &mut self,
        server_id: LanguageServerId,
        registration_id: &Option<String>,
        token: Option<String>,
    ) {
        if let Some(workspace_diagnostics) = self
            .as_local_mut()
            .and_then(|local| local.language_servers.get_mut(&server_id))
            .and_then(|state| match state {
                LanguageServerState::Running {
                    workspace_diagnostics_refresh_tasks,
                    ..
                } => workspace_diagnostics_refresh_tasks.get_mut(registration_id),
                _ => None,
            })
        {
            workspace_diagnostics.current_request_token = token;
        }
    }

    pub fn result_ids_for_workspace_refresh(
        &self,
        server_id: LanguageServerId,
        registration_id: &Option<SharedString>,
    ) -> HashMap<PathBuf, SharedString> {
        let Some(local) = self.as_local() else {
            return HashMap::default();
        };
        local
            .workspace_pull_diagnostics_result_ids
            .get(&server_id)
            .into_iter()
            .filter_map(|diagnostics| diagnostics.get(registration_id))
            .flatten()
            .filter_map(|(abs_path, result_id)| {
                let result_id = local
                    .buffer_pull_diagnostics_result_ids
                    .get(&server_id)
                    .and_then(|buffer_ids_result_ids| {
                        buffer_ids_result_ids.get(registration_id)?.get(abs_path)
                    })
                    .cloned()
                    .flatten()
                    .or_else(|| result_id.clone())?;
                Some((abs_path.clone(), result_id))
            })
            .collect()
    }

    pub fn pull_workspace_diagnostics(&mut self, server_id: LanguageServerId) {
        if let Some(LanguageServerState::Running {
            workspace_diagnostics_refresh_tasks,
            ..
        }) = self
            .as_local_mut()
            .and_then(|local| local.language_servers.get_mut(&server_id))
        {
            for diagnostics in workspace_diagnostics_refresh_tasks.values_mut() {
                diagnostics.refresh_tx.try_send(None).ok();
            }
        }
    }

    /// Triggers a workspace diagnostics pull on all running language servers
    /// and returns a [`Task`] that resolves once the requests have completed.
    ///
    /// This reuses the same background refresh loops as
    /// [`Self::pull_workspace_diagnostics`], but provides a completion signal
    /// so callers can wait for fresh diagnostics before reading them.
    pub fn pull_workspace_diagnostics_once(&mut self, cx: &mut Context<Self>) -> Task<bool> {
        let Some(local) = self.as_local_mut() else {
            return Task::ready(true);
        };

        let mut receivers = Vec::new();
        for state in local.language_servers.values_mut() {
            let LanguageServerState::Running {
                workspace_diagnostics_refresh_tasks,
                ..
            } = state
            else {
                continue;
            };
            for task in workspace_diagnostics_refresh_tasks.values_mut() {
                let (tx, rx) = oneshot::channel();
                task.refresh_tx.try_send(Some(tx)).ok();
                receivers.push(rx);
            }
        }

        cx.background_spawn(async {
            FuturesUnordered::from_iter(receivers)
                .all(async |result| result.unwrap_or(false))
                .await
        })
    }

    /// Refreshes `textDocument/diagnostic` for all open buffers associated with the given server.
    /// This is called in response to `workspace/diagnostic/refresh` to comply with the LSP spec,
    /// which requires refreshing both workspace and document diagnostics.
    pub fn pull_document_diagnostics_for_server(
        &mut self,
        server_id: LanguageServerId,
        source_buffer_id: Option<BufferId>,
        cx: &mut Context<Self>,
    ) -> Shared<Task<()>> {
        let Some(local) = self.as_local_mut() else {
            return Task::ready(()).shared();
        };
        let mut buffers_to_refresh = HashSet::default();
        for (buffer_id, server_ids) in &local.buffers_opened_in_servers {
            if server_ids.contains(&server_id) && Some(buffer_id) != source_buffer_id.as_ref() {
                buffers_to_refresh.insert(*buffer_id);
            }
        }

        self.refresh_background_diagnostics_for_buffers(buffers_to_refresh, cx)
    }

    pub fn pull_document_diagnostics_for_buffer_edit(
        &mut self,
        buffer_id: BufferId,
        cx: &mut Context<Self>,
    ) {
        let Some(buffer) = self.buffer_store.read(cx).get(buffer_id) else {
            return;
        };
        let Some(language_servers) = self
            .language_server_ids_for_opened_buffer(buffer_id)
            .cloned()
        else {
            return;
        };
        for server_id in language_servers {
            let inter_file_dependencies = self.text_document_capability_matches_for_server(
                &buffer,
                server_id,
                "textDocument/diagnostic",
                |capabilities| {
                    capabilities
                        .server_capabilities
                        .diagnostic_provider
                        .as_ref()
                        .is_some_and(diagnostics_inter_file_dependencies)
                },
                cx,
            );
            if inter_file_dependencies {
                let _ = self.pull_document_diagnostics_for_server(server_id, Some(buffer_id), cx);
            }
        }
    }

    fn apply_workspace_diagnostic_report(
        &mut self,
        server_id: LanguageServerId,
        report: lsp::WorkspaceDiagnosticReportResult,
        registration_id: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let mut workspace_diagnostics =
            GetDocumentDiagnostics::deserialize_workspace_diagnostics_report(
                report,
                server_id,
                registration_id,
            );
        workspace_diagnostics.retain(|d| match &d.diagnostics {
            LspPullDiagnostics::Response {
                server_id,
                registration_id,
                ..
            } => self.diagnostic_registration_exists(*server_id, registration_id),
            LspPullDiagnostics::Default => false,
        });
        let mut unchanged_buffers = HashMap::default();
        let workspace_diagnostics_updates = workspace_diagnostics
            .into_iter()
            .filter_map(
                |workspace_diagnostics| match workspace_diagnostics.diagnostics {
                    LspPullDiagnostics::Response {
                        server_id,
                        uri,
                        diagnostics,
                        registration_id,
                    } => Some((
                        server_id,
                        uri,
                        diagnostics,
                        workspace_diagnostics.version,
                        registration_id,
                    )),
                    LspPullDiagnostics::Default => None,
                },
            )
            .fold(
                HashMap::default(),
                |mut acc, (server_id, uri, diagnostics, version, new_registration_id)| {
                    let (result_id, diagnostics) = match diagnostics {
                        PulledDiagnostics::Unchanged { result_id } => {
                            unchanged_buffers
                                .entry(new_registration_id.clone())
                                .or_insert_with(HashSet::default)
                                .insert(uri.clone());
                            (Some(result_id), Vec::new())
                        }
                        PulledDiagnostics::Changed {
                            result_id,
                            diagnostics,
                        } => (result_id, diagnostics),
                    };
                    let disk_based_sources = Cow::Owned(
                        self.language_server_adapter_for_id(server_id)
                            .as_ref()
                            .map(|adapter| adapter.disk_based_diagnostic_sources.as_slice())
                            .unwrap_or(&[])
                            .to_vec(),
                    );

                    let Some(abs_path) = uri.to_file_path().ok() else {
                        return acc;
                    };
                    let Some((worktree, relative_path)) =
                        self.worktree_store.read(cx).find_worktree(abs_path.clone(), cx)
                    else {
                        log::warn!("skipping workspace diagnostics update, no worktree found for path {abs_path:?}");
                        return acc;
                    };
                    let worktree_id = worktree.read(cx).id();
                    let project_path = ProjectPath {
                        worktree_id,
                        path: relative_path,
                    };
                    if let Some(local_lsp_store) = self.as_local_mut() {
                        local_lsp_store.workspace_pull_diagnostics_result_ids.entry(server_id)
                            .or_default().entry(new_registration_id.clone()).or_default().insert(abs_path, result_id.clone());
                    }
                    // The LSP spec recommends that "diagnostics from a document pull should win over diagnostics from a workspace pull."
                    // Since we actively pull diagnostics for documents with open buffers, we ignore contents of workspace pulls for these documents.
                    if self.buffer_store.read(cx).get_by_path(&project_path).is_none() {
                        acc.entry(server_id)
                            .or_insert_with(HashMap::default)
                            .entry(new_registration_id.clone())
                            .or_insert_with(Vec::new)
                            .push(DocumentDiagnosticsUpdate {
                                server_id,
                                diagnostics: lsp::PublishDiagnosticsParams {
                                    uri,
                                    diagnostics,
                                    version,
                                },
                                result_id: result_id.map(SharedString::new),
                                disk_based_sources,
                                registration_id: new_registration_id,
                            });
                    }
                    acc
                },
            );

        for diagnostic_updates in workspace_diagnostics_updates.into_values() {
            for (registration_id, diagnostic_updates) in diagnostic_updates {
                self.merge_lsp_diagnostics(
                    DiagnosticSourceKind::Pulled,
                    diagnostic_updates,
                    |document_uri, old_diagnostic, _| match old_diagnostic.source_kind {
                        DiagnosticSourceKind::Pulled => {
                            old_diagnostic.registration_id != registration_id
                                || unchanged_buffers
                                    .get(&old_diagnostic.registration_id)
                                    .is_some_and(|unchanged_buffers| {
                                        unchanged_buffers.contains(&document_uri)
                                    })
                        }
                        DiagnosticSourceKind::Other | DiagnosticSourceKind::Pushed => true,
                    },
                    cx,
                )
                .log_err();
            }
        }
    }

    fn clear_unregistered_diagnostics(
        &mut self,
        server_id: LanguageServerId,
        cleared_registration_id: SharedString,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let mut affected_abs_paths: HashSet<PathBuf> = HashSet::default();

        self.buffer_store.update(cx, |buffer_store, cx| {
            for buffer_handle in buffer_store.buffers() {
                let buffer = buffer_handle.read(cx);
                let abs_path = File::from_dyn(buffer.file()).map(|f| f.abs_path(cx));
                let Some(abs_path) = abs_path else {
                    continue;
                };
                affected_abs_paths.insert(abs_path);
            }
        });

        let local = self.as_local().context("Expected LSP Store to be local")?;
        for (worktree_id, diagnostics_for_tree) in local.diagnostics.iter() {
            let Some(worktree) = self
                .worktree_store
                .read(cx)
                .worktree_for_id(*worktree_id, cx)
            else {
                continue;
            };

            for (rel_path, diagnostics_by_server_id) in diagnostics_for_tree.iter() {
                if let Ok(ix) = diagnostics_by_server_id.binary_search_by_key(&server_id, |e| e.0) {
                    let has_matching_registration =
                        diagnostics_by_server_id[ix].1.iter().any(|entry| {
                            entry.diagnostic.registration_id.as_ref()
                                == Some(&cleared_registration_id)
                        });
                    if has_matching_registration {
                        let abs_path = worktree.read(cx).absolutize(rel_path);
                        affected_abs_paths.insert(abs_path);
                    }
                }
            }
        }

        if affected_abs_paths.is_empty() {
            return Ok(());
        }

        // Send a fake diagnostic update which clears the state for the registration ID
        let clears: Vec<DocumentDiagnosticsUpdate<'static, DocumentDiagnostics>> =
            affected_abs_paths
                .into_iter()
                .map(|abs_path| DocumentDiagnosticsUpdate {
                    diagnostics: DocumentDiagnostics {
                        diagnostics: Vec::new(),
                        document_abs_path: abs_path,
                        version: None,
                    },
                    result_id: None,
                    registration_id: Some(cleared_registration_id.clone()),
                    server_id,
                    disk_based_sources: Cow::Borrowed(&[]),
                })
                .collect();

        let merge_registration_id = cleared_registration_id.clone();
        self.merge_diagnostic_entries(
            clears,
            move |_, diagnostic, _| {
                if diagnostic.source_kind == DiagnosticSourceKind::Pulled {
                    diagnostic.registration_id != Some(merge_registration_id.clone())
                } else {
                    true
                }
            },
            cx,
        )?;

        Ok(())
    }

    async fn deduplicate_range_based_lsp_requests<T>(
        lsp_store: &Entity<Self>,
        server_id: Option<LanguageServerId>,
        sender_id: proto::PeerId,
        lsp_request_id: LspRequestId,
        proto_request: &T::ProtoRequest,
        range: Range<Anchor>,
        cx: &mut AsyncApp,
    ) -> Result<()>
    where
        T: LspCommand,
        T::ProtoRequest: proto::LspRequestMessage,
    {
        let buffer_id = BufferId::new(proto_request.buffer_id())?;
        let version = deserialize_version(proto_request.buffer_version());
        let buffer = lsp_store.update(cx, |this, cx| {
            this.buffer_store.read(cx).get_existing(buffer_id)
        })?;
        buffer
            .update(cx, |buffer, _| buffer.wait_for_version(version))
            .await?;
        lsp_store.update(cx, |lsp_store, cx| {
            let buffer_snapshot = buffer.read(cx).snapshot();
            let lsp_data = lsp_store.latest_lsp_data(&buffer, cx);
            let chunks_queried_for = lsp_data
                .inlay_hints
                .applicable_chunks(&[range.to_point(&buffer_snapshot)])
                .collect::<Vec<_>>();
            match chunks_queried_for.as_slice() {
                &[chunk] => {
                    let key = LspKey {
                        request_type: TypeId::of::<T>(),
                        server_queried: server_id,
                        sender_id,
                    };
                    let previous_request = lsp_data
                        .chunk_lsp_requests
                        .entry(key)
                        .or_default()
                        .insert(chunk, lsp_request_id);
                    if let Some((previous_request, running_requests)) =
                        previous_request.zip(lsp_data.lsp_requests.get_mut(&key))
                    {
                        running_requests.remove(&previous_request);
                    }
                }
                _ambiguous_chunks => {
                    // Have not found a unique chunk for the query range — be lenient and let the query to be spawned,
                    // there, a buffer version-based check will be performed and outdated requests discarded.
                }
            }
            anyhow::Ok(())
        })?;

        Ok(())
    }

    async fn query_lsp_locally<T>(
        lsp_store: Entity<Self>,
        for_server_id: Option<LanguageServerId>,
        sender_id: proto::PeerId,
        lsp_request_id: LspRequestId,
        proto_request: T::ProtoRequest,
        position: Option<Anchor>,
        cx: &mut AsyncApp,
    ) -> Result<()>
    where
        T: LspCommand + Clone,
        T::ProtoRequest: proto::LspRequestMessage,
        <T::ProtoRequest as proto::RequestMessage>::Response:
            Into<<T::ProtoRequest as proto::LspRequestMessage>::Response>,
    {
        let (buffer_version, buffer) =
            Self::wait_for_buffer_version::<T>(&lsp_store, &proto_request, cx).await?;
        let request =
            T::from_proto(proto_request, lsp_store.clone(), buffer.clone(), cx.clone()).await?;
        let key = LspKey {
            request_type: TypeId::of::<T>(),
            server_queried: for_server_id,
            sender_id,
        };
        lsp_store.update(cx, |lsp_store, cx| {
            let request_task = match for_server_id {
                Some(server_id) => {
                    let server_task = lsp_store.request_lsp(
                        buffer.clone(),
                        LanguageServerToQuery::Other(server_id),
                        request.clone(),
                        cx,
                    );
                    cx.background_spawn(async move {
                        let mut responses = Vec::new();
                        match server_task.await {
                            Ok(response) => responses.push((server_id, response)),
                            // rust-analyzer likes to error with this when its still loading up
                            Err(e)
                                if !should_log_lsp_response_error(&e)
                                    || !should_log_lsp_request_failure(&format!("{e:#}")) => {}
                            Err(e) => log::error!(
                                "Error handling response for request {request:?}: {e:#}"
                            ),
                        }
                        responses
                    })
                }
                None => lsp_store.request_multiple_lsp_locally(&buffer, position, request, cx),
            };
            let lsp_data = lsp_store.latest_lsp_data(&buffer, cx);
            if T::ProtoRequest::stop_previous_requests() {
                if let Some(lsp_requests) = lsp_data.lsp_requests.get_mut(&key) {
                    lsp_requests.clear();
                }
            }
            lsp_data.lsp_requests.entry(key).or_default().insert(
                lsp_request_id,
                cx.spawn(async move |lsp_store, cx| {
                    let response = request_task.await;
                    lsp_store
                        .update(cx, |lsp_store, cx| {
                            if let Some((client, project_id)) = lsp_store.downstream_client.clone()
                            {
                                let response = response
                                    .into_iter()
                                    .map(|(server_id, response)| {
                                        (
                                            server_id.to_proto(),
                                            T::response_to_proto(
                                                response,
                                                lsp_store,
                                                sender_id,
                                                &buffer_version,
                                                cx,
                                            )
                                            .into(),
                                        )
                                    })
                                    .collect::<HashMap<_, _>>();
                                match client.send_lsp_response::<T::ProtoRequest>(
                                    project_id,
                                    sender_id,
                                    lsp_request_id,
                                    response,
                                ) {
                                    Ok(()) => {}
                                    Err(e) => {
                                        log::error!("Failed to send LSP response: {e:#}",)
                                    }
                                }
                            }
                        })
                        .ok();
                }),
            );
        });
        Ok(())
    }

    fn serve_lsp_query<T>(
        &mut self,
        server_id: Option<LanguageServerId>,
        sender_id: proto::PeerId,
        lsp_request_id: LspRequestId,
        buffer: &Entity<Buffer>,
        buffer_version: Global,
        fetch_task: Task<HashMap<LanguageServerId, T::Response>>,
        cx: &mut Context<Self>,
    ) where
        T: LspCommand + 'static,
        T::ProtoRequest: proto::LspRequestMessage,
        <T::ProtoRequest as proto::RequestMessage>::Response:
            Into<<T::ProtoRequest as proto::LspRequestMessage>::Response>,
    {
        let Some((client, project_id)) = self.downstream_client.clone() else {
            return;
        };
        let lsp_data = self.latest_lsp_data(buffer, cx);
        let key = LspKey {
            request_type: TypeId::of::<T>(),
            server_queried: server_id,
            sender_id,
        };
        if T::ProtoRequest::stop_previous_requests() {
            if let Some(lsp_requests) = lsp_data.lsp_requests.get_mut(&key) {
                lsp_requests.clear();
            }
        }
        lsp_data.lsp_requests.entry(key).or_default().insert(
            lsp_request_id,
            cx.spawn(async move |lsp_store, cx| {
                let by_server = fetch_task.await;
                lsp_store
                    .update(cx, |lsp_store, cx| {
                        let response = by_server
                            .into_iter()
                            .map(|(server_id, response)| {
                                (
                                    server_id.to_proto(),
                                    T::response_to_proto(
                                        response,
                                        lsp_store,
                                        sender_id,
                                        &buffer_version,
                                        cx,
                                    )
                                    .into(),
                                )
                            })
                            .collect::<HashMap<_, _>>();
                        if let Err(e) = client.send_lsp_response::<T::ProtoRequest>(
                            project_id,
                            sender_id,
                            lsp_request_id,
                            response,
                        ) {
                            log::error!(
                                "Failed to send {} LSP response: {e:#}",
                                std::any::type_name::<T>()
                            );
                        }
                    })
                    .ok();
            }),
        );
    }

    async fn wait_for_buffer_version<T>(
        lsp_store: &Entity<Self>,
        proto_request: &T::ProtoRequest,
        cx: &mut AsyncApp,
    ) -> Result<(Global, Entity<Buffer>)>
    where
        T: LspCommand,
        T::ProtoRequest: proto::LspRequestMessage,
    {
        let buffer_id = BufferId::new(proto_request.buffer_id())?;
        let version = deserialize_version(proto_request.buffer_version());
        let buffer = lsp_store.update(cx, |this, cx| {
            this.buffer_store.read(cx).get_existing(buffer_id)
        })?;
        buffer
            .update(cx, |buffer, _| buffer.wait_for_version(version.clone()))
            .await?;
        let buffer_version = buffer.read_with(cx, |buffer, _| buffer.version());
        Ok((buffer_version, buffer))
    }

    pub fn downstream_client(&self) -> Option<(AnyProtoClient, u64)> {
        self.downstream_client.clone()
    }

    pub fn worktree_store(&self) -> Entity<WorktreeStore> {
        self.worktree_store.clone()
    }

    /// Gets what's stored in the LSP data for the given buffer.
    pub fn current_lsp_data(&mut self, buffer_id: BufferId) -> Option<&mut BufferLspData> {
        self.lsp_data.get_mut(&buffer_id)
    }

    /// Gets the most recent LSP data for the given buffer: if the data is absent or out of date,
    /// new [`BufferLspData`] will be created to replace the previous state.
    pub fn latest_lsp_data(&mut self, buffer: &Entity<Buffer>, cx: &mut App) -> &mut BufferLspData {
        let (buffer_id, buffer_version) =
            buffer.read_with(cx, |buffer, _| (buffer.remote_id(), buffer.version()));
        let lsp_data = self
            .lsp_data
            .entry(buffer_id)
            .or_insert_with(|| BufferLspData::new(buffer, cx));
        if buffer_version.changed_since(&lsp_data.buffer_version) {
            lsp_data.reset_for_newer_buffer_version(buffer, cx);
        }
        lsp_data
    }
}

fn document_selector_context_for_buffer(
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    cx: &App,
) -> DocumentSelectorContext {
    let path = File::from_dyn(buffer.file()).map_or(DocumentSelectorPath::Absent, |file| {
        DocumentSelectorPath::for_file(file, cx)
    });
    DocumentSelectorContext {
        language_id: buffer
            .language()
            .map(|language| adapter.language_id(&language.name())),
        scheme: "file",
        path,
    }
}

fn document_selector_context_for_language(
    language: &LanguageName,
    adapter: &CachedLspAdapter,
) -> DocumentSelectorContext {
    DocumentSelectorContext {
        language_id: Some(adapter.language_id(language)),
        scheme: "file",
        path: DocumentSelectorPath::Unknown,
    }
}

/// A document selector with the patterns of its filters compiled when it is registered, as
/// documents are matched against it as often as on every edit.
#[derive(Clone, Debug)]
pub(super) struct CompiledDocumentSelector {
    filters: Vec<CompiledDocumentFilter>,
}

#[derive(Clone, Debug)]
struct CompiledDocumentFilter {
    filter: lsp::DocumentFilter,
    pattern: Option<DocumentFilterPattern>,
}

impl CompiledDocumentSelector {
    /// Rejects unusable patterns up front, so that matching never has to decide what they mean.
    pub(super) fn new(document_selector: lsp::DocumentSelector) -> Result<Self> {
        let filters = document_selector
            .into_iter()
            .map(CompiledDocumentFilter::new)
            .collect::<Result<_>>()?;
        Ok(Self { filters })
    }
}

impl CompiledDocumentFilter {
    fn new(filter: lsp::DocumentFilter) -> Result<Self> {
        let pattern = filter
            .pattern
            .as_ref()
            .map(|pattern| {
                DocumentFilterPattern::new(pattern)
                    .with_context(|| format!("invalid document filter pattern {pattern:?}"))
            })
            .transpose()?;
        Ok(Self { filter, pattern })
    }
}

impl PartialEq for CompiledDocumentSelector {
    fn eq(&self, other: &Self) -> bool {
        self.filters
            .iter()
            .map(|filter| &filter.filter)
            .eq(other.filters.iter().map(|filter| &filter.filter))
    }
}

impl Serialize for CompiledDocumentSelector {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.filters.iter().map(|filter| &filter.filter))
    }
}

impl<'de> serde::Deserialize<'de> for CompiledDocumentSelector {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let document_selector = lsp::DocumentSelector::deserialize(deserializer)?;
        // Hosts only share selectors they compiled. Should a guest still fail to compile a
        // pattern, dropping its filter leaves it matching no document, while failing here would
        // discard the server's other capabilities.
        let filters = document_selector
            .into_iter()
            .filter_map(|filter| CompiledDocumentFilter::new(filter).log_err())
            .collect();
        Ok(Self { filters })
    }
}

fn document_selector_matches(
    document_selector: Option<&CompiledDocumentSelector>,
    context: &DocumentSelectorContext,
) -> bool {
    let Some(document_selector) = document_selector else {
        return true;
    };

    document_selector
        .filters
        .iter()
        .any(|CompiledDocumentFilter { filter, pattern }| {
            if let Some(language) = &filter.language
                && context.language_id.as_ref() != Some(language)
            {
                return false;
            }

            if let Some(scheme) = &filter.scheme
                && !scheme.eq_ignore_ascii_case(context.scheme)
            {
                return false;
            }

            // Checked last, since it runs the glob.
            if let Some(pattern) = pattern {
                match &context.path {
                    DocumentSelectorPath::Unknown => {}
                    DocumentSelectorPath::Absent => return false,
                    DocumentSelectorPath::Present { path, path_style } => {
                        if !pattern.matches(path, *path_style) {
                            return false;
                        }
                    }
                }
            }

            true
        })
}

fn document_filter_glob(pattern: &lsp::GlobPattern) -> (Option<&lsp::Uri>, &str) {
    match pattern {
        lsp::GlobPattern::String(pattern) => (None, pattern),
        lsp::GlobPattern::Relative(relative_pattern) => {
            let base_uri = match &relative_pattern.base_uri {
                OneOf::Left(workspace_folder) => &workspace_folder.uri,
                OneOf::Right(base_uri) => base_uri,
            };
            (Some(base_uri), &relative_pattern.pattern)
        }
    }
}

// Bound work on server-supplied patterns before the regex compiler's own limits apply.
const DOCUMENT_FILTER_GLOB_MAX_ALTERNATIVES: usize = 256;
const DOCUMENT_FILTER_GLOB_MAX_BYTES: usize = 1024 * 1024;

/// Compiles an LSP glob pattern into a regular expression matching paths with `/` separators.
///
/// Uses LSP glob semantics: `*` and `?` match characters (not bytes) within a path segment,
/// a `**` segment matches any number of segments, `{a,b}` matches either sub-pattern, and
/// `[a-z]` or `[!a-z]` matches a character in or out of a range within a path segment.
/// Unlike VS Code's parser, consecutive `**` segments are equivalent to one, and character
/// classes cannot consume `/`, even when a negation or range would otherwise include it.
///
/// With `normalize_drive_letters`, the drive letters of absolute Windows paths are lowercased
/// in each alternative after brace expansion, as braces can enclose or even produce them.
fn compile_document_filter_glob(glob: &str, normalize_drive_letters: bool) -> Result<regex::Regex> {
    let mut regex = String::from("^(?:");
    // Expand complete paths so `**` inside an alternative can absorb adjacent separators.
    for (index, alternative) in expand_glob_braces(glob)?.iter().enumerate() {
        let alternative = if normalize_drive_letters {
            normalize_document_filter_drive_letter(alternative)
        } else {
            Cow::Borrowed(alternative.as_str())
        };
        let branch = glob_regex(&alternative)?;
        anyhow::ensure!(
            regex.len() + branch.len() + 3 <= DOCUMENT_FILTER_GLOB_MAX_BYTES,
            "document filter glob exceeds the compiled pattern size limit"
        );
        if index > 0 {
            regex.push('|');
        }
        regex.push_str(&branch);
    }
    regex.push_str(")$");
    Ok(regex::Regex::new(&regex)?)
}

fn expand_glob_braces(glob: &str) -> Result<Vec<String>> {
    let mut remaining_bytes = DOCUMENT_FILTER_GLOB_MAX_BYTES
        .checked_sub(glob.len())
        .context("document filter glob exceeds the expansion size limit")?;
    let mut pending = vec![glob.to_string()];
    let mut expanded = Vec::new();
    while let Some(pattern) = pending.pop() {
        let Some((group, alternatives)) = glob_brace_alternatives(&pattern)? else {
            expanded.push(pattern);
            continue;
        };
        anyhow::ensure!(
            expanded.len() + pending.len() + alternatives.len()
                <= DOCUMENT_FILTER_GLOB_MAX_ALTERNATIVES,
            "document filter glob exceeds the alternative count limit"
        );
        let prefix = &pattern[..group.start];
        let suffix = &pattern[group.end..];
        for alternative in alternatives.into_iter().rev() {
            // Charge intermediate expansions too, so deeply nested single-choice groups
            // cannot cause unbounded rescanning and copying even with few final alternatives.
            remaining_bytes = remaining_bytes
                .checked_sub(prefix.len() + alternative.len() + suffix.len())
                .context("document filter glob exceeds the expansion size limit")?;
            pending.push(format!("{prefix}{alternative}{suffix}"));
        }
    }
    Ok(expanded)
}

fn glob_brace_alternatives(glob: &str) -> Result<Option<(Range<usize>, Vec<&str>)>> {
    let mut chars = glob.char_indices();
    let mut depth = 0;
    let mut group_start = 0;
    let mut alternative_start = 0;
    let mut alternatives = Vec::new();
    while let Some((index, character)) = chars.next() {
        match character {
            '[' => {
                glob_character_class_end(glob, &mut chars)?;
            }
            '{' => {
                if depth == 0 {
                    group_start = index;
                    alternative_start = index + 1;
                }
                depth += 1;
            }
            ',' if depth == 1 => {
                anyhow::ensure!(
                    alternatives.len() + 1 < DOCUMENT_FILTER_GLOB_MAX_ALTERNATIVES,
                    "document filter glob exceeds the alternative count limit"
                );
                alternatives.push(&glob[alternative_start..index]);
                alternative_start = index + 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    alternatives.push(&glob[alternative_start..index]);
                    return Ok(Some((group_start..index + 1, alternatives)));
                }
            }
            _ => {}
        }
    }
    anyhow::ensure!(depth == 0, "unclosed `{{` in glob pattern {glob:?}");
    Ok(None)
}

fn glob_character_class_end(glob: &str, chars: &mut std::str::CharIndices<'_>) -> Result<usize> {
    let mut first = true;
    let mut has_member = false;
    for (index, character) in chars.by_ref() {
        if character == ']' && has_member {
            return Ok(index + 1);
        }
        // A leading `]`, also after negation, is a literal member rather than the delimiter.
        if !first || !matches!(character, '!' | '^') {
            has_member = true;
        }
        first = false;
    }
    anyhow::bail!("unclosed `[` in glob pattern {glob:?}")
}

fn glob_regex(glob: &str) -> Result<String> {
    const GLOBSTAR: &str = "**";
    let mut segments = split_glob(glob, '/')?;
    segments.dedup_by(|segment, previous| *segment == GLOBSTAR && *previous == GLOBSTAR);
    if segments.is_empty() {
        return Ok(String::new());
    }
    if segments.iter().all(|segment| *segment == GLOBSTAR) {
        return Ok("(?s:.*)".to_string());
    }
    if segments.as_slice() == ["", GLOBSTAR] {
        return Ok("/(?s:.*)".to_string());
    }

    let mut regex = String::new();
    for (index, segment) in segments.iter().enumerate() {
        let is_last_segment = index + 1 == segments.len();
        if *segment == GLOBSTAR {
            // A terminal globstar owns its separator, but cannot extend the preceding
            // segment (e.g. `/root/**` must not match `/rooted/`).
            regex.push_str(if is_last_segment {
                "(?:/(?s:.*))?"
            } else {
                "(?:/|[^/]+/)*?"
            });
            continue;
        }

        let mut chars = segment.char_indices();
        while let Some((index, char)) = chars.next() {
            match char {
                '[' => {
                    let end = glob_character_class_end(segment, &mut chars)?;
                    regex.push_str(&glob_character_class_regex(&segment[index + 1..end - 1]));
                }
                '?' => regex.push_str("[^/]"),
                '*' => regex.push_str("[^/]*?"),
                char => regex.push_str(&regex::escape(char.encode_utf8(&mut [0; 4]))),
            }
        }

        // A following `**` that ends the pattern brings its own separator.
        let next_segment_is_last_globstar = segments
            .get(index + 1)
            .is_some_and(|next| *next == GLOBSTAR)
            && index + 2 == segments.len();
        if !is_last_segment && !next_segment_is_last_globstar {
            regex.push('/');
        }
    }
    Ok(regex)
}

/// Members are escaped and only a `-` between two members forms a range, as in the JavaScript
/// regular expressions VS Code compiles classes into, so a `-` endpoint (e.g. `[--0]`) keeps
/// its meaning instead of being reinterpreted by the regex parser.
fn glob_character_class_regex(members: &str) -> String {
    let push_member = |class: &mut String, member: char| {
        class.push_str(&regex::escape(member.encode_utf8(&mut [0; 4])));
    };
    let mut class = String::new();
    let mut members = match members.strip_prefix(['!', '^']) {
        Some(members) => {
            class.push('^');
            members.chars()
        }
        None => members.chars(),
    };
    while let Some(member) = members.next() {
        push_member(&mut class, member);
        let mut lookahead = members.clone();
        if lookahead.next() == Some('-')
            && let Some(range_end) = lookahead.next()
        {
            class.push('-');
            push_member(&mut class, range_end);
            members = lookahead;
        }
    }
    format!("[[{class}]&&[^/]]")
}

/// Splits a brace-expanded glob without interpreting separators inside character classes.
fn split_glob(glob: &str, separator: char) -> Result<Vec<&str>> {
    let mut parts = Vec::new();
    if glob.is_empty() {
        return Ok(parts);
    }
    let mut start = 0;
    let mut chars = glob.char_indices();
    while let Some((index, character)) = chars.next() {
        if character == '[' {
            glob_character_class_end(glob, &mut chars)?;
        } else if character == separator {
            parts.push(&glob[start..index]);
            start = index + character.len_utf8();
        }
    }
    parts.push(&glob[start..]);
    Ok(parts)
}

fn normalize_document_filter_drive_letter(path: &str) -> Cow<'_, str> {
    match path.as_bytes() {
        [drive_letter, b':', b'/', ..] if drive_letter.is_ascii_uppercase() => {
            let mut path = path.to_string();
            path.replace_range(
                ..1,
                &char::from(drive_letter.to_ascii_lowercase()).to_string(),
            );
            Cow::Owned(path)
        }
        _ => Cow::Borrowed(path),
    }
}

#[derive(Clone, Debug)]
struct DocumentFilterPattern {
    base: Option<RelativePatternBase>,
    matcher: regex::Regex,
}

/// The base of a relative pattern, read in either path style, as the one of the host is only
/// known when matching, with `/` separators and without a trailing one.
#[derive(Clone, Debug)]
struct RelativePatternBase {
    unix_path: Option<String>,
    windows_path: Option<String>,
}

impl DocumentFilterPattern {
    fn new(pattern: &lsp::GlobPattern) -> Result<Self> {
        let (base_uri, glob) = document_filter_glob(pattern);
        let base = base_uri
            .map(|base_uri| {
                anyhow::ensure!(
                    base_uri.scheme() == "file",
                    "relative pattern base URI {base_uri} is not a file URI"
                );
                let base_path = |path_style| {
                    let path = base_uri.to_file_path_ext(path_style).ok()?;
                    let path = path_with_slashes(&path.to_string_lossy(), path_style);
                    Some(path.trim_end_matches('/').to_string())
                };
                Ok(RelativePatternBase {
                    unix_path: base_path(PathStyle::Unix),
                    windows_path: base_path(PathStyle::Windows),
                })
            })
            .transpose()?;
        // VS Code's fsPath lowercases the drive letter, so drive prefixes of absolute patterns
        // are canonicalized like those of Windows paths when matching. This leaves the matches
        // of Unix paths unchanged, as they start with `/` rather than a drive letter.
        let matcher = compile_document_filter_glob(glob, base.is_none())?;
        Ok(Self { base, matcher })
    }

    fn matches(&self, path: &str, path_style: PathStyle) -> bool {
        let Some(base) = &self.base else {
            let path = match path_style {
                PathStyle::Windows => normalize_document_filter_drive_letter(path),
                PathStyle::Unix => Cow::Borrowed(path),
            };
            return self.matcher.is_match(&path);
        };

        // The base URI is on the same host as the document, so it is read in the same path style.
        let base_path = match path_style {
            PathStyle::Windows => base.windows_path.as_deref(),
            PathStyle::Unix => base.unix_path.as_deref(),
        };
        let Some(base_path) = base_path else {
            return false;
        };
        let mut relative_path = path;
        // Case-equivalent components can have different UTF-8 lengths (e.g. K and k), so
        // consume the candidate's components rather than slicing at the base's byte length.
        for base_component in base_path.split('/') {
            // The base may be the document itself, leaving an empty path for the pattern, which
            // `**` matches. A path running out before the base does fails to match its components.
            let (component, remainder) =
                relative_path.split_once('/').unwrap_or((relative_path, ""));
            let matches = match path_style {
                PathStyle::Windows => {
                    component == base_component
                        || component.to_lowercase() == base_component.to_lowercase()
                }
                PathStyle::Unix => component == base_component,
            };
            if !matches {
                return false;
            }
            relative_path = remainder;
        }
        self.matcher.is_match(relative_path)
    }
}

fn remote_text_document_capabilities_match(
    initial_capabilities: Option<&lsp::ServerCapabilities>,
    merged_capabilities: Option<&lsp::ServerCapabilities>,
    registrations: Option<
        &collections::IndexMap<String, dynamic_registration::DynamicTextDocumentRegistration>,
    >,
    context: Option<&DocumentSelectorContext>,
    mut check: impl FnMut(AdapterServerCapabilities<'_>) -> bool,
) -> bool {
    let Some(initial_capabilities) = initial_capabilities else {
        return merged_capabilities.is_some_and(|server_capabilities| {
            check(AdapterServerCapabilities {
                server_capabilities,
                code_action_kinds: None,
            })
        });
    };

    if check(AdapterServerCapabilities {
        server_capabilities: initial_capabilities,
        code_action_kinds: None,
    }) {
        return true;
    }

    let Some(registrations) = registrations else {
        return false;
    };
    registrations.values().any(|registration| {
        context.is_none_or(|context| {
            document_selector_matches(registration.document_selector.as_ref(), context)
        }) && check(AdapterServerCapabilities {
            server_capabilities: &registration.server_capabilities,
            code_action_kinds: None,
        })
    })
}

fn dynamic_text_document_registration_allows_buffer(
    registration: &dynamic_registration::DynamicTextDocumentRegistration,
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    cx: &App,
) -> bool {
    let context = document_selector_context_for_buffer(buffer, adapter, cx);
    document_selector_matches(registration.document_selector.as_ref(), &context)
}

fn text_document_registration_method(method: &str) -> &str {
    // Some related requests have distinct methods but share one registration method.
    match method {
        "textDocument/prepareRename" => "textDocument/rename",
        "textDocument/semanticTokens/full"
        | "textDocument/semanticTokens/full/delta"
        | "textDocument/semanticTokens/range" => "textDocument/semanticTokens",
        _ => method,
    }
}

fn text_document_capabilities_for_buffer<'a>(
    local: &'a LocalLspStore,
    method: &str,
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    server: &'a LanguageServer,
    cx: &App,
) -> impl DoubleEndedIterator<Item = AdapterServerCapabilities<'a>> + use<'a> {
    let code_action_kinds = server.code_action_kinds();
    let static_capabilities = local
        .initial_server_capabilities
        .get(&server.server_id())
        .map(move |server_capabilities| AdapterServerCapabilities {
            server_capabilities,
            code_action_kinds,
        });

    let registration_method = text_document_registration_method(method);
    let context = document_selector_context_for_buffer(buffer, adapter, cx);
    let dynamic_capabilities = local
        .language_server_dynamic_registrations
        .get(&server.server_id())
        .and_then(|registrations| registrations.text_documents.get(registration_method))
        .into_iter()
        .flat_map(|registrations| registrations.values())
        .filter(move |registration| {
            document_selector_matches(registration.document_selector.as_ref(), &context)
        })
        .map(move |registration| AdapterServerCapabilities {
            server_capabilities: &registration.server_capabilities,
            code_action_kinds,
        });

    static_capabilities.into_iter().chain(dynamic_capabilities)
}

fn applicable_lsp_command_capabilities_for_buffer<'a, R>(
    local: &'a LocalLspStore,
    request: &'a R,
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    server: &'a LanguageServer,
    cx: &App,
) -> impl Iterator<Item = AdapterServerCapabilities<'a>> + use<'a, R>
where
    R: LspCommand,
{
    text_document_capabilities_for_buffer(
        local,
        <R::LspRequest as lsp::request::Request>::METHOD,
        buffer,
        adapter,
        server,
        cx,
    )
    .filter(move |capabilities| request.check_capabilities(*capabilities))
}

fn lsp_command_allowed_for_buffer<R>(
    local: &LocalLspStore,
    request: &R,
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    server: &LanguageServer,
    cx: &App,
) -> bool
where
    R: LspCommand,
{
    applicable_lsp_command_capabilities_for_buffer(local, request, buffer, adapter, server, cx)
        .next()
        .is_some()
}

fn buffer_supports_lsp_formatting(
    local: &LocalLspStore,
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    server: &LanguageServer,
    cx: &App,
) -> bool {
    text_document_capabilities_for_buffer(
        local,
        "textDocument/formatting",
        buffer,
        adapter,
        server,
        cx,
    )
    .any(|capabilities| server_capabilities_support_formatting(capabilities.server_capabilities))
}

fn buffer_supports_lsp_range_formatting(
    local: &LocalLspStore,
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    server: &LanguageServer,
    cx: &App,
) -> bool {
    text_document_capabilities_for_buffer(
        local,
        "textDocument/rangeFormatting",
        buffer,
        adapter,
        server,
        cx,
    )
    .any(|capabilities| {
        server_capabilities_support_range_formatting(capabilities.server_capabilities)
    })
}

fn completion_trigger_characters_for_buffer(
    local: &LocalLspStore,
    server_id: LanguageServerId,
    adapter: &CachedLspAdapter,
    buffer: &Buffer,
    cx: &App,
) -> BTreeSet<String> {
    fn extend_triggers(triggers: &mut BTreeSet<String>, options: &lsp::CompletionOptions) {
        if let Some(characters) = &options.trigger_characters {
            triggers.extend(characters.iter().cloned());
        }
    }

    let mut triggers = BTreeSet::new();
    if let Some(options) = local
        .initial_server_capabilities
        .get(&server_id)
        .and_then(|capabilities| capabilities.completion_provider.as_ref())
    {
        extend_triggers(&mut triggers, options);
    }
    if let Some(registrations) = local
        .language_server_dynamic_registrations
        .get(&server_id)
        .and_then(|registrations| registrations.text_documents.get("textDocument/completion"))
    {
        for registration in registrations.values() {
            if dynamic_text_document_registration_allows_buffer(registration, buffer, adapter, cx)
                && let Some(options) = registration
                    .server_capabilities
                    .completion_provider
                    .as_ref()
            {
                extend_triggers(&mut triggers, options);
            }
        }
    }
    triggers
}

fn server_capabilities_support_formatting(capabilities: &lsp::ServerCapabilities) -> bool {
    matches!(
        capabilities.document_formatting_provider.as_ref(),
        Some(provider) if *provider != OneOf::Left(false)
    )
}

fn server_capabilities_support_range_formatting(capabilities: &lsp::ServerCapabilities) -> bool {
    matches!(
        capabilities.document_range_formatting_provider.as_ref(),
        Some(provider) if *provider != OneOf::Left(false)
    )
}

fn lsp_ranges_conflict(a: &lsp::Range, b: &lsp::Range) -> bool {
    if a.start == a.end || b.start == b.end {
        a.start <= b.end && b.start <= a.end
    } else {
        lsp_ranges_overlap(a, b)
    }
}

fn lsp_ranges_overlap(a: &lsp::Range, b: &lsp::Range) -> bool {
    a.start < b.end && b.start < a.end
}

async fn find_worktree_for_lsp_path(
    lsp_store: &WeakEntity<LspStore>,
    abs_path: &Path,
    cx: &mut AsyncApp,
) -> Result<Option<(Entity<Worktree>, Arc<RelPath>)>> {
    let (fs, worktree) = lsp_store.read_with(cx, |lsp_store, cx| {
        (
            lsp_store.as_local().map(|local| local.fs.clone()),
            lsp_store
                .worktree_store
                .read(cx)
                .find_worktree(abs_path, cx),
        )
    })?;
    match worktree {
        Some((worktree, relative_path)) => {
            let relative_path =
                normalize_lsp_relative_path(&worktree, abs_path, relative_path, cx).await?;
            Ok(Some((worktree, relative_path)))
        }
        None => {
            let Some(fs) = fs else {
                return Ok(None);
            };
            let Ok(canonical_path) = fs.canonicalize(abs_path).await else {
                return Ok(None);
            };
            let (worktree, mut scans) = lsp_store.read_with(cx, |lsp_store, cx| {
                let worktree_store = lsp_store.worktree_store.read(cx);
                if let Some(worktree) = worktree_store.find_worktree(&canonical_path, cx) {
                    return (Some(worktree), FuturesUnordered::new());
                }
                let scans = worktree_store
                    .worktrees()
                    .filter_map(|worktree| {
                        let scan_complete = worktree.read(cx).as_local()?.scan_complete();
                        Some(async move {
                            scan_complete.await;
                            worktree
                        })
                    })
                    .collect::<FuturesUnordered<_>>();
                (None, scans)
            })?;
            if worktree.is_some() {
                return Ok(worktree);
            }
            // Language servers may report files in symlinked external
            // directories by their canonical path. These directories are
            // known only after they are scanned. `scan_complete` resolves
            // immediately for worktrees that are not scanning.
            while let Some(worktree) = scans.next().await {
                let relative_path = worktree.read_with(cx, |worktree, _| {
                    worktree
                        .as_local()?
                        .relative_path_for_external_abs_path(&canonical_path)
                });
                if let Some(relative_path) = relative_path {
                    return Ok(Some((worktree, Arc::from(relative_path))));
                }
            }
            Ok(None)
        }
    }
}

async fn normalize_lsp_relative_path(
    worktree: &Entity<Worktree>,
    abs_path: &Path,
    relative_path: Arc<RelPath>,
    cx: &mut AsyncApp,
) -> Result<Arc<RelPath>> {
    let Some((fs, snapshot, worktree_root)) = worktree.read_with(cx, |worktree, _| {
        let local_worktree = worktree.as_local()?;
        if local_worktree.fs_is_case_sensitive() {
            return None;
        }
        Some((
            local_worktree.fs().clone(),
            worktree.snapshot(),
            worktree.abs_path(),
        ))
    }) else {
        return Ok(relative_path);
    };
    if snapshot.entry_for_path(&relative_path).is_some() {
        return Ok(relative_path);
    }

    let mut normalized_path = RelPathBuf::new();
    let mut components = relative_path.components();
    while let Some(component) = components.next() {
        let mut exact_path = normalized_path.clone();
        exact_path.push_component(component)?;
        if snapshot.entry_for_path(&exact_path).is_some() {
            normalized_path = exact_path;
            continue;
        }
        let case_insensitive_match = snapshot
            .child_entries(&normalized_path)
            .find(|entry| {
                entry
                    .path
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case(component))
            })
            .map(|entry| entry.path.to_rel_path_buf());
        let Some(matched_path) = case_insensitive_match else {
            if let Ok(canonical_path) = fs.canonicalize(abs_path).await
                && let Ok(canonical_root) = fs.canonicalize(&worktree_root).await
                && let Ok(canonical_relative_path) = canonical_path.strip_prefix(&canonical_root)
                && let Ok(canonical_relative_path) =
                    RelPath::new(canonical_relative_path, PathStyle::local())
            {
                return Ok(canonical_relative_path.into_arc());
            }
            exact_path.push(components.rest());
            return Ok(Arc::from(exact_path));
        };
        normalized_path = matched_path;
    }
    Ok(Arc::from(normalized_path))
}

fn subscribe_to_binary_statuses(
    languages: &Arc<LanguageRegistry>,
    cx: &mut Context<'_, LspStore>,
) -> Task<()> {
    let (mut server_statuses, subscription) = languages.language_server_binary_statuses();
    cx.spawn(async move |lsp_store, cx| {
        let _subscription = subscription;
        while let Some((source, server_name, binary_status)) = server_statuses.next().await {
            if lsp_store
                .update(cx, |lsp_store, cx| {
                    if source.is_some_and(|source| source != cx.entity_id())
                        || source.is_none()
                            && !lsp_store.should_forward_untagged_binary_status(&server_name)
                    {
                        return;
                    }

                    let mut message = None;
                    let binary_status = match binary_status {
                        BinaryStatus::None => proto::ServerBinaryStatus::None,
                        BinaryStatus::CheckingForUpdate => {
                            proto::ServerBinaryStatus::CheckingForUpdate
                        }
                        BinaryStatus::Downloading => proto::ServerBinaryStatus::Downloading,
                        BinaryStatus::Starting => proto::ServerBinaryStatus::Starting,
                        BinaryStatus::Stopping => proto::ServerBinaryStatus::Stopping,
                        BinaryStatus::Stopped => proto::ServerBinaryStatus::Stopped,
                        BinaryStatus::Failed { error } => {
                            message = Some(error);
                            proto::ServerBinaryStatus::Failed
                        }
                    };
                    cx.emit(LspStoreEvent::LanguageServerUpdate {
                        // Binary updates are about the binary that might not have any language server id at that point.
                        // Reuse `LanguageServerUpdate` for them and provide a fake id that won't be used on the receiver side.
                        language_server_id: LanguageServerId(0),
                        name: Some(server_name),
                        message: proto::update_language_server::Variant::StatusUpdate(
                            proto::StatusUpdate {
                                message,
                                status: Some(proto::status_update::Status::Binary(
                                    binary_status as i32,
                                )),
                            },
                        ),
                    });
                })
                .is_err()
            {
                break;
            }
        }
    })
}

fn lsp_workspace_diagnostics_refresh(
    registration_id: Option<String>,
    options: DiagnosticServerCapabilities,
    server: Arc<LanguageServer>,
    cx: &mut Context<'_, LspStore>,
) -> Option<WorkspaceRefreshTask> {
    let identifier = workspace_diagnostic_identifier(&options)?;
    let registration_id_shared = registration_id.as_ref().map(SharedString::from);

    let (progress_tx, mut progress_rx) = mpsc::channel(1);
    let (mut refresh_tx, mut refresh_rx) = mpsc::channel::<Option<oneshot::Sender<bool>>>(8);
    refresh_tx.try_send(None).ok();

    let request_timeout = ProjectSettings::get_global(cx)
        .global_lsp_settings
        .get_request_timeout();

    // Clamp timeout duration at a minimum of [`DEFAULT_LSP_REQUEST_TIMEOUT`] to mitigate useless loops from re-trying connections with smaller timeouts from project settings.
    // This allows users to increase the duration if need be
    let timeout = if request_timeout != Duration::ZERO {
        request_timeout.max(DEFAULT_LSP_REQUEST_TIMEOUT)
    } else {
        request_timeout
    };

    let workspace_query_language_server = cx.spawn(async move |lsp_store, cx| {
        let mut attempts = 0;
        let max_attempts = 50;
        let retries_after_exhaustion = 3;
        let mut requests = 0;

        loop {
            let Some(completion_tx) = refresh_rx.recv().await else {
                return;
            };
            let mut completion_txs = completion_tx.into_iter().collect::<Vec<_>>();
            let mut queued_completion_txs = Vec::<oneshot::Sender<bool>>::new();

            'request: loop {
                requests += 1;
                if attempts > max_attempts {
                    log::error!(
                        "Failed to pull workspace diagnostics {max_attempts} times, pausing until the next refresh"
                    );
                    for tx in completion_txs
                        .drain(..)
                        .chain(queued_completion_txs.drain(..))
                    {
                        tx.send(false).ok();
                    }
                    attempts = max_attempts + 1 - retries_after_exhaustion;
                    break 'request;
                }
                let backoff_millis = (50 * (1 << attempts)).clamp(30, 1000);
                cx.background_executor()
                    .timer(Duration::from_millis(backoff_millis))
                    .await;
                attempts += 1;

                // Absorb refresh requests that queued up in the meantime, so their
                // waiters are resolved by this attempt instead of waiting behind it.
                completion_txs.append(&mut queued_completion_txs);
                while let Ok(queued_refresh) = refresh_rx.try_recv() {
                    completion_txs.extend(queued_refresh);
                }

                let token = if let Some(registration_id) = &registration_id {
                    format!(
                        "workspace/diagnostic/{}/{requests}/{WORKSPACE_DIAGNOSTICS_TOKEN_START}{registration_id}",
                        server.server_id(),
                    )
                } else {
                    format!("workspace/diagnostic/{}/{requests}", server.server_id())
                };

                let Ok(previous_result_ids) = lsp_store.update(cx, |lsp_store, _| {
                    lsp_store.set_workspace_refresh_token(
                        server.server_id(),
                        &registration_id,
                        Some(token.clone()),
                    );
                    lsp_store
                        .result_ids_for_workspace_refresh(server.server_id(), &registration_id_shared)
                        .into_iter()
                        .filter_map(|(abs_path, result_id)| {
                            let uri = file_path_to_lsp_url(&abs_path).ok()?;
                            Some(lsp::PreviousResultId {
                                uri,
                                value: result_id.to_string(),
                            })
                        })
                        .collect()
                }) else {
                    return;
                };

                progress_rx.try_recv().ok();
                let mut refresh_requested = false;
                let mut request = pin!(
                    server
                        .request::<lsp::WorkspaceDiagnosticRequest>(
                            lsp::WorkspaceDiagnosticParams {
                                previous_result_ids,
                                identifier: identifier.clone(),
                                work_done_progress_params: Default::default(),
                                partial_result_params: lsp::PartialResultParams {
                                    partial_result_token: Some(lsp::ProgressToken::String(token)),
                                },
                            },
                            Duration::MAX,
                        )
                        .fuse()
                );
                let response_result = 'response: loop {
                    let mut inactivity_timer = pin!(server.request_timer(timeout).fuse());
                    loop {
                        let mut progress = pin!(progress_rx.recv().fuse());
                        let mut refresh = pin!(refresh_rx.recv().fuse());
                        select_biased! {
                            response = request => break 'response response,
                            new_progress = progress => match new_progress {
                                Some(()) => continue 'response,
                                None => return,
                            },
                            new_refresh = refresh => match new_refresh {
                                Some(completion_tx) => {
                                    refresh_requested = true;
                                    queued_completion_txs.extend(completion_tx);
                                }
                                None => return,
                            },
                            _ = inactivity_timer => {
                                // Release everyone waiting on this refresh (e.g. the agent's
                                // diagnostics tool), including waiters that queued up while the
                                // request was in flight, so they can fall back to cached
                                // diagnostics instead of waiting through every retry.
                                for tx in completion_txs
                                    .drain(..)
                                    .chain(queued_completion_txs.drain(..))
                                {
                                    tx.send(false).ok();
                                }
                                continue 'response;
                            }
                        }
                    }
                };
                if lsp_store
                    .update(cx, |lsp_store, _| {
                        lsp_store.set_workspace_refresh_token(
                            server.server_id(),
                            &registration_id,
                            None,
                        );
                    })
                    .is_err()
                {
                    return;
                }

                // https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#diagnostic_refresh
                // >  If a server closes a workspace diagnostic pull request the client should re-trigger the request.
                match response_result {
                    ConnectionResult::Timeout => {
                        debug_panic!(
                            "Unexpected workspace diagnostics pull timeout without a request timer"
                        );
                        continue 'request;
                    }
                    ConnectionResult::ConnectionReset => {
                        log::error!("Server closed a workspace diagnostics pull request");
                        continue 'request;
                    }
                    ConnectionResult::Result(Err(e)) => {
                        if lsp_pull_cancelled_with_retrigger(&e) {
                            attempts = 0;
                        } else {
                            if should_log_lsp_response_error(&e) {
                                log::error!("Error during workspace diagnostics pull: {e:#}");
                            } else {
                                log::debug!("Workspace diagnostics pull denied: {e:#}");
                            }
                            for tx in completion_txs.drain(..) {
                                tx.send(false).ok();
                            }
                            if refresh_requested {
                                continue 'request;
                            }
                            debug_assert!(queued_completion_txs.is_empty());
                            break 'request;
                        }
                    }
                    ConnectionResult::Result(Ok(pulled_diagnostics)) => {
                        attempts = 0;
                        if lsp_store
                            .update(cx, |lsp_store, cx| {
                                lsp_store.apply_workspace_diagnostic_report(
                                    server.server_id(),
                                    pulled_diagnostics,
                                    registration_id_shared.clone(),
                                    cx,
                                )
                            })
                            .is_err()
                        {
                            return;
                        }
                        for tx in completion_txs.drain(..) {
                            tx.send(true).ok();
                        }
                    }
                }

                if refresh_requested {
                    continue 'request;
                }
                let mut repull_timer = pin!(
                    cx.background_executor()
                        .timer(WORKSPACE_DIAGNOSTICS_REPULL_DELAY)
                        .fuse()
                );
                let mut refresh = pin!(refresh_rx.recv().fuse());
                select_biased! {
                    new_refresh = refresh => match new_refresh {
                        Some(completion_tx) => completion_txs.extend(completion_tx),
                        None => return,
                    },
                    _ = repull_timer => {}
                }
                continue 'request;
            }
        }
    });

    Some(WorkspaceRefreshTask {
        refresh_tx,
        progress_tx,
        current_request_token: None,
        task: workspace_query_language_server,
    })
}

fn diagnostics_inter_file_dependencies(options: &DiagnosticServerCapabilities) -> bool {
    match options {
        lsp::DiagnosticServerCapabilities::Options(diagnostic_options) => {
            diagnostic_options.inter_file_dependencies
        }
        lsp::DiagnosticServerCapabilities::RegistrationOptions(registration_options) => {
            registration_options
                .diagnostic_options
                .inter_file_dependencies
        }
    }
}

fn buffer_diagnostic_identifier(options: &DiagnosticServerCapabilities) -> Option<SharedString> {
    match &options {
        lsp::DiagnosticServerCapabilities::Options(diagnostic_options) => diagnostic_options
            .identifier
            .as_deref()
            .map(SharedString::new),
        lsp::DiagnosticServerCapabilities::RegistrationOptions(registration_options) => {
            let diagnostic_options = &registration_options.diagnostic_options;
            diagnostic_options
                .identifier
                .as_deref()
                .map(SharedString::new)
        }
    }
}

fn workspace_diagnostic_identifier(
    options: &DiagnosticServerCapabilities,
) -> Option<Option<String>> {
    match &options {
        lsp::DiagnosticServerCapabilities::Options(diagnostic_options) => {
            if !diagnostic_options.workspace_diagnostics {
                return None;
            }
            Some(diagnostic_options.identifier.clone())
        }
        lsp::DiagnosticServerCapabilities::RegistrationOptions(registration_options) => {
            let diagnostic_options = &registration_options.diagnostic_options;
            if !diagnostic_options.workspace_diagnostics {
                return None;
            }
            Some(diagnostic_options.identifier.clone())
        }
    }
}

fn resolve_word_completion(snapshot: &BufferSnapshot, completion: &mut Completion) {
    let CompletionSource::BufferWord {
        word_range,
        resolved,
    } = &mut completion.source
    else {
        return;
    };
    if *resolved {
        return;
    }

    if completion.new_text
        != snapshot
            .text_for_range(word_range.clone())
            .collect::<String>()
    {
        return;
    }

    let mut offset = 0;
    for chunk in snapshot.chunks(
        word_range.clone(),
        LanguageAwareStyling {
            tree_sitter: true,
            diagnostics: true,
        },
    ) {
        let end_offset = offset + chunk.text.len();
        if let Some(highlight_id) = chunk.syntax_highlight_id {
            completion
                .label
                .runs
                .push((offset..end_offset, highlight_id));
        }
        offset = end_offset;
    }
    *resolved = true;
}

impl EventEmitter<LspStoreEvent> for LspStore {}

fn remove_empty_hover_blocks(mut hover: Hover) -> Option<Hover> {
    hover
        .contents
        .retain(|hover_block| !hover_block.text.trim().is_empty());
    if hover.contents.is_empty() {
        None
    } else {
        Some(hover)
    }
}

fn dedup_call_hierarchy_items(
    items: impl IntoIterator<Item = CallHierarchyItem>,
) -> Vec<CallHierarchyItem> {
    let mut seen = HashSet::default();
    items
        .into_iter()
        .filter(|item| {
            seen.insert((
                item.buffer.entity_id(),
                item.selection_range.clone(),
                item.name.clone(),
            ))
        })
        .collect()
}

fn deduplicate_hovers(hovers: Vec<Hover>) -> Vec<Hover> {
    let mut unique_hovers = Vec::with_capacity(hovers.len());
    for hover in hovers {
        if !unique_hovers
            .iter()
            .any(|unique: &Hover| unique.contents == hover.contents)
        {
            unique_hovers.push(hover);
        }
    }
    unique_hovers
}

async fn populate_labels_for_completions(
    new_completions: Vec<CoreCompletion>,
    language: Option<Arc<Language>>,
    lsp_adapter: Option<Arc<CachedLspAdapter>>,
) -> Vec<Completion> {
    let lsp_completions = new_completions
        .iter()
        .filter_map(|new_completion| {
            new_completion
                .source
                .lsp_completion(true)
                .map(|lsp_completion| lsp_completion.into_owned())
        })
        .collect::<Vec<_>>();

    let mut labels = if let Some((language, lsp_adapter)) = language.as_ref().zip(lsp_adapter) {
        lsp_adapter
            .labels_for_completions(&lsp_completions, language)
            .await
            .log_err()
            .unwrap_or_default()
    } else {
        Vec::new()
    }
    .into_iter()
    .fuse();

    let mut completions = Vec::new();
    for completion in new_completions {
        match completion.source.lsp_completion(true) {
            Some(lsp_completion) => {
                let documentation = lsp_completion.documentation.clone().map(|docs| docs.into());

                let mut label = labels.next().flatten().unwrap_or_else(|| {
                    CodeLabel::fallback_for_completion(&lsp_completion, language.as_deref())
                });
                ensure_uniform_list_compatible_label(&mut label);
                completions.push(Completion {
                    label,
                    documentation,
                    replace_range: completion.replace_range,
                    new_text: completion.new_text,
                    insert_text_mode: lsp_completion.insert_text_mode,
                    source: completion.source,
                    icon_path: None,
                    icon_color: None,
                    confirm: None,
                    match_start: None,
                    snippet_deduplication_key: None,
                    group: None,
                });
            }
            None => {
                let mut label = CodeLabel::plain(completion.new_text.clone(), None);
                ensure_uniform_list_compatible_label(&mut label);
                completions.push(Completion {
                    label,
                    documentation: None,
                    replace_range: completion.replace_range,
                    new_text: completion.new_text,
                    source: completion.source,
                    insert_text_mode: None,
                    icon_path: None,
                    icon_color: None,
                    confirm: None,
                    match_start: None,
                    snippet_deduplication_key: None,
                    group: None,
                });
            }
        }
    }
    completions
}

#[derive(Debug)]
pub enum LanguageServerToQuery {
    /// Query language servers in order of users preference, up until one capable of handling the request is found.
    FirstCapable,
    /// Query a specific language server.
    Other(LanguageServerId),
}

enum LanguageServerQueryOutcome<T> {
    Query(Arc<LanguageServer>),
    Respond(T),
}

#[derive(Default)]
struct RenamePathsWatchedForServer {
    did_rename: Vec<RenameActionPredicate>,
    will_rename: Vec<RenameActionPredicate>,
}

impl RenamePathsWatchedForServer {
    fn with_did_rename_patterns(
        mut self,
        did_rename: Option<&FileOperationRegistrationOptions>,
    ) -> Self {
        if let Some(did_rename) = did_rename {
            self.did_rename = did_rename
                .filters
                .iter()
                .filter_map(|filter| filter.try_into().log_err())
                .collect();
        }
        self
    }
    fn with_will_rename_patterns(
        mut self,
        will_rename: Option<&FileOperationRegistrationOptions>,
    ) -> Self {
        if let Some(will_rename) = will_rename {
            self.will_rename = will_rename
                .filters
                .iter()
                .filter_map(|filter| filter.try_into().log_err())
                .collect();
        }
        self
    }

    fn should_send_did_rename(&self, path: &str, is_dir: bool) -> bool {
        self.did_rename.iter().any(|pred| pred.eval(path, is_dir))
    }
    fn should_send_will_rename(&self, path: &str, is_dir: bool) -> bool {
        self.will_rename.iter().any(|pred| pred.eval(path, is_dir))
    }
}

impl TryFrom<&FileOperationFilter> for RenameActionPredicate {
    type Error = globset::Error;
    fn try_from(ops: &FileOperationFilter) -> Result<Self, globset::Error> {
        Ok(Self {
            kind: ops.pattern.matches.clone(),
            glob: GlobBuilder::new(&ops.pattern.glob)
                .case_insensitive(
                    ops.pattern
                        .options
                        .as_ref()
                        .is_some_and(|ops| ops.ignore_case.unwrap_or(false)),
                )
                .build()?
                .compile_matcher(),
        })
    }
}
struct RenameActionPredicate {
    glob: GlobMatcher,
    kind: Option<FileOperationPatternKind>,
}

impl RenameActionPredicate {
    // Returns true if language server should be notified
    fn eval(&self, path: &str, is_dir: bool) -> bool {
        self.kind.as_ref().is_none_or(|kind| {
            let expected_kind = if is_dir {
                FileOperationPatternKind::Folder
            } else {
                FileOperationPatternKind::File
            };
            kind == &expected_kind
        }) && self.glob.is_match(path)
    }
}

#[derive(Default)]
struct LanguageServerWatchedPaths {
    worktree_paths: HashMap<WorktreeId, LazyGlobSet>,
    abs_paths: HashMap<Arc<Path>, (LazyGlobSet, Task<()>)>,
}

#[derive(Default)]
struct LazyGlobSet {
    /// Globs keyed by registration ID.
    globs: HashMap<String, Vec<Glob>>,
    /// Compiled from `globs`, lazily on `is_match`. `None` when stale.
    compiled: Option<GlobSet>,
}

impl LazyGlobSet {
    fn add(&mut self, registration_id: &str, glob: Glob) {
        self.globs
            .entry(registration_id.to_string())
            .or_default()
            .push(glob);
        self.compiled = None;
    }

    fn remove(&mut self, registration_id: &str) {
        if self.globs.remove(registration_id).is_some() {
            self.compiled = None;
        }
    }

    fn is_empty(&self) -> bool {
        self.globs.is_empty()
    }

    fn is_match<P: AsRef<Path>>(&mut self, path: P) -> bool {
        let compiled = self.compiled.get_or_insert_with(|| {
            let mut builder = GlobSetBuilder::new();
            for glob in self.globs.values().flatten() {
                builder.add(glob.clone());
            }
            builder.build().log_err().unwrap_or_default()
        });
        compiled.is_match(path)
    }
}

impl LanguageServerWatchedPaths {
    fn spawn_abs_path_watcher(
        abs_path: Arc<Path>,
        fs: Arc<dyn Fs>,
        language_server_id: LanguageServerId,
        cx: &mut Context<LspStore>,
    ) -> Task<()> {
        let lsp_store = cx.weak_entity();
        const LSP_ABS_PATH_OBSERVE: Duration = Duration::from_millis(100);

        cx.spawn({
            async move |_, cx| {
                maybe!(async move {
                    let mut push_updates = cx
                        .background_spawn({
                            let abs_path = abs_path.clone();
                            async move { fs.watch(&abs_path, LSP_ABS_PATH_OBSERVE).await }
                        })
                        .await;
                    while let Some(update) = push_updates.0.next().await {
                        let action = lsp_store
                            .update(cx, |this, _| {
                                let Some(local) = this.as_local_mut() else {
                                    return ControlFlow::Break(());
                                };
                                let Some(watcher) = local
                                    .language_server_watched_paths
                                    .get_mut(&language_server_id)
                                else {
                                    return ControlFlow::Break(());
                                };
                                let Some((globs, _)) = watcher.abs_paths.get_mut(&abs_path) else {
                                    return ControlFlow::Break(());
                                };
                                let matching_entries = update
                                    .into_iter()
                                    .filter(|event| globs.is_match(&event.path))
                                    .collect::<Vec<_>>();
                                this.lsp_notify_abs_paths_changed(
                                    language_server_id,
                                    matching_entries,
                                );
                                ControlFlow::Continue(())
                            })
                            .ok()?;

                        if action.is_break() {
                            break;
                        }
                    }
                    Some(())
                })
                .await;
            }
        })
    }
}

struct LspBufferSnapshot {
    version: i32,
    snapshot: TextBufferSnapshot,
}

/// A prompt requested by LSP server.
#[derive(Clone, Debug)]
pub struct LanguageServerPromptRequest {
    pub id: usize,
    pub level: PromptLevel,
    pub message: String,
    pub actions: Vec<MessageActionItem>,
    pub lsp_name: String,
    pub(crate) response_channel: async_channel::Sender<MessageActionItem>,
}

impl LanguageServerPromptRequest {
    pub fn new(
        level: PromptLevel,
        message: String,
        actions: Vec<MessageActionItem>,
        lsp_name: String,
        response_channel: async_channel::Sender<MessageActionItem>,
    ) -> Self {
        let id = NEXT_PROMPT_REQUEST_ID.fetch_add(1, atomic::Ordering::AcqRel);
        LanguageServerPromptRequest {
            id,
            level,
            message,
            actions,
            lsp_name,
            response_channel,
        }
    }
    pub async fn respond(self, index: usize) -> Option<()> {
        if let Some(response) = self.actions.into_iter().nth(index) {
            self.response_channel.send(response).await.ok()
        } else {
            None
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test(
        level: PromptLevel,
        message: String,
        actions: Vec<MessageActionItem>,
        lsp_name: String,
    ) -> Self {
        let (tx, _rx) = async_channel::unbounded();
        LanguageServerPromptRequest::new(level, message, actions, lsp_name, tx)
    }
}
impl PartialEq for LanguageServerPromptRequest {
    fn eq(&self, other: &Self) -> bool {
        self.message == other.message && self.actions == other.actions
    }
}

#[derive(Clone, Debug)]
pub struct LanguageServerShowDocumentRequest {
    pub uri: lsp::Uri,
    pub external: bool,
    pub take_focus: bool,
    pub selection: Option<lsp::Range>,
    pub(crate) response_channel: async_channel::Sender<bool>,
}

impl LanguageServerShowDocumentRequest {
    pub fn respond(self, success: bool) {
        self.response_channel.try_send(success).ok();
    }
}

impl PartialEq for LanguageServerShowDocumentRequest {
    fn eq(&self, other: &Self) -> bool {
        self.uri == other.uri
            && self.external == other.external
            && self.take_focus == other.take_focus
            && self.selection == other.selection
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LanguageServerLogType {
    Log(MessageType),
    Trace {
        verbose_info: Option<String>,
    },
    Rpc {
        received: bool,
        elapsed: Option<Duration>,
    },
}

impl LanguageServerLogType {
    pub fn to_proto(&self) -> proto::language_server_log::LogType {
        match self {
            Self::Log(log_type) => {
                use proto::log_message::LogLevel;
                let level = match *log_type {
                    MessageType::ERROR => LogLevel::Error,
                    MessageType::WARNING => LogLevel::Warning,
                    MessageType::INFO => LogLevel::Info,
                    MessageType::LOG => LogLevel::Log,
                    other => {
                        log::warn!("Unknown lsp log message type: {other:?}");
                        LogLevel::Log
                    }
                };
                proto::language_server_log::LogType::Log(proto::LogMessage {
                    level: level as i32,
                })
            }
            Self::Trace { verbose_info } => {
                proto::language_server_log::LogType::Trace(proto::TraceMessage {
                    verbose_info: verbose_info.to_owned(),
                })
            }
            Self::Rpc { received, elapsed } => {
                let kind = if *received {
                    proto::rpc_message::Kind::Received
                } else {
                    proto::rpc_message::Kind::Sent
                };
                let kind = kind as i32;
                let elapsed_nanos =
                    elapsed.map(|elapsed| u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
                proto::language_server_log::LogType::Rpc(proto::RpcMessage {
                    kind,
                    elapsed_nanos,
                })
            }
        }
    }

    pub fn from_proto(log_type: proto::language_server_log::LogType) -> Self {
        use proto::log_message::LogLevel;
        use proto::rpc_message;
        match log_type {
            proto::language_server_log::LogType::Log(message_type) => Self::Log(
                match LogLevel::try_from(message_type.level)
                    .ok()
                    .unwrap_or(LogLevel::Log)
                {
                    LogLevel::Error => MessageType::ERROR,
                    LogLevel::Warning => MessageType::WARNING,
                    LogLevel::Info => MessageType::INFO,
                    LogLevel::Log => MessageType::LOG,
                },
            ),
            proto::language_server_log::LogType::Trace(trace_message) => Self::Trace {
                verbose_info: trace_message.verbose_info,
            },
            proto::language_server_log::LogType::Rpc(message) => Self::Rpc {
                received: match rpc_message::Kind::try_from(message.kind)
                    .ok()
                    .unwrap_or(rpc_message::Kind::Received)
                {
                    rpc_message::Kind::Received => true,
                    rpc_message::Kind::Sent => false,
                },
                elapsed: message.elapsed_nanos.map(Duration::from_nanos),
            },
        }
    }
}

pub struct WorkspaceRefreshTask {
    refresh_tx: mpsc::Sender<Option<oneshot::Sender<bool>>>,
    progress_tx: mpsc::Sender<()>,
    current_request_token: Option<String>,
    #[allow(dead_code)]
    task: Task<()>,
}

pub enum LanguageServerState {
    Starting {
        startup: Task<Option<Arc<LanguageServer>>>,
        /// List of language servers that will be added to the workspace once it's initialization completes.
        pending_workspace_folders: Arc<Mutex<BTreeSet<Uri>>>,
    },

    Running {
        adapter: Arc<CachedLspAdapter>,
        server: Arc<LanguageServer>,
        simulate_disk_based_diagnostics_completion: Option<Task<()>>,
        workspace_diagnostics_refresh_tasks: HashMap<Option<String>, WorkspaceRefreshTask>,
    },
}

impl LanguageServerState {
    fn add_workspace_folder(&self, uri: Uri) {
        match self {
            LanguageServerState::Starting {
                pending_workspace_folders,
                ..
            } => {
                pending_workspace_folders.lock().insert(uri);
            }
            LanguageServerState::Running { server, .. } => {
                server.add_workspace_folder(uri);
            }
        }
    }
    fn _remove_workspace_folder(&self, uri: Uri) {
        match self {
            LanguageServerState::Starting {
                pending_workspace_folders,
                ..
            } => {
                pending_workspace_folders.lock().remove(&uri);
            }
            LanguageServerState::Running { server, .. } => server.remove_workspace_folder(uri),
        }
    }
}

impl std::fmt::Debug for LanguageServerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LanguageServerState::Starting { .. } => {
                f.debug_struct("LanguageServerState::Starting").finish()
            }
            LanguageServerState::Running { .. } => {
                f.debug_struct("LanguageServerState::Running").finish()
            }
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct LanguageServerProgress {
    pub is_disk_based_diagnostics_progress: bool,
    pub is_cancellable: bool,
    pub title: Option<String>,
    pub message: Option<String>,
    pub percentage: Option<usize>,
    #[serde(skip_serializing)]
    pub last_update_at: Instant,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize)]
pub struct DiagnosticSummary {
    pub error_count: usize,
    pub warning_count: usize,
}

impl DiagnosticSummary {
    pub fn new<'a, T: 'a>(diagnostics: impl IntoIterator<Item = &'a DiagnosticEntry<T>>) -> Self {
        let mut this = Self {
            error_count: 0,
            warning_count: 0,
        };

        for entry in diagnostics {
            if entry.diagnostic.is_primary {
                match entry.diagnostic.severity {
                    DiagnosticSeverity::ERROR => this.error_count += 1,
                    DiagnosticSeverity::WARNING => this.warning_count += 1,
                    _ => {}
                }
            }
        }

        this
    }

    pub fn is_empty(&self) -> bool {
        self.error_count == 0 && self.warning_count == 0
    }

    pub fn to_proto(
        self,
        language_server_id: LanguageServerId,
        path: &RelPath,
    ) -> proto::DiagnosticSummary {
        proto::DiagnosticSummary {
            path: path.as_unix_str().to_owned(),
            language_server_id: language_server_id.0 as u64,
            error_count: self.error_count as u32,
            warning_count: self.warning_count as u32,
        }
    }
}

#[derive(Clone, Debug)]
pub enum CompletionDocumentation {
    /// There is no documentation for this completion.
    Undocumented,
    /// A single line of documentation.
    SingleLine(SharedString),
    /// Multiple lines of plain text documentation.
    MultiLinePlainText(SharedString),
    /// Markdown documentation.
    MultiLineMarkdown(SharedString),
    /// Markdown displayed as a noninteractive label.
    NonInteractiveMarkdown(SharedString),
    /// Both single line and multiple lines of plain text documentation.
    SingleLineAndMultiLinePlainText {
        single_line: SharedString,
        plain_text: Option<SharedString>,
    },
}

impl CompletionDocumentation {
    #[cfg(any(test, feature = "test-support"))]
    pub fn text(&self) -> SharedString {
        match self {
            CompletionDocumentation::Undocumented => "".into(),
            CompletionDocumentation::SingleLine(s) => s.clone(),
            CompletionDocumentation::MultiLinePlainText(s) => s.clone(),
            CompletionDocumentation::MultiLineMarkdown(s)
            | CompletionDocumentation::NonInteractiveMarkdown(s) => s.clone(),
            CompletionDocumentation::SingleLineAndMultiLinePlainText { single_line, .. } => {
                single_line.clone()
            }
        }
    }
}

impl From<lsp::Documentation> for CompletionDocumentation {
    fn from(docs: lsp::Documentation) -> Self {
        match docs {
            lsp::Documentation::String(text) => {
                if text.lines().count() <= 1 {
                    CompletionDocumentation::SingleLine(text.trim().to_string().into())
                } else {
                    CompletionDocumentation::MultiLinePlainText(text.into())
                }
            }

            lsp::Documentation::MarkupContent(lsp::MarkupContent { kind, value }) => match kind {
                lsp::MarkupKind::PlainText => {
                    if value.lines().count() <= 1 {
                        CompletionDocumentation::SingleLine(value.into())
                    } else {
                        CompletionDocumentation::MultiLinePlainText(value.into())
                    }
                }

                lsp::MarkupKind::Markdown => {
                    CompletionDocumentation::MultiLineMarkdown(value.into())
                }
            },
        }
    }
}

pub enum ResolvedHint {
    Resolved(InlayHint),
    Resolving(Shared<Task<Option<InlayHint>>>),
}

pub fn glob_literal_prefix(glob: &Path) -> PathBuf {
    glob.components()
        .take_while(|component| match component {
            path::Component::Normal(part) => !part.to_string_lossy().contains(['*', '?', '{', '}']),
            _ => true,
        })
        .collect()
}

pub fn language_server_settings<'a>(
    delegate: &'a dyn LspAdapterDelegate,
    language: &LanguageServerName,
    cx: &'a App,
) -> Option<&'a LspSettings> {
    language_server_settings_for(
        SettingsLocation {
            worktree_id: delegate.worktree_id(),
            path: RelPath::empty(),
        },
        language,
        cx,
    )
}

pub fn language_server_settings_for<'a>(
    location: SettingsLocation<'a>,
    language: &LanguageServerName,
    cx: &'a App,
) -> Option<&'a LspSettings> {
    ProjectSettings::get(Some(location), cx).lsp.get(language)
}

pub struct LocalLspAdapterDelegate {
    lsp_store: WeakEntity<LspStore>,
    worktree: worktree::Snapshot,
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    background_executor: BackgroundExecutor,
    language_registry: Arc<LanguageRegistry>,
    load_shell_env_task: Shared<Task<Option<HashMap<String, String>>>>,
}

impl LocalLspAdapterDelegate {
    pub fn new(
        language_registry: Arc<LanguageRegistry>,
        environment: &Entity<ProjectEnvironment>,
        lsp_store: WeakEntity<LspStore>,
        worktree: &Entity<Worktree>,
        http_client: Arc<dyn HttpClient>,
        fs: Arc<dyn Fs>,
        cx: &mut App,
    ) -> Arc<Self> {
        let load_shell_env_task =
            environment.update(cx, |env, cx| env.worktree_environment(worktree.clone(), cx));

        Arc::new(Self {
            lsp_store,
            worktree: worktree.read(cx).snapshot(),
            fs,
            http_client,
            background_executor: cx.background_executor().clone(),
            language_registry,
            load_shell_env_task,
        })
    }

    pub fn from_local_lsp(
        local: &LocalLspStore,
        worktree: &Entity<Worktree>,
        cx: &mut App,
    ) -> Arc<Self> {
        Self::new(
            local.languages.clone(),
            &local.environment,
            local.weak.clone(),
            worktree,
            local.http_client.clone(),
            local.fs.clone(),
            cx,
        )
    }
}

#[async_trait]
impl LspAdapterDelegate for LocalLspAdapterDelegate {
    fn show_notification(&self, message: &str, cx: &mut App) {
        self.lsp_store
            .update(cx, |_, cx| {
                cx.emit(LspStoreEvent::Notification(message.to_owned()))
            })
            .ok();
    }

    fn http_client(&self) -> Arc<dyn HttpClient> {
        self.http_client.clone()
    }

    fn background_executor(&self) -> &BackgroundExecutor {
        &self.background_executor
    }

    fn worktree_id(&self) -> WorktreeId {
        self.worktree.id()
    }

    fn worktree_root_path(&self) -> &Path {
        self.worktree.abs_path().as_ref()
    }

    fn resolve_relative_path(&self, path: PathBuf) -> PathBuf {
        self.worktree.resolve_relative_path(path)
    }

    async fn shell_env(&self) -> HashMap<String, String> {
        let task = self.load_shell_env_task.clone();
        task.await.unwrap_or_default()
    }

    async fn npm_package_installed_version(
        &self,
        package_name: &str,
    ) -> Result<Option<(PathBuf, Version)>> {
        let local_package_directory = self.worktree_root_path();
        let node_modules_directory = local_package_directory.join("node_modules");

        if let Some(version) =
            read_package_installed_version(node_modules_directory.clone(), package_name).await?
        {
            return Ok(Some((node_modules_directory, version)));
        }
        let Some(npm) = self.which("npm".as_ref()).await else {
            log::warn!(
                "Failed to find npm executable for {:?}",
                local_package_directory
            );
            return Ok(None);
        };

        let env = self.shell_env().await;
        let output = util::command::new_command(&npm)
            .args(["root", "-g"])
            .envs(env)
            .current_dir(local_package_directory)
            .output()
            .await?;
        let global_node_modules =
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string());

        if let Some(version) =
            read_package_installed_version(global_node_modules.clone(), package_name).await?
        {
            return Ok(Some((global_node_modules, version)));
        }
        return Ok(None);
    }

    async fn which(&self, command: &OsStr) -> Option<PathBuf> {
        let mut worktree_abs_path = self.worktree_root_path().to_path_buf();
        if self.fs.is_file(&worktree_abs_path).await {
            worktree_abs_path.pop();
        }

        let env = self.shell_env().await;

        let shell_path = env.get("PATH").cloned();

        which::which_in(command, shell_path.as_ref(), worktree_abs_path).ok()
    }

    async fn try_exec(&self, command: LanguageServerBinary) -> Result<()> {
        let mut working_dir = self.worktree_root_path().to_path_buf();
        if self.fs.is_file(&working_dir).await {
            working_dir.pop();
        }
        let output = util::command::new_command(&command.path)
            .args(command.arguments)
            .envs(command.env.clone().unwrap_or_default())
            .current_dir(working_dir)
            .output()
            .await?;

        anyhow::ensure!(
            output.status.success(),
            "{}, stdout: {:?}, stderr: {:?}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn status_source_id(&self) -> gpui::EntityId {
        self.lsp_store.entity_id()
    }

    fn update_status(&self, server_name: LanguageServerName, status: language::BinaryStatus) {
        self.language_registry.update_lsp_binary_status_for_entity(
            self.status_source_id(),
            server_name,
            status,
        );
    }

    fn registered_lsp_adapters(&self) -> Vec<Arc<dyn LspAdapter>> {
        self.language_registry
            .all_lsp_adapters()
            .into_iter()
            .map(|adapter| adapter.adapter.clone() as Arc<dyn LspAdapter>)
            .sorted_by_key(|adapter| adapter.name())
            .collect()
    }

    async fn language_server_download_dir(&self, name: &LanguageServerName) -> Option<Arc<Path>> {
        let dir = self.language_registry.language_server_download_dir(name)?;
        smol::fs::create_dir_all(&dir)
            .await
            .context("failed to create container directory")
            .log_err()?;
        Some(dir)
    }

    async fn read_text_file(&self, path: &RelPath) -> Result<String> {
        let entry = self
            .worktree
            .entry_for_path(path)
            .with_context(|| format!("no worktree entry for path {path:?}"))?;
        let abs_path = self.worktree.absolutize(&entry.path);
        self.fs.load(&abs_path).await
    }
}

async fn populate_labels_for_symbols(
    symbols: Vec<CoreSymbol>,
    language_registry: &Arc<LanguageRegistry>,
    lsp_adapter: Option<Arc<CachedLspAdapter>>,
    output: &mut Vec<Symbol>,
) {
    #[allow(clippy::mutable_key_type)]
    let mut symbols_by_language = HashMap::<Option<Arc<Language>>, Vec<CoreSymbol>>::default();

    let mut unknown_paths = BTreeSet::<Arc<str>>::new();
    for symbol in symbols {
        let Some(file_name) = symbol.path.file_name() else {
            continue;
        };
        let language = language_registry
            .load_language_for_file_path(Path::new(file_name))
            .await
            .ok()
            .or_else(|| {
                unknown_paths.insert(file_name.into());
                None
            });
        symbols_by_language
            .entry(language)
            .or_default()
            .push(symbol);
    }

    for unknown_path in unknown_paths {
        log::info!("no language found for symbol in file {unknown_path:?}");
    }

    let mut label_params = Vec::new();
    for (language, mut symbols) in symbols_by_language {
        label_params.clear();
        label_params.extend(symbols.iter_mut().map(|symbol| language::Symbol {
            name: mem::take(&mut symbol.name),
            kind: symbol.kind,
            container_name: symbol.container_name.take(),
        }));

        let mut labels = Vec::new();
        if let Some(language) = language {
            let lsp_adapter = lsp_adapter.clone().or_else(|| {
                language_registry
                    .lsp_adapters(&language.name())
                    .first()
                    .cloned()
            });
            if let Some(lsp_adapter) = lsp_adapter {
                labels = lsp_adapter
                    .labels_for_symbols(&label_params, &language)
                    .await
                    .log_err()
                    .unwrap_or_default();
            }
        }

        for (
            (
                symbol,
                language::Symbol {
                    name,
                    container_name,
                    ..
                },
            ),
            label,
        ) in symbols
            .into_iter()
            .zip(label_params.drain(..))
            .zip(labels.into_iter().chain(iter::repeat(None)))
        {
            output.push(Symbol {
                language_server_name: symbol.language_server_name,
                source_worktree_id: symbol.source_worktree_id,
                source_language_server_id: symbol.source_language_server_id,
                path: symbol.path,
                label: label.unwrap_or_else(|| CodeLabel::plain(name.clone(), None)),
                name,
                kind: symbol.kind,
                range: symbol.range,
                container_name,
            });
        }
    }
}

pub(crate) fn collapse_newlines(text: &str, separator: &str) -> String {
    text.lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .join(separator)
}

/// Converts the related information of a published diagnostic, putting the locations
/// of the document it was published for into that document's coordinates so that they
/// are converted and followed like the diagnostic's own range.
fn related_information_from_lsp(
    diagnostic: &lsp::Diagnostic,
    document_uri: &lsp::Uri,
) -> Option<Arc<[RelatedInformation<Unclipped<PointUtf16>>]>> {
    let infos = diagnostic.related_information.as_ref()?;
    if infos.is_empty() {
        return None;
    }
    Some(
        infos
            .iter()
            .map(|info| RelatedInformation {
                location: if &info.location.uri == document_uri {
                    RelatedLocation::InBuffer(range_from_lsp(info.location.range))
                } else {
                    RelatedLocation::InAnotherFile(info.location.clone())
                },
                message: info.message.clone(),
            })
            .collect(),
    )
}

/// Returns `None` when the server does not want `didSave` for the buffer, otherwise whether
/// the notification should include the buffer's text.
fn did_save_include_text_for_buffer(
    local: &LocalLspStore,
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    server: &LanguageServer,
    cx: &App,
) -> Option<bool> {
    fn save_options(
        capabilities: &lsp::ServerCapabilities,
    ) -> Option<&lsp::TextDocumentSyncSaveOptions> {
        match capabilities.text_document_sync.as_ref()? {
            lsp::TextDocumentSyncCapability::Options(options) => options.save.as_ref(),
            // We do not have any save info. Kind affects didChange only.
            lsp::TextDocumentSyncCapability::Kind(_) => None,
        }
    }

    let server_id = server.server_id();
    let opened_in_server = local
        .buffers_opened_in_servers
        .get(&buffer.remote_id())
        .is_some_and(|servers| servers.contains(&server_id));
    let context = document_selector_context_for_buffer(buffer, adapter, cx);
    // Later registrations take precedence over earlier ones. Registrations without a selector
    // stand for the documents the client selects for the server, like the static options.
    let registered_save_options = local
        .language_server_dynamic_registrations
        .get(&server_id)
        .and_then(|registrations| registrations.text_documents.get("textDocument/didSave"))
        .into_iter()
        .flat_map(|registrations| registrations.values())
        .filter(|registration| match registration.document_selector {
            Some(_) => document_selector_matches(registration.document_selector.as_ref(), &context),
            None => opened_in_server,
        })
        .filter_map(|registration| save_options(&registration.server_capabilities))
        .next_back();
    // Static options only cover the documents the server was opened with, while
    // registrations may select any document, like the manifests a server reloads on save.
    let save_options = match registered_save_options {
        Some(save_options) => save_options,
        None if opened_in_server => {
            save_options(local.initial_server_capabilities.get(&server_id)?)?
        }
        None => return None,
    };
    match save_options {
        // Server wants didSave but didn't specify includeText.
        lsp::TextDocumentSyncSaveOptions::Supported(true) => Some(false),
        // Server doesn't want didSave at all.
        lsp::TextDocumentSyncSaveOptions::Supported(false) => None,
        // Server provided SaveOptions.
        lsp::TextDocumentSyncSaveOptions::SaveOptions(save_options) => {
            Some(save_options.include_text.unwrap_or(false))
        }
    }
}

fn text_document_sync_kind_for_buffer(
    local: &LocalLspStore,
    buffer: &Buffer,
    adapter: &CachedLspAdapter,
    server: &LanguageServer,
    cx: &App,
) -> Option<lsp::TextDocumentSyncKind> {
    // Later registrations take precedence over earlier ones and the static options, so
    // searching from the latest one stops at the first registration selecting the buffer.
    text_document_capabilities_for_buffer(
        local,
        "textDocument/didChange",
        buffer,
        adapter,
        server,
        cx,
    )
    .rev()
    .find_map(|capabilities| {
        match capabilities
            .server_capabilities
            .text_document_sync
            .as_ref()?
        {
            lsp::TextDocumentSyncCapability::Kind(kind) => Some(*kind),
            lsp::TextDocumentSyncCapability::Options(options) => options.change,
        }
    })
}

/// Completion items are displayed in a `UniformList`.
/// Usually, those items are single-line strings, but in LSP responses,
/// completion items `label`, `detail` and `label_details.description` may contain newlines or long spaces.
/// Many language plugins construct these items by joining these parts together, and we may use `CodeLabel::fallback_for_completion` that uses `label` at least.
/// All that may lead to a newline being inserted into resulting `CodeLabel.text`, which will force `UniformList` to bloat each entry to occupy more space,
/// breaking the completions menu presentation.
///
/// Sanitize the text to ensure there are no newlines, or, if there are some, remove them and also remove long space sequences if there were newlines.
pub fn ensure_uniform_list_compatible_label(label: &mut CodeLabel) {
    let mut new_text = String::with_capacity(label.text.len());
    let mut offset_map = vec![0; label.text.len() + 1];
    let mut last_char_was_space = false;
    let mut new_idx = 0;
    let chars = label.text.char_indices().fuse();
    let mut newlines_removed = false;

    for (idx, c) in chars {
        offset_map[idx] = new_idx;

        match c {
            '\r' | '\n' if last_char_was_space => {
                newlines_removed = true;
            }
            '\t' | ' ' if last_char_was_space => {}
            '\r' | '\n' if !last_char_was_space => {
                new_text.push(' ');
                new_idx += 1;
                last_char_was_space = true;
                newlines_removed = true;
            }
            ' ' | '\t' => {
                new_text.push(' ');
                new_idx += 1;
                last_char_was_space = true;
            }
            _ => {
                new_text.push(c);
                new_idx += c.len_utf8();
                last_char_was_space = false;
            }
        }
    }
    offset_map[label.text.len()] = new_idx;

    // Only modify the label if newlines were removed.
    if !newlines_removed {
        return;
    }

    let last_index = new_idx;
    let mut run_ranges_errors = Vec::new();
    label.runs.retain_mut(|(range, _)| {
        match offset_map.get(range.start) {
            Some(&start) => range.start = start,
            None => {
                run_ranges_errors.push(range.clone());
                return false;
            }
        }

        match offset_map.get(range.end) {
            Some(&end) => range.end = end,
            None => {
                run_ranges_errors.push(range.clone());
                range.end = last_index;
            }
        }
        true
    });
    if !run_ranges_errors.is_empty() {
        log::error!(
            "Completion label has errors in its run ranges: {run_ranges_errors:?}, label text: {}",
            label.text
        );
    }

    let mut wrong_filter_range = None;
    if label.filter_range == (0..label.text.len()) {
        label.filter_range = 0..new_text.len();
    } else {
        let mut original_filter_range = Some(label.filter_range.clone());
        match offset_map.get(label.filter_range.start) {
            Some(&start) => label.filter_range.start = start,
            None => {
                wrong_filter_range = original_filter_range.take();
                label.filter_range.start = last_index;
            }
        }

        match offset_map.get(label.filter_range.end) {
            Some(&end) => label.filter_range.end = end,
            None => {
                wrong_filter_range = original_filter_range.take();
                label.filter_range.end = last_index;
            }
        }
    }
    if let Some(wrong_filter_range) = wrong_filter_range {
        log::error!(
            "Completion label has an invalid filter range: {wrong_filter_range:?}, label text: {}",
            label.text
        );
    }

    label.text = new_text;
}

/// A code action's command that is running to format a buffer. It's the context of the command's
/// request, so the server's `workspace/applyEdit` requests get it while the command is pending.
struct FormattingCommand {
    edits: Arc<FormattingCommandEdits>,
    /// Lets formatting wait for the requests that hold the command.
    _finished: barrier::Sender,
}

/// The edits to `buffer` that a server makes while a format's command is pending. They're checked
/// against these versions rather than the formatting transaction, because a host forgets that when
/// a client's format times out, but the command can still send edits.
struct FormattingCommandEdits {
    buffer: WeakEntity<Buffer>,
    formatting_transaction_id: text::TransactionId,
    /// The buffer's version after the last formatting edit.
    formatted_version: Mutex<Global>,
    /// The buffer's version after the last edit that can be for the format or a user's command.
    edited_version: Mutex<Global>,
    /// How many of the server's edits count as the format's. One of several can be a late edit of a
    /// quick fix.
    edit_count: AtomicUsize,
}

/// The context of a command that isn't part of a format, such as a quick fix's. While it's pending,
/// the server's edits can be for it, so they don't extend a formatting transaction, and the command
/// that finishes first takes them. Every such command that can edit buffers needs this context.
/// Without it, and after the command was answered or cancelled, its edits count as the format's. A
/// host isn't told that a client cancelled a command, so there it's pending until it's answered or
/// times out.
struct UserCommand;

impl FormattingCommandEdits {
    /// Fails if a server's `edits` can't apply while the commands are pending, because they can be
    /// a format's and would overwrite new text.
    fn check(
        command_edits: &[Arc<Self>],
        user_command_pending: bool,
        buffer: &Entity<Buffer>,
        edits: &[Edit],
        cx: &App,
    ) -> anyhow::Result<()> {
        let command_edits = command_edits.iter().filter(|edits| edits.buffer == *buffer);
        let command_edits = command_edits.collect::<Vec<_>>();
        // Two commands for a buffer are live only when a dropped format's command hasn't been
        // answered. Its late edits must not join the newer format, and none join while a user's
        // command is pending.
        let has_newer_format = command_edits.len() > 1 && !user_command_pending;
        let buffer = buffer.read(cx);
        let mut outdated = command_edits.iter();
        if has_newer_format || outdated.any(|edits| edits.is_outdated(buffer, user_command_pending))
        {
            log::info!("Buffer edited while formatting, skipping a server's edits");
            anyhow::bail!(EditedWhileFormatting);
        }
        // The editor applies snippet edits, so they can't join the formatting transaction.
        let is_snippet = |edit: &Edit| matches!(edit, Edit::Snippet(_));
        anyhow::ensure!(
            command_edits.is_empty() || user_command_pending || !edits.iter().any(is_snippet),
            "Snippet edits are not supported during formatting"
        );
        Ok(())
    }

    /// Whether something else edited the buffer, so that a server's edit can overwrite new text.
    /// While a user's command is pending, that doesn't include the edits that can be for it.
    fn is_outdated(&self, buffer: &Buffer, user_command_pending: bool) -> bool {
        let version = if user_command_pending {
            &self.edited_version
        } else {
            &self.formatted_version
        };
        buffer.version().changed_since(&version.lock())
    }

    /// Records an edit that was applied, and returns whether it's now part of the formatting
    /// transaction.
    fn record(
        &self,
        transaction: &Transaction,
        buffer: &mut Buffer,
        user_command_pending: bool,
    ) -> bool {
        let mut version = self.edited_version.lock();
        for edit_id in &transaction.edit_ids {
            version.observe(*edit_id);
        }
        if user_command_pending {
            return false;
        }
        self.edit_count.fetch_add(1, atomic::Ordering::SeqCst);
        *self.formatted_version.lock() = version.clone();
        let formatting_transaction_id = self.formatting_transaction_id;
        let extends = buffer.get_transaction(formatting_transaction_id).is_some();
        if extends {
            buffer.merge_transactions(transaction.id, formatting_transaction_id);
        }
        extends
    }
}

impl FormattingCommand {
    /// Drops the commands whose files aren't among `paths`, so that formatting doesn't wait for
    /// edits to other files. The server can name a file by another path, such as a symlink's.
    async fn retain_affected(
        commands: &mut Vec<Arc<Self>>,
        paths: Vec<PathBuf>,
        fs: Arc<dyn Fs>,
        cx: AsyncApp,
    ) {
        if commands.is_empty() {
            return;
        }
        let fs = fs.as_ref();
        let resolve = |path: PathBuf| async move {
            let resolved = canonicalize_existing_prefix(&path, fs).await.log_err();
            // The file system can ignore case.
            let path = resolved.unwrap_or(path).into_os_string();
            PathBuf::from(path.to_ascii_lowercase())
        };
        let edited_paths = join_all(paths.into_iter().map(resolve)).await;
        for command in mem::take(commands) {
            let path = command.edits.buffer.read_with(&cx, |buffer, cx| {
                Some(buffer.file()?.as_local()?.abs_path(cx))
            });
            let Ok(Some(path)) = path else { continue };
            let path = resolve(path).await;
            // Moving or deleting a directory affects the files in it.
            if edited_paths.iter().any(|edited| path.starts_with(edited)) {
                commands.push(command);
            }
        }
    }
}

/// The files that `edit` changes, creates, moves, or deletes.
fn edited_paths(edit: &lsp::WorkspaceEdit) -> Vec<PathBuf> {
    let mut uris = Vec::from_iter(edit.changes.iter().flat_map(|changes| changes.keys()));
    match &edit.document_changes {
        Some(lsp::DocumentChanges::Edits(edits)) => {
            uris.extend(edits.iter().map(|edit| &edit.text_document.uri));
        }
        Some(lsp::DocumentChanges::Operations(operations)) => {
            for operation in operations {
                match operation {
                    lsp::DocumentChangeOperation::Edit(edit) => uris.push(&edit.text_document.uri),
                    lsp::DocumentChangeOperation::Op(lsp::ResourceOp::Create(create)) => {
                        uris.push(&create.uri);
                    }
                    lsp::DocumentChangeOperation::Op(lsp::ResourceOp::Rename(rename)) => {
                        uris.extend([&rename.old_uri, &rename.new_uri]);
                    }
                    lsp::DocumentChangeOperation::Op(lsp::ResourceOp::Delete(delete)) => {
                        uris.push(&delete.uri);
                    }
                }
            }
        }
        None => {}
    }
    let paths = uris.into_iter().filter_map(|uri| uri.to_file_path().ok());
    paths.unique().collect()
}

/// The edits that formatting made, and its first failure. A failure doesn't undo the edits.
#[derive(Default)]
pub struct FormattedBuffers {
    pub transaction: ProjectTransaction,
    pub error: Option<anyhow::Error>,
}

/// Indicates that a formatting edit was skipped because the buffer was edited during formatting.
#[derive(Debug)]
struct EditedWhileFormatting;

impl std::fmt::Display for EditedWhileFormatting {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Buffer edited while formatting. Aborting")
    }
}

/// Resolves after `timeout`, or never if there is none.
fn optional_timer(
    timeout: Option<Duration>,
    executor: &BackgroundExecutor,
) -> impl FusedFuture<Output = ()> + Unpin + use<> {
    let timer = match timeout {
        Some(timeout) => executor.timer(timeout).left_future(),
        None => future::pending().right_future(),
    };
    timer.fuse()
}

/// The rows that formatting a selection may touch.
fn selected_rows(range: &Range<Anchor>, buffer: &text::BufferSnapshot) -> Range<u32> {
    let start = range.start.to_point(buffer);
    let end = range.end.to_point(buffer);
    // A selection ending at column 0 of a row only includes that row's
    // preceding line break, not its content, so it shouldn't be trimmed.
    let end_row = if end.column == 0 && end.row > start.row {
        end.row
    } else {
        end.row + 1
    };
    start.row..end_row
}

/// Drops the selections that were edited since `version`, or whose rows were, because they can now
/// span rows that weren't selected. For example, a selection moves to the next row when its row is
/// deleted.
fn retain_unedited_ranges(
    ranges: &mut Vec<Range<Anchor>>,
    version: &clock::Global,
    buffer: &text::BufferSnapshot,
) {
    let edits = Vec::from_iter(buffer.anchored_edits_since::<Point>(version));
    let old_text = buffer.rope_for_version(version);
    ranges.retain(|range| {
        // A guest that predates `buffer_versions` can select text that hasn't arrived.
        if !buffer.can_resolve(&range.start) || !buffer.can_resolve(&range.end) {
            return false;
        }
        let rows = selected_rows(range, buffer);
        edits.iter().all(|(edit, edited_range)| {
            if edited_range.end.cmp(&range.start, buffer).is_le() {
                let whole_rows = edit.old.end.column == 0 && edit.new.end.column == 0;
                edit.new.end.row < rows.start || whole_rows
            } else {
                let (old_start, new_start) = (edit.old.start, edit.new.start);
                let whole_rows = old_start.column == old_text.line_len(old_start.row)
                    && new_start.column == buffer.line_len(new_start.row);
                edited_range.start.cmp(&range.end, buffer).is_ge()
                    && (new_start.row >= rows.end || whole_rows)
            }
        })
    });
}

/// Apply edits to the buffer that will become part of the formatting transaction.
/// Fails with [`EditedWhileFormatting`] if the buffer was edited since that transaction started.
fn extend_formatting_transaction(
    buffer: &FormattableBuffer,
    formatting_transaction_id: text::TransactionId,
    cx: &mut AsyncApp,
    operation: impl FnOnce(&mut Buffer, &mut Context<Buffer>),
) -> anyhow::Result<()> {
    buffer.handle.update(cx, |buffer, cx| {
        let last_transaction_id = buffer.peek_undo_stack().map(|t| t.transaction_id());
        let transaction = buffer.get_transaction(formatting_transaction_id);
        // Other replicas' edits skip the undo stack and show only in the version.
        let edited = last_transaction_id != Some(formatting_transaction_id)
            || transaction.is_none_or(|transaction| {
                let mut formatted_version = transaction.start.clone();
                for edit_id in &transaction.edit_ids {
                    formatted_version.observe(*edit_id);
                }
                buffer.version().changed_since(&formatted_version)
            });
        if edited {
            log::info!("Buffer edited while formatting, skipping the rest of the formatting");
            anyhow::bail!(EditedWhileFormatting);
        }
        buffer.start_transaction();
        operation(buffer, cx);
        if let Some(transaction_id) = buffer.end_transaction(cx) {
            buffer.merge_transactions(transaction_id, formatting_transaction_id);
            // Typing in other buffers before and after this isn't grouped either.
            buffer.finalize_last_transaction();
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InlayHintLabel, InlayHintTextEdits, Project};
    use fs::FakeFs;
    use futures::future;
    use gpui::TestAppContext;
    use settings::SettingsStore;
    use text::Point;

    #[test]
    fn test_retain_unedited_ranges_without_their_text() {
        let id = BufferId::new(1).unwrap();
        let host = text::Buffer::new(clock::ReplicaId::LOCAL, id, "abc\n");
        let mut guest = text::Buffer::new(clock::ReplicaId::new(1), id, "abc\n");
        guest.edit([(4..4, "new\n")]);
        let anchors = |(start, end)| guest.anchor_before(start)..guest.anchor_after(end);
        let mut ranges = Vec::from([(0, 3), (4, 7)].map(anchors));
        retain_unedited_ranges(&mut ranges, &host.version(), &host);
        assert_eq!(ranges.len(), 1);
    }

    #[gpui::test]
    async fn test_formatting_waits_for_edits_to_its_file(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let (directory, a, b) = (
            util::path!("/dir"),
            util::path!("/dir/a.rs"),
            util::path!("/dir/b.rs"),
        );
        let (link, directory_link) = (util::path!("/link.rs"), util::path!("/link"));
        let fs = FakeFs::new(cx.executor());
        let files = serde_json::json!({ "a.rs": "", "A.rs": "", "b.rs": "", "c": { "a.rs": "" } });
        fs.insert_tree(directory, files).await;
        fs.insert_symlink(link, a.into()).await;
        fs.insert_symlink(directory_link, directory.into()).await;
        let project = Project::test(fs.clone(), [directory.as_ref()], cx).await;
        let open = |path, cx: &mut TestAppContext| {
            project.update(cx, |project, cx| project.open_local_buffer(path, cx))
        };
        let buffer = open(a, cx).await.unwrap();
        let new_buffer = open(util::path!("/dir/new.rs"), cx).await.unwrap();
        let uri = |path: &str| lsp::Uri::from_file_path(path).unwrap();
        let changes = |path| lsp::WorkspaceEdit {
            changes: Some([(uri(path), Vec::new())].into_iter().collect()),
            ..Default::default()
        };
        let operation = |operation| lsp::WorkspaceEdit {
            document_changes: Some(lsp::DocumentChanges::Operations(vec![operation])),
            ..Default::default()
        };
        let resource = |resource| operation(lsp::DocumentChangeOperation::Op(resource));
        let rename = |old_path, new_path| {
            let rename = lsp::RenameFile {
                old_uri: uri(old_path),
                new_uri: uri(new_path),
                options: None,
                annotation_id: None,
            };
            resource(lsp::ResourceOp::Rename(rename))
        };
        let text_document = lsp::OptionalVersionedTextDocumentIdentifier {
            uri: uri(a),
            version: None,
        };
        let edit = lsp::TextDocumentEdit {
            text_document,
            edits: Vec::new(),
        };
        let edits = lsp::WorkspaceEdit {
            document_changes: Some(lsp::DocumentChanges::Edits(vec![edit.clone()])),
            ..Default::default()
        };
        let edit = lsp::DocumentChangeOperation::Edit(edit);
        let create = lsp::CreateFile {
            uri: uri(a),
            options: None,
            annotation_id: None,
        };
        let delete = lsp::DeleteFile {
            uri: uri(a),
            options: None,
        };
        // `new.rs` isn't on disk, and case can be ignored on this file system.
        for (buffer, edit, delays_formatting) in [
            (&buffer, changes(b), false),
            (&buffer, changes(util::path!("/dir/c/a.rs")), false),
            (&buffer, changes(util::path!("/dir/new.rs")), false),
            (&buffer, changes(link), true),
            (&buffer, changes(util::path!("/dir/A.rs")), true),
            (&buffer, edits, true),
            (&buffer, operation(edit), true),
            (&buffer, resource(lsp::ResourceOp::Create(create)), true),
            (&buffer, rename(a, b), true),
            (&buffer, rename(b, a), true),
            (&buffer, rename(directory, util::path!("/new")), true),
            (&buffer, resource(lsp::ResourceOp::Delete(delete)), true),
            (&new_buffer, changes(a), false),
            (&new_buffer, changes(util::path!("/link/new.rs")), true),
        ] {
            let (finished, _) = barrier::channel();
            let mut commands = vec![Arc::new(FormattingCommand {
                edits: Arc::new(FormattingCommandEdits {
                    buffer: buffer.downgrade(),
                    formatting_transaction_id: text::TransactionId::MIN,
                    formatted_version: Mutex::default(),
                    edited_version: Mutex::default(),
                    edit_count: AtomicUsize::default(),
                }),
                _finished: finished,
            })];
            let paths = edited_paths(&edit);
            let fs = fs.clone();
            FormattingCommand::retain_affected(&mut commands, paths, fs, cx.to_async()).await;
            assert_eq!(!commands.is_empty(), delays_formatting, "{edit:?}");
        }
    }

    #[gpui::test]
    fn test_inlay_hint_server_removal_retires_ids_and_resolves(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("x", cx));
        let position = buffer.read_with(cx, |buffer, _| buffer.anchor_after(0));
        let mut hints = cx.update(|cx| BufferInlayHints::new(&buffer, cx));
        let chunk = hints
            .applicable_chunks(&[Point::new(0, 0)..Point::new(0, 1)])
            .next()
            .expect("inlay chunk");
        let server_id = LanguageServerId(1);
        let other_server_id = LanguageServerId(2);
        let old_id = InlayId::Hint(1);
        let other_id = InlayId::Hint(2);
        let new_id = InlayId::Hint(3);
        let old_hint = inlay_hint_for_test(position, "old");
        let other_hint = inlay_hint_for_test(position, "other");
        let new_hint = inlay_hint_for_test(position, "new");
        hints.insert_new_hints(chunk, server_id, vec![(old_id, old_hint)]);
        hints.insert_new_hints(chunk, other_server_id, vec![(other_id, other_hint.clone())]);
        let cancelled = Arc::new(AtomicUsize::new(0));
        let resolve = cx.background_executor.spawn({
            let cancelled = cancelled.clone();
            async move {
                let _cancelled = defer(move || {
                    cancelled.fetch_add(1, atomic::Ordering::SeqCst);
                });
                future::pending::<Option<InlayHint>>().await
            }
        });
        hints.hint_resolves.insert(old_id, resolve.shared());
        hints
            .hint_resolves
            .insert(other_id, Task::ready(None).shared());
        cx.run_until_parked();

        hints.remove_server_data(server_id);
        hints.insert_new_hints(chunk, server_id, vec![(new_id, new_hint.clone())]);
        assert_eq!(hints.cached_hint(old_id), None);
        assert_eq!(hints.hint_for_id(old_id), None);
        assert_eq!(hints.cached_hint(new_id), Some(&new_hint));
        assert_eq!(hints.cached_hint(other_id), Some(&other_hint));
        assert_eq!(
            hints.hint_resolves.keys().copied().collect::<Vec<_>>(),
            vec![other_id]
        );
        cx.run_until_parked();
        assert_eq!(cancelled.load(atomic::Ordering::SeqCst), 1);
    }

    #[gpui::test]
    async fn test_inlay_hint_resolve_retires_task_without_losing_waiters(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let buffer = project.update(cx, |project, cx| {
            project.create_local_buffer("x", None, false, cx)
        });
        let (buffer_id, position) =
            buffer.read_with(cx, |buffer, _| (buffer.remote_id(), buffer.anchor_after(0)));
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        let id = InlayId::Hint(1);
        let server_id = LanguageServerId(1);
        let expected = inlay_hint_for_test(position, "hint");
        let (resolve, other_resolve) = lsp_store.update(cx, |lsp_store, cx| {
            let hints = &mut lsp_store.latest_lsp_data(&buffer, cx).inlay_hints;
            let chunk = hints
                .applicable_chunks(&[Point::new(0, 0)..Point::new(0, 1)])
                .next()
                .expect("inlay chunk");
            let mut hint = expected.clone();
            hint.resolve_state = ResolveState::CanResolve(server_id, None);
            hints.insert_new_hints(chunk, server_id, vec![(id, hint)]);
            let Some(ResolvedHint::Resolving(resolve)) = lsp_store.resolved_hint(buffer_id, id, cx)
            else {
                panic!("expected a pending resolve");
            };
            let Some(ResolvedHint::Resolving(other_resolve)) =
                lsp_store.resolved_hint(buffer_id, id, cx)
            else {
                panic!("expected a shared pending resolve");
            };
            assert_eq!(
                lsp_store.lsp_data[&buffer_id]
                    .inlay_hints
                    .hint_resolves
                    .len(),
                1
            );
            (resolve, other_resolve)
        });
        assert_eq!(resolve.await, Some(expected.clone()));
        assert_eq!(other_resolve.await, Some(expected.clone()));
        lsp_store.update(cx, |lsp_store, cx| {
            assert!(
                lsp_store.lsp_data[&buffer_id]
                    .inlay_hints
                    .hint_resolves
                    .is_empty()
            );
            assert_eq!(lsp_store.cached_inlay_hint(buffer_id, id), Some(&expected));
            let Some(ResolvedHint::Resolved(hint)) = lsp_store.resolved_hint(buffer_id, id, cx)
            else {
                panic!("expected a cached resolved hint");
            };
            assert_eq!(hint, expected);
        });
    }

    #[gpui::test]
    async fn test_inlay_hint_rejects_malformed_edit_anchors(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("a😀b", cx));
        let position = buffer.read_with(cx, |buffer, _| buffer.anchor_after(1));
        let other_buffer = cx.new(|cx| Buffer::local("a😀b", cx));
        let invalid_anchor = other_buffer.read_with(cx, |buffer, _| buffer.anchor_after(1));
        let mut async_cx = cx.to_async();
        for (hint_position, start, end, expected) in [
            (
                position,
                invalid_anchor,
                position,
                "invalid inlay hint text edit start anchor",
            ),
            (
                position,
                position,
                invalid_anchor,
                "invalid inlay hint text edit end anchor",
            ),
            (
                invalid_anchor,
                position,
                position,
                "invalid inlay hint position anchor",
            ),
        ] {
            let mut hint = inlay_hint_for_test(hint_position, "hint");
            hint.text_edits = Some(InlayHintTextEdits {
                edits: vec![(start..end, "replacement".to_string())],
                buffer_version: Global::new(),
            });
            let message = InlayHints::project_to_proto_hint(hint);
            InlayHints::wait_for_hints_version(
                std::slice::from_ref(&message),
                &[],
                &buffer,
                &mut async_cx,
            )
            .await
            .expect("empty versions");
            let hint = InlayHints::proto_to_project_hint(message).expect("hint payload");
            let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
            let result = InlayHints::project_to_lsp_hint(hint, &snapshot);

            assert_eq!(
                result.map(|_| ()).map_err(|error| error.to_string()),
                Err(expected.to_string()),
            );
        }
    }

    #[gpui::test]
    fn test_inlay_hint_rejects_reversed_edit_ranges(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("a😀b", cx));
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let ranges = [
            snapshot.anchor_after(5)..snapshot.anchor_before(1),
            snapshot.anchor_after(1)..snapshot.anchor_before(1),
        ];
        let version = snapshot.version().clone();
        buffer.update(cx, |buffer, cx| buffer.edit([(1..1, "x")], None, cx));
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        assert_eq!(snapshot.text(), "ax😀b");
        for range in ranges {
            let mut hint = inlay_hint_for_test(snapshot.anchor_after(1), "hint");
            hint.text_edits = Some(InlayHintTextEdits {
                edits: vec![(range, "replacement".to_string())],
                buffer_version: version.clone(),
            });
            assert_eq!(
                InlayHints::project_to_lsp_hint(hint, &snapshot)
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
                Err("reversed inlay hint text edit range".to_string()),
            );
        }
    }

    #[gpui::test]
    fn test_inlay_hint_converts_valid_edit_anchors(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("a😀b", cx));
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let mut hint = inlay_hint_for_test(snapshot.anchor_after(5), "hint");
        hint.text_edits = Some(InlayHintTextEdits {
            edits: vec![(
                snapshot.anchor_after(1)..snapshot.anchor_before(5),
                "z".to_string(),
            )],
            buffer_version: snapshot.version().clone(),
        });
        for (edit, position, start) in [
            (None, lsp::Position::new(0, 3), lsp::Position::new(0, 1)),
            (
                Some((0..0, "é")),
                lsp::Position::new(0, 4),
                lsp::Position::new(0, 2),
            ),
            (
                Some((0..0, "\n")),
                lsp::Position::new(1, 4),
                lsp::Position::new(1, 2),
            ),
            (
                Some((4..8, "")),
                lsp::Position::new(1, 2),
                lsp::Position::new(1, 2),
            ),
        ] {
            if let Some(edit) = edit {
                buffer.update(cx, |buffer, cx| buffer.edit([edit], None, cx));
            }
            let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
            let converted = InlayHints::project_to_lsp_hint(hint.clone(), &snapshot)
                .expect("valid hint anchors in a later snapshot");
            assert_eq!(converted.position, position);
            assert_eq!(
                converted.text_edits,
                Some(vec![lsp::TextEdit {
                    range: lsp::Range::new(start, position),
                    new_text: "z".to_string(),
                }])
            );
        }
    }

    #[gpui::test]
    async fn test_fetch_inlay_hints_after_buffer_edit(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            release_channel::init(Version::new(0, 0, 0), cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/the-root"),
            serde_json::json!({ "main.rs": "fn main() {}" }),
        )
        .await;
        let project = Project::test(fs, [util::path!("/the-root").as_ref()], cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(language::rust_lang());
        let (request_sender, request_receiver) = async_channel::bounded(1);
        let (response_sender, response_receiver) = async_channel::bounded(1);
        let mut fake_servers = languages.register_fake_lsp(
            "Rust",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    inlay_hint_provider: Some(lsp::OneOf::Left(true)),
                    ..lsp::ServerCapabilities::default()
                },
                initializer: Some(Box::new(move |fake_server| {
                    let request_sender = request_sender.clone();
                    let response_receiver = response_receiver.clone();
                    fake_server.set_request_handler::<lsp::request::InlayHintRequest, _, _>(
                        move |_, _| {
                            let request_sender = request_sender.clone();
                            let response_receiver = response_receiver.clone();
                            async move {
                                request_sender.send(()).await?;
                                response_receiver.recv().await?;
                                Ok(Some(
                                    [
                                        (0, 2, lsp::InlayHintKind::TYPE),
                                        (0, 3, lsp::InlayHintKind::PARAMETER),
                                        (1, 5, lsp::InlayHintKind::TYPE),
                                        (1, 12, lsp::InlayHintKind::TYPE),
                                    ]
                                    .into_iter()
                                    .map(|(row, column, kind)| lsp::InlayHint {
                                        position: lsp::Position::new(row, column),
                                        label: lsp::InlayHintLabel::String("hint".to_owned()),
                                        kind: Some(kind),
                                        text_edits: None,
                                        tooltip: None,
                                        padding_left: None,
                                        padding_right: None,
                                        data: None,
                                    })
                                    .collect(),
                                ))
                            }
                        },
                    );
                })),
                ..language::FakeLspAdapter::default()
            },
        );
        let (buffer, _lsp_handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(util::path!("/the-root/main.rs"), cx)
            })
            .await
            .expect("open buffer");
        let fake_server = fake_servers.next().await.expect("start language server");
        let server_id = fake_server.server.server_id();
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

        for (range_end, expected_offsets) in [(5, vec![4, 5]), (12, vec![4, 5, 11, 18])] {
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..buffer.len(), "fn main() {}")], None, cx);
            });
            cx.run_until_parked();
            let hints_task = lsp_store.update(cx, |lsp_store, cx| {
                let snapshot = buffer.read(cx).snapshot();
                lsp_store.fetch_inlay_hints(
                    None,
                    &buffer,
                    snapshot.anchor_before(0)..snapshot.anchor_after(range_end),
                    cx,
                )
            });
            request_receiver.recv().await.expect("receive request");
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "😀x\n")], None, cx);
            });
            response_sender.send(()).await.expect("release response");

            let hints_by_server = hints_task.await.expect("fetch hints");
            let hints = hints_by_server.get(&server_id).expect("server hints");
            buffer.read_with(cx, |buffer, _| {
                assert_eq!(
                    hints
                        .iter()
                        .map(|hint| hint.position.to_offset(buffer))
                        .collect::<Vec<_>>(),
                    expected_offsets,
                );
            });
        }
    }

    #[test]
    fn should_log_lsp_request_failure_suppresses_known_noise() {
        // Suppressed: rust-analyzer's superseded/denied request signals.
        assert!(!should_log_lsp_request_failure(
            "Get diagnostics via rust-analyzer failed: content modified"
        ));
        assert!(!should_log_lsp_request_failure(
            "Get diagnostics via rust-analyzer failed: server cancelled the request"
        ));

        // Logged: anything else is a real failure.
        assert!(should_log_lsp_request_failure(
            "Get diagnostics via rust-analyzer failed: server shut down"
        ));
        assert!(should_log_lsp_request_failure(
            "Get diagnostics via rust-analyzer failed: Server reset the connection"
        ));
        assert!(should_log_lsp_request_failure("something else entirely"));
    }

    #[test]
    fn synced_document_selector_drops_filters_that_fail_to_compile() {
        let context =
            |path: &str| toml_file_context(DocumentSelectorPath::present(path, PathStyle::Unix));
        let selector: CompiledDocumentSelector = serde_json::from_value(serde_json::json!([
            { "pattern": "**/[a.rs" },
            { "pattern": "**/b.rs" },
        ]))
        .expect("a synced selector with an invalid pattern should deserialize");
        assert!(!document_selector_matches(
            Some(&selector),
            &context("/root/a.rs")
        ));
        assert!(document_selector_matches(
            Some(&selector),
            &context("/root/b.rs")
        ));

        let selector: CompiledDocumentSelector =
            serde_json::from_value(serde_json::json!([{ "pattern": "**/[a.rs" }]))
                .expect("a synced selector with an invalid pattern should deserialize");
        assert!(
            !document_selector_matches(Some(&selector), &context("/root/a.rs")),
            "a selector without any usable filter should match no document",
        );
    }

    #[test]
    fn synced_server_capabilities_wire_format_is_compatible_with_plain_capabilities() {
        let registrations: dynamic_registration::TextDocumentRegistrations =
            HashMap::from_iter([(
                "textDocument/completion".to_string(),
                collections::IndexMap::from_iter([(
                    "file-completion".to_string(),
                    dynamic_registration::DynamicTextDocumentRegistration {
                        document_selector: Some(compiled_selector(vec![lsp::DocumentFilter {
                            language: Some("rust".to_string()),
                            scheme: Some("file".to_string()),
                            pattern: None,
                        }])),
                        server_capabilities: lsp::ServerCapabilities {
                            completion_provider: Some(lsp::CompletionOptions {
                                trigger_characters: Some(vec![".".to_string()]),
                                ..lsp::CompletionOptions::default()
                            }),
                            ..lsp::ServerCapabilities::default()
                        },
                    },
                )]),
            )]);
        let server_capabilities = lsp::ServerCapabilities {
            hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
            ..lsp::ServerCapabilities::default()
        };
        let initial_server_capabilities = lsp::ServerCapabilities {
            definition_provider: Some(lsp::OneOf::Left(true)),
            ..lsp::ServerCapabilities::default()
        };

        let envelope = serde_json::to_string(&SyncedServerCapabilities {
            server_capabilities: server_capabilities.clone(),
            initial_server_capabilities: Some(initial_server_capabilities.clone()),
            text_document_registrations: Some(registrations.clone()),
        })
        .unwrap();
        let parsed_by_old_peer =
            serde_json::from_str::<lsp::ServerCapabilities>(&envelope).unwrap();
        assert_eq!(
            parsed_by_old_peer, server_capabilities,
            "peers without the extra field should parse the envelope as plain capabilities",
        );
        let parsed = serde_json::from_str::<SyncedServerCapabilities>(&envelope).unwrap();
        assert_eq!(parsed.server_capabilities, server_capabilities);
        assert_eq!(
            parsed.initial_server_capabilities,
            Some(initial_server_capabilities)
        );
        assert_eq!(parsed.text_document_registrations, Some(registrations));

        let plain_capabilities = serde_json::to_string(&server_capabilities).unwrap();
        let parsed_plain =
            serde_json::from_str::<SyncedServerCapabilities>(&plain_capabilities).unwrap();
        assert_eq!(
            parsed_plain.server_capabilities, server_capabilities,
            "payloads from peers without the extra field should parse as an envelope",
        );
        assert_eq!(parsed_plain.initial_server_capabilities, None);
        assert_eq!(parsed_plain.text_document_registrations, None);
    }

    #[test]
    fn remote_capability_check_falls_back_to_merged_capabilities_without_initial_capabilities() {
        let merged_capabilities = rename_capabilities();
        let context = rust_file_context();
        assert!(
            remote_text_document_capabilities_match(
                None,
                Some(&merged_capabilities),
                None,
                Some(&context),
                rename_capability_check,
            ),
            "old hosts send only merged capabilities, which must be consulted",
        );
    }

    #[test]
    fn remote_capability_check_skips_registrations_with_non_matching_selectors() {
        let initial_capabilities = lsp::ServerCapabilities::default();
        let merged_capabilities = rename_capabilities();
        let registrations = rename_registrations("python");
        let context = rust_file_context();
        assert!(
            !remote_text_document_capabilities_match(
                Some(&initial_capabilities),
                Some(&merged_capabilities),
                Some(&registrations),
                Some(&context),
                rename_capability_check,
            ),
            "a registration scoped to another language must not match",
        );
    }

    #[test]
    fn remote_capability_check_fails_open_without_selector_context() {
        let initial_capabilities = lsp::ServerCapabilities::default();
        let merged_capabilities = rename_capabilities();
        let registrations = rename_registrations("python");
        assert!(
            remote_text_document_capabilities_match(
                Some(&initial_capabilities),
                Some(&merged_capabilities),
                Some(&registrations),
                None,
                rename_capability_check,
            ),
            "without a selector context the guest must fail open and let the host re-filter",
        );
    }

    #[test]
    fn remote_capability_check_rejects_when_no_registration_matches() {
        let initial_capabilities = lsp::ServerCapabilities::default();
        let merged_capabilities = rename_capabilities();
        let registrations = collections::IndexMap::default();
        let context = rust_file_context();
        assert!(
            !remote_text_document_capabilities_match(
                Some(&initial_capabilities),
                Some(&merged_capabilities),
                Some(&registrations),
                Some(&context),
                rename_capability_check,
            ),
            "initial capabilities without the capability and no registrations must not match",
        );
    }

    fn rename_capability_check(capabilities: AdapterServerCapabilities<'_>) -> bool {
        capabilities.server_capabilities.rename_provider.is_some()
    }

    fn rename_capabilities() -> lsp::ServerCapabilities {
        lsp::ServerCapabilities {
            rename_provider: Some(lsp::OneOf::Left(true)),
            ..lsp::ServerCapabilities::default()
        }
    }

    fn rust_file_context() -> DocumentSelectorContext {
        DocumentSelectorContext {
            language_id: Some("rust".to_string()),
            scheme: "file",
            path: DocumentSelectorPath::Unknown,
        }
    }

    fn toml_file_context(path: DocumentSelectorPath) -> DocumentSelectorContext {
        DocumentSelectorContext {
            language_id: Some("toml".to_string()),
            scheme: "file",
            path,
        }
    }

    fn compiled_selector(document_selector: lsp::DocumentSelector) -> CompiledDocumentSelector {
        CompiledDocumentSelector::new(document_selector).expect("valid document selector")
    }

    fn pattern_selector(
        language: Option<&str>,
        pattern: lsp::GlobPattern,
    ) -> Option<CompiledDocumentSelector> {
        Some(compiled_selector(vec![lsp::DocumentFilter {
            language: language.map(str::to_string),
            scheme: None,
            pattern: Some(pattern),
        }]))
    }

    #[test]
    fn document_selector_pattern_matches_document_path() {
        let selector = pattern_selector(
            Some("toml"),
            lsp::GlobPattern::String("**/Project.toml".to_string()),
        );
        let present = |path: &str| DocumentSelectorPath::present(path, PathStyle::local());

        assert!(document_selector_matches(
            selector.as_ref(),
            &toml_file_context(present(util::path!("/root/Project.toml"))),
        ));
        assert!(!document_selector_matches(
            selector.as_ref(),
            &toml_file_context(present(util::path!("/root/Manifest.toml"))),
        ));
        assert!(
            !document_selector_matches(
                selector.as_ref(),
                &toml_file_context(DocumentSelectorPath::Absent),
            ),
            "a document without a path cannot match a pattern filter",
        );
        assert!(
            document_selector_matches(
                selector.as_ref(),
                &toml_file_context(DocumentSelectorPath::Unknown),
            ),
            "per-language contexts do not evaluate pattern filters",
        );

        let mut context = toml_file_context(present(util::path!("/root/Project.toml")));
        context.language_id = Some("julia".to_string());
        assert!(
            !document_selector_matches(selector.as_ref(), &context),
            "the pattern must not override a mismatching language",
        );
    }

    #[test]
    fn document_selector_pattern_wildcard_does_not_cross_separators() {
        let selector =
            pattern_selector(None, lsp::GlobPattern::String("**/root/*.toml".to_string()));
        let context =
            |path: &str| toml_file_context(DocumentSelectorPath::present(path, PathStyle::local()));

        assert!(document_selector_matches(
            selector.as_ref(),
            &context(util::path!("/root/Project.toml")),
        ));
        assert!(!document_selector_matches(
            selector.as_ref(),
            &context(util::path!("/root/sub/Project.toml")),
        ));
    }

    #[test]
    fn document_selector_relative_pattern_matches_below_base() {
        let selector = pattern_selector(
            None,
            lsp::GlobPattern::Relative(lsp::RelativePattern {
                base_uri: OneOf::Right(lsp::Uri::from_file_path(util::path!("/root")).unwrap()),
                pattern: "sub/*.toml".to_string(),
            }),
        );
        let context =
            |path: &str| toml_file_context(DocumentSelectorPath::present(path, PathStyle::local()));

        assert!(document_selector_matches(
            selector.as_ref(),
            &context(util::path!("/root/sub/Project.toml")),
        ));
        assert!(!document_selector_matches(
            selector.as_ref(),
            &context(util::path!("/other/sub/Project.toml")),
        ));
        assert!(!document_selector_matches(
            selector.as_ref(),
            &context(util::path!("/root/Project.toml")),
        ));
    }

    #[test]
    fn document_selector_relative_pattern_matches_base_document() -> Result<()> {
        for (base_uri, pattern, path, path_style, expected) in [
            (
                "file:///root/a.rs",
                "**",
                "/root/a.rs",
                PathStyle::Unix,
                true,
            ),
            (
                "file:///root/a.rs",
                "**",
                "/root/a.rsx",
                PathStyle::Unix,
                false,
            ),
            ("file:///root/a.rs", "**", "/root", PathStyle::Unix, false),
            (
                "file:///root/a.rs",
                "*.rs",
                "/root/a.rs",
                PathStyle::Unix,
                false,
            ),
            (
                "file:///C:/repo/a.rs",
                "**",
                r"c:\repo\A.rs",
                PathStyle::Windows,
                true,
            ),
            (
                "file:///C:/repo/a.rs",
                "**",
                r"C:\repo\a.rsx",
                PathStyle::Windows,
                false,
            ),
        ] {
            let selector = pattern_selector(
                None,
                lsp::GlobPattern::Relative(lsp::RelativePattern {
                    base_uri: OneOf::Right(base_uri.parse()?),
                    pattern: pattern.to_string(),
                }),
            );
            let context = toml_file_context(DocumentSelectorPath::present(path, path_style));
            assert_eq!(
                document_selector_matches(selector.as_ref(), &context),
                expected,
                "base {base_uri:?}, pattern {pattern:?}, path {path:?}",
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[gpui::test]
    fn document_selector_pattern_matches_windows_remote_worktree(cx: &mut TestAppContext) {
        assert_eq!(PathStyle::local(), PathStyle::Unix);
        let worktree = cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            Worktree::remote(
                1,
                clock::ReplicaId::new(1),
                proto::WorktreeMetadata {
                    id: 1,
                    root_name: "repo".to_string(),
                    visible: true,
                    abs_path: r"C:\repo".to_string(),
                    ..Default::default()
                },
                AnyProtoClient::new(rpc::NoopProtoClient::new()),
                PathStyle::Windows,
                cx,
            )
        });
        cx.read(|cx| {
            let file = File::from_proto(
                proto::File {
                    worktree_id: 1,
                    path: "sub/Project.toml".to_string(),
                    ..Default::default()
                },
                worktree.clone(),
                cx,
            )
            .expect("valid remote file");
            assert!(worktree.read(cx).as_remote().is_some());
            assert!(!file.is_local);
            assert_eq!(
                file.abs_path(cx),
                PathBuf::from(r"C:\repo\sub\Project.toml")
            );
            let context = toml_file_context(DocumentSelectorPath::for_file(&file, cx));
            match &context.path {
                DocumentSelectorPath::Present { path, path_style } => {
                    assert_eq!(path, "C:/repo/sub/Project.toml");
                    assert_eq!(*path_style, PathStyle::Windows);
                }
                path => panic!("expected the remote file's absolute path, got {path:?}"),
            }
            for (pattern, expected) in [
                ("c:/repo/**/Project.toml", true),
                ("c:/repo/**/Manifest.toml", false),
                ("d:/repo/**/Project.toml", false),
            ] {
                let selector =
                    pattern_selector(Some("toml"), lsp::GlobPattern::String(pattern.to_string()));
                assert_eq!(
                    document_selector_matches(selector.as_ref(), &context),
                    expected,
                    "string pattern {pattern:?}",
                );
            }
            for (base_uri, expected) in [
                ("file:///c%3A/repo", true),
                ("file:///d%3A/repo", false),
                ("file:///c%3A/rep", false),
            ] {
                let selector = pattern_selector(
                    Some("toml"),
                    lsp::GlobPattern::Relative(lsp::RelativePattern {
                        base_uri: OneOf::Right(base_uri.parse().expect("valid Windows file URI")),
                        pattern: "sub/*.toml".to_string(),
                    }),
                );
                assert_eq!(
                    document_selector_matches(selector.as_ref(), &context),
                    expected,
                    "relative pattern base {base_uri:?}",
                );
            }
        });
    }

    #[test]
    fn document_selector_pattern_matches_paths_in_the_host_path_style() {
        // Remote clients match the paths of hosts with another path style than their own.
        let windows_context =
            |path: &str| toml_file_context(DocumentSelectorPath::present(path, PathStyle::Windows));
        let absolute_selector = pattern_selector(
            None,
            lsp::GlobPattern::String("C:/repo/**/Project.toml".to_string()),
        );
        assert!(document_selector_matches(
            absolute_selector.as_ref(),
            &windows_context(r"C:\repo\sub\Project.toml"),
        ));
        assert!(!document_selector_matches(
            absolute_selector.as_ref(),
            &windows_context(r"D:\repo\sub\Project.toml"),
        ));

        let relative_selector = pattern_selector(
            None,
            lsp::GlobPattern::Relative(lsp::RelativePattern {
                base_uri: OneOf::Right("file:///c%3A/repo".parse().unwrap()),
                pattern: "sub/*.toml".to_string(),
            }),
        );
        assert!(
            document_selector_matches(
                relative_selector.as_ref(),
                &windows_context(r"C:\repo\sub\Project.toml"),
            ),
            "the base URI must be read in the host path style, ignoring the drive letter case",
        );
        assert!(!document_selector_matches(
            relative_selector.as_ref(),
            &windows_context(r"C:\repository\sub\Project.toml"),
        ));

        let unix_context = toml_file_context(DocumentSelectorPath::present(
            r"/repo/sub\Project.toml",
            PathStyle::Unix,
        ));
        assert!(
            !document_selector_matches(
                pattern_selector(None, lsp::GlobPattern::String("**/sub/*.toml".to_string()))
                    .as_ref(),
                &unix_context,
            ),
            "backslashes are not separators in Unix paths",
        );
    }

    #[test]
    fn document_selector_absolute_pattern_normalizes_windows_drive_letter() {
        for (pattern, path, expected) in [
            ("c:/repo/a.rs", r"C:\repo\a.rs", true),
            ("C:/repo/a.rs", r"c:\repo\a.rs", true),
            ("C:/repo/a.rs", r"C:\repo\a.rs", true),
            ("c:/repo/a.rs", r"c:\repo\a.rs", true),
            ("c:/repo/**/a.rs", r"C:\repo\sub\a.rs", true),
            // Braces can enclose or produce drive prefixes.
            ("{C:/repo,D:/repo}/a.rs", r"C:\repo\a.rs", true),
            ("{c:/repo,d:/repo}/a.rs", r"C:\repo\a.rs", true),
            ("{C,D}:/repo/a.rs", r"c:\repo\a.rs", true),
            ("{D:/repo,E:/repo}/a.rs", r"C:\repo\a.rs", false),
            ("{C:/Repo,D:/repo}/a.rs", r"C:\repo\a.rs", false),
            ("c:/repo/a.rs", r"D:\repo\a.rs", false),
            ("c:/Repo/a.rs", r"C:\repo\a.rs", false),
            ("c:/repo/A.rs", r"C:\repo\a.rs", false),
            ("c:/Équipe/a.rs", r"C:\équipe\a.rs", false),
            ("//server/Share/a.rs", r"\\server\share\a.rs", false),
        ] {
            let selector = pattern_selector(None, lsp::GlobPattern::String(pattern.to_string()));
            let context =
                toml_file_context(DocumentSelectorPath::present(path, PathStyle::Windows));
            assert_eq!(
                document_selector_matches(selector.as_ref(), &context),
                expected,
                "pattern {pattern:?}, path {path:?}",
            );
        }
    }

    #[test]
    fn document_selector_relative_pattern_matches_unicode_windows_base() -> Result<()> {
        for (base_uri, pattern, path, expected) in [
            ("file:///C:/%C3%89quipe", "a.rs", r"C:\équipe\a.rs", true),
            ("file:///c:/%C3%A9quipe", "a.rs", r"C:\Équipe\a.rs", true),
            ("file:///C:/%E2%84%AA", "a.rs", r"c:\k\a.rs", true),
            ("file:///c:/k", "a.rs", r"C:\K\a.rs", true),
            ("file:///C:/%C3%89quipe/", "a.rs", r"c:\équipe\a.rs", true),
            (
                "file://server/%C3%89quipe",
                "a.rs",
                r"\\SERVER\équipe\a.rs",
                true,
            ),
            ("file:///C:/", "Équipe/a.rs", r"c:\Équipe\a.rs", true),
            ("file:///C:/%C3%89quipe", "a.rs", r"C:\équipe\A.rs", false),
            (
                "file:///C:/%C3%89quipe",
                "Sub/a.rs",
                r"C:\équipe\sub\a.rs",
                false,
            ),
            (
                "file:///C:/%C3%89quipe",
                "a.rs",
                r"C:\équipement\a.rs",
                false,
            ),
            ("file:///C:/%E2%84%AA", "a.rs", r"C:\kelvin\a.rs", false),
            ("file:///C:/%C3%89quipe", "a.rs", r"D:\équipe\a.rs", false),
        ] {
            let selector = pattern_selector(
                None,
                lsp::GlobPattern::Relative(lsp::RelativePattern {
                    base_uri: OneOf::Right(base_uri.parse()?),
                    pattern: pattern.to_string(),
                }),
            );
            let context =
                toml_file_context(DocumentSelectorPath::present(path, PathStyle::Windows));
            assert_eq!(
                document_selector_matches(selector.as_ref(), &context),
                expected,
                "base {base_uri:?}, pattern {pattern:?}, path {path:?}",
            );
        }
        Ok(())
    }

    #[test]
    fn document_selector_patterns_preserve_unix_case() -> Result<()> {
        for pattern in ["/C:/repo/a.rs", "/Équipe/a.rs"] {
            let selector = pattern_selector(None, lsp::GlobPattern::String(pattern.to_string()));
            let context = toml_file_context(DocumentSelectorPath::present(
                &pattern.to_lowercase(),
                PathStyle::Unix,
            ));
            assert!(!document_selector_matches(selector.as_ref(), &context));
        }

        for (base_uri, path, expected) in [
            ("file:///%C3%89quipe", "/équipe/a.rs", false),
            ("file:///%E2%84%AA", "/k/a.rs", false),
            ("file:///%C3%89quipe", "/Équipe/a.rs", true),
            ("file:///", "/a.rs", true),
        ] {
            let selector = pattern_selector(
                None,
                lsp::GlobPattern::Relative(lsp::RelativePattern {
                    base_uri: OneOf::Right(base_uri.parse()?),
                    pattern: "a.rs".to_string(),
                }),
            );
            let context = toml_file_context(DocumentSelectorPath::present(path, PathStyle::Unix));
            assert_eq!(
                document_selector_matches(selector.as_ref(), &context),
                expected,
                "base {base_uri:?}, path {path:?}",
            );
        }
        Ok(())
    }

    #[test]
    fn document_filter_brace_alternatives_preserve_path_segments() -> Result<()> {
        for (pattern, path, expected) in [
            ("/root/{**,src}/a.rs", "/root/a.rs", true),
            ("/root/{**,src}/a.rs", "/root/sub/a.rs", true),
            ("/root/{**,src}/a.rs", "/root/src/a.rs", true),
            ("/root/{**,src}/a.rs", "/root/b.rs", false),
            ("/root/{**,src}/a.rs", "/rooted/a.rs", false),
            ("/root/{**,src}", "/root", true),
            ("/root/{**,src}/**", "/root", true),
            ("/root/{*,src}*/a.rs", "/root/a.rs", true),
            ("/{root/**,other}/a.rs", "/root/a.rs", true),
            ("/root/{src/,}a.rs", "/root/a.rs", true),
            ("/root/{,src/}a.rs", "/root/src/a.rs", true),
            ("/root/{,src}/a.rs", "/root/a.rs", false),
            ("/root/{,src}/a.rs", "/root//a.rs", true),
            ("/root/{src,{lib,tests}}/a.rs", "/root/lib/a.rs", true),
            ("/root/{src,lib}/{a,b}.rs", "/root/lib/b.rs", true),
            ("/root/{}a.rs", "/root/a.rs", true),
        ] {
            let matcher = compile_document_filter_glob(pattern, false)?;
            assert_eq!(
                matcher.is_match(path),
                expected,
                "pattern {pattern:?}, path {path:?}",
            );
        }
        Ok(())
    }

    #[test]
    fn document_filter_braces_in_character_classes_are_literal() -> Result<()> {
        for (pattern, path, expected) in [
            ("**/{[}],a}.rs", "/root/}.rs", true),
            ("**/{[}],a}.rs", "/root/a.rs", true),
            ("**/{[}],a}.rs", "/root/b.rs", false),
            ("**/[{]/**/a.rs", "/root/{/a.rs", true),
            ("**/[{]/**/a.rs", "/root/{/sub/a.rs", true),
            ("**/[{]/**/a.rs", "/root/other/a.rs", false),
            ("**/{[{],[}]}.rs", "/root/{.rs", true),
            ("**/{[{],[}]}.rs", "/root/}.rs", true),
            ("**/{[]}],a}.rs", "/root/].rs", true),
            ("**/{[]}],a}.rs", "/root/}.rs", true),
            ("**/{[,],a}.rs", "/root/,.rs", true),
            ("**/{[!]],a}.rs", "/root/b.rs", true),
            ("**/{[!]],a}.rs", "/root/].rs", false),
        ] {
            let matcher = compile_document_filter_glob(pattern, false)?;
            assert_eq!(
                matcher.is_match(path),
                expected,
                "pattern {pattern:?}, path {path:?}",
            );
        }
        Ok(())
    }

    #[test]
    fn document_filter_brace_expansion_is_bounded() -> Result<()> {
        assert_eq!(
            expand_glob_braces(&"{a,b}".repeat(8))?.len(),
            DOCUMENT_FILTER_GLOB_MAX_ALTERNATIVES,
        );
        assert!(expand_glob_braces(&"{a,b}".repeat(9)).is_err());

        let empty_alternatives = format!(
            "{{{}}}",
            ",".repeat(DOCUMENT_FILTER_GLOB_MAX_ALTERNATIVES - 1)
        );
        assert_eq!(
            expand_glob_braces(&empty_alternatives)?.len(),
            DOCUMENT_FILTER_GLOB_MAX_ALTERNATIVES,
        );
        let too_many_empty_alternatives =
            format!("{{{}}}", ",".repeat(DOCUMENT_FILTER_GLOB_MAX_ALTERNATIVES));
        assert!(expand_glob_braces(&too_many_empty_alternatives).is_err());

        let at_size_limit = "a".repeat(DOCUMENT_FILTER_GLOB_MAX_BYTES);
        assert_eq!(expand_glob_braces(&at_size_limit)?, vec![at_size_limit]);
        assert!(expand_glob_braces(&"a".repeat(DOCUMENT_FILTER_GLOB_MAX_BYTES + 1)).is_err());
        let deeply_nested = format!("{}a{}", "{".repeat(2048), "}".repeat(2048));
        assert!(expand_glob_braces(&deeply_nested).is_err());
        let large_regex = "*a".repeat(DOCUMENT_FILTER_GLOB_MAX_BYTES / 4);
        assert!(
            compile_document_filter_glob(&large_regex, false)
                .expect_err("the generated regex must also have a bounded size")
                .to_string()
                .contains("compiled pattern size limit")
        );
        Ok(())
    }

    #[test]
    fn document_filter_globstar_runs_match_path_segments() -> Result<()> {
        for (pattern, path, expected) in [
            ("/root/**/**", "/root/a.rs", true),
            ("/root/**/**", "/root/sub/a.rs", true),
            ("/root/**/**", "/root", true),
            ("/root/**/**", "/root/", true),
            ("/root/**/**", "/rooted/a.rs", false),
            ("/root/**", "/rooted/", false),
            ("/root/**/**", "/rooted//a.rs", false),
            ("/root/**", "/root//a.rs", true),
            ("/root/**", "/root/a\nb.rs", true),
            ("/root/**/a.rs", "/root/sub\ndir/a.rs", true),
            ("**", "/root/a\nb.rs", true),
            ("**/**", "/root/a\nb.rs", true),
            ("/**", "", false),
            ("/**", "a.rs", false),
            ("/**", "/", true),
            ("/**", "/a.rs", true),
            ("/", "/", true),
            ("a/", "a", false),
            ("a/", "a/", true),
            ("/root/**/", "/root/sub", false),
            ("/root/**/", "/root/sub/", true),
            ("/root/**/**/**", "/root/a.rs", true),
            ("/root/**/**/a.rs", "/root/a.rs", true),
            ("/root/**/**/a.rs", "/root/sub/a.rs", true),
            ("/root/**/**/a.rs", "/root/sub/b.rs", false),
            ("**/**/a.rs", "a.rs", true),
            ("**/**/a.rs", "/root/sub/a.rs", true),
            ("**/**", "", true),
            ("**/**", "a.rs", true),
            ("**/**", "/root/a.rs", true),
            ("/root/root/**/**", "/root/a.rs", false),
            ("/root/root/**/**", "/root/root/a.rs", true),
            ("/root/**/**/{a.rs,b.rs}", "/root/b.rs", true),
        ] {
            let matcher = compile_document_filter_glob(pattern, false)?;
            assert_eq!(
                matcher.is_match(path),
                expected,
                "pattern {pattern:?}, path {path:?}",
            );
        }
        Ok(())
    }

    #[test]
    fn document_filter_character_classes_do_not_match_separators() -> Result<()> {
        for (pattern, path, expected) in [
            ("**/a[!x]b.rs", "/root/a/b.rs", false),
            ("**/a[!x]b.rs", "/root/axb.rs", false),
            ("**/a[!x]b.rs", "/root/a0b.rs", true),
            ("**/a[!x]b.rs", "/root/aéb.rs", true),
            ("**/a[.-0]b.rs", "/root/a/b.rs", false),
            ("**/a[.-0]b.rs", "/root/a.b.rs", true),
            ("**/a[.-0]b.rs", "/root/a0b.rs", true),
            ("**/a[.-0]b.rs", "/root/a-b.rs", false),
            ("**/a[/]b.rs", "/root/a/b.rs", false),
            ("**/a[!/]b.rs", "/root/a/b.rs", false),
            ("**/a[!/]b.rs", "/root/aéb.rs", true),
            ("**/a[.-/]b.rs", "/root/a/b.rs", false),
            ("**/a[.-/]b.rs", "/root/a.b.rs", true),
            ("**/a[.-/]b.rs", "/root/a-b.rs", false),
            ("**/a[/-0]b.rs", "/root/a/b.rs", false),
            ("**/a[/-0]b.rs", "/root/a0b.rs", true),
            ("**/a[/-0]b.rs", "/root/a-b.rs", false),
            ("**/a[é]b.rs", "/root/aéb.rs", true),
            ("**/a[!é]b.rs", "/root/aéb.rs", false),
            ("**/a[!é]b.rs", "/root/a/b.rs", false),
            ("**/a[[]b.rs", "/root/a[b.rs", true),
            ("**/a[]]b.rs", "/root/a]b.rs", true),
            ("**/a[x-]b.rs", "/root/a-b.rs", true),
        ] {
            let matcher = compile_document_filter_glob(pattern, false)?;
            assert_eq!(
                matcher.is_match(path),
                expected,
                "pattern {pattern:?}, path {path:?}",
            );
        }
        Ok(())
    }

    #[test]
    fn document_filter_pattern_matches_characters() {
        let matches = |pattern: &str, path: &str| {
            DocumentFilterPattern::new(&lsp::GlobPattern::String(pattern.to_string()))
                .expect("valid pattern")
                .matches(path, PathStyle::Unix)
        };

        // `?` and character classes match characters, not bytes.
        assert!(matches("**/?.rs", "/root/a.rs"));
        assert!(matches("**/?.rs", "/root/é.rs"));
        assert!(matches("**/[é].rs", "/root/é.rs"));
        assert!(!matches("**/?.rs", "/root/ab.rs"));

        assert!(matches("**/*.{rs,toml}", "/root/Project.toml"));
        assert!(!matches("**/*.{rs,toml}", "/root/Project.json"));
        assert!(matches("**/[!a].rs", "/root/b.rs"));
        assert!(!matches("**/[!a].rs", "/root/a.rs"));
        assert!(matches("**/[a-c].rs", "/root/b.rs"));
        assert!(!matches("**/[a-c].rs", "/root/d.rs"));

        // A `-` is a range operator only between two members; elsewhere it is literal.
        assert!(matches("**/[--0].rs", "/root/..rs"));
        assert!(!matches("**/[!--0].rs", "/root/..rs"));
        assert!(matches("**/[!--0].rs", "/root/a.rs"));
        assert!(matches("**/[-a].rs", "/root/-.rs"));
        assert!(!matches("**/[-a].rs", "/root/b.rs"));
        assert!(matches("**/[a-].rs", "/root/-.rs"));
        assert!(matches("**/[!-a].rs", "/root/b.rs"));
        assert!(!matches("**/[!-a].rs", "/root/-.rs"));
        assert!(matches("**/[a-c-e].rs", "/root/-.rs"));
        assert!(matches("**/[a-c-e].rs", "/root/e.rs"));
        assert!(!matches("**/[a-c-e].rs", "/root/d.rs"));

        assert!(matches("/root/**", "/root/sub/a.rs"));
        assert!(matches("/root/**/a.rs", "/root/a.rs"));
        assert!(matches("/root/**/a.rs", "/root/sub/a.rs"));
        assert!(!matches("/root/**/a.rs", "/rooted/a.rs"));
        assert!(!matches("/root/*.rs", "/root/sub/a.rs"));

        for invalid_pattern in [
            "**/[a.rs",
            "**/{a,b.rs",
            "**/{[}],a.rs",
            "**/{a,{b,c}",
            "**/[0--].rs",
        ] {
            assert!(
                DocumentFilterPattern::new(&lsp::GlobPattern::String(invalid_pattern.to_string()))
                    .is_err(),
                "expected {invalid_pattern:?} to be rejected",
            );
        }
    }

    fn rename_registrations(
        language: &str,
    ) -> collections::IndexMap<String, dynamic_registration::DynamicTextDocumentRegistration> {
        collections::IndexMap::from_iter([(
            "rename-registration".to_string(),
            dynamic_registration::DynamicTextDocumentRegistration {
                document_selector: Some(compiled_selector(vec![lsp::DocumentFilter {
                    language: Some(language.to_string()),
                    scheme: Some("file".to_string()),
                    pattern: None,
                }])),
                server_capabilities: rename_capabilities(),
            },
        )])
    }

    #[test]
    fn lsp_pull_cancelled_with_retrigger_follows_the_spec() {
        assert!(lsp_pull_cancelled_with_retrigger(&server_cancellation(
            None
        )));
        assert!(lsp_pull_cancelled_with_retrigger(&server_cancellation(
            Some(serde_json::json!({ "retriggerRequest": true }))
        )));
        assert!(!lsp_pull_cancelled_with_retrigger(&server_cancellation(
            Some(serde_json::json!({ "retriggerRequest": false }))
        )));
        assert!(lsp_pull_cancelled_with_retrigger(
            &server_cancellation(None).context("pulling diagnostics")
        ));
        assert!(!lsp_pull_cancelled_with_retrigger(&anyhow::Error::new(
            lsp::ResponseError::new(lsp::ResponseErrorCode::RequestFailed, "request failed")
        )));
        assert!(!lsp_pull_cancelled_with_retrigger(&anyhow::anyhow!(
            "server cancelled the request"
        )));
    }

    #[test]
    fn should_log_lsp_response_error_suppresses_denied_requests() {
        assert!(!should_log_lsp_response_error(&server_cancellation(None)));
        assert!(!should_log_lsp_response_error(&anyhow::Error::new(
            lsp::ResponseError::new(
                lsp::ResponseErrorCode::ContentModified,
                "content changed meanwhile",
            )
        )));
        assert!(should_log_lsp_response_error(&anyhow::Error::new(
            lsp::ResponseError::new(lsp::ResponseErrorCode::RequestFailed, "request failed")
        )));
        assert!(should_log_lsp_response_error(&anyhow::anyhow!(
            "something else entirely"
        )));
    }

    fn server_cancellation(data: Option<serde_json::Value>) -> anyhow::Error {
        let mut response_error = lsp::ResponseError::server_cancelled();
        response_error.data = data;
        anyhow::Error::new(response_error)
    }

    fn inlay_hint_for_test(position: Anchor, label: &str) -> InlayHint {
        InlayHint {
            position,
            label: InlayHintLabel::String(label.to_string()),
            kind: None,
            padding_left: false,
            padding_right: false,
            tooltip: None,
            text_edits: None,
            resolve_state: ResolveState::Resolved,
        }
    }
}
