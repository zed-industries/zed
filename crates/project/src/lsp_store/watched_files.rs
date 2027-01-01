use super::{LocalLspStore, LspStore, file_path_to_lsp_url, glob_literal_prefix};
use anyhow::{Result, anyhow};
use collections::{BTreeMap, HashMap};
use fs::{Fs, PathEvent, PathEventKind, WatchOptions, WatchScope};
use futures::{StreamExt, future::select_all};
use globset::{GlobBuilder, GlobMatcher};
use gpui::{App, AppContext, Context, Entity, Task};
use itertools::Either;
use lsp::{FileSystemWatcher, LanguageServerId, WatchKind};
use settings::{Settings, SettingsLocation};
use std::{num::NonZeroUsize, path::Path, sync::Arc, time::Duration};
use util::{
    ResultExt as _,
    paths::{PathStyle, SanitizedPath},
    rel_path::RelPath,
};
use worktree::{Worktree, WorktreeId, WorktreeSettings};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct WatchRoot {
    // Keep this field first so descendants follow their parent in a contiguous range.
    directory: Arc<Path>,
    scope: WatchScope,
    worktree: Option<(WorktreeId, Arc<Path>)>,
    follows_worktree: bool,
}

impl WatchRoot {
    fn settings<'a>(&self, cx: &'a App) -> Option<&'a WorktreeSettings> {
        let (worktree_id, _) = self.worktree.as_ref()?;
        Some(WorktreeSettings::get(
            Some(SettingsLocation {
                worktree_id: *worktree_id,
                path: RelPath::empty(),
            }),
            cx,
        ))
    }

    fn covers(&self, path: &Path) -> bool {
        path.strip_prefix(&self.directory)
            .is_ok_and(|relative| self.scope.covers_relative(relative))
    }

    fn excludes(&self, settings: Option<&WorktreeSettings>, path: &Path) -> bool {
        let (Some(settings), Some((_, root))) = (settings, &self.worktree) else {
            return false;
        };
        path.strip_prefix(root)
            .ok()
            .and_then(|path| RelPath::new(path, PathStyle::local()).ok())
            .is_some_and(|path| settings.is_path_excluded(&path))
    }
}

struct WatchRule {
    base: Option<Arc<Path>>,
    glob: GlobMatcher,
    kinds: WatchKind,
}

impl WatchRule {
    fn matches(&self, path: &Path, kind: WatchKind) -> bool {
        self.kinds.contains(kind)
            && match &self.base {
                Some(base) => path
                    .strip_prefix(base)
                    .is_ok_and(|path| self.glob.is_match(path)),
                None => self.glob.is_match(path),
            }
    }
}

fn glob_watch_scope(suffix: &Path) -> WatchScope {
    let depth = suffix.iter().try_fold(0usize, |depth, component| {
        let component = component.to_str()?;
        if component.contains("**") || component.contains(['{', '}', '[', ']', '\\']) {
            None
        } else {
            Some(depth + 1)
        }
    });
    depth
        .and_then(NonZeroUsize::new)
        .map_or(WatchScope::Unbounded, WatchScope::UpTo)
}

fn resolve_watcher(
    watcher: &FileSystemWatcher,
    worktrees: &[&Worktree],
) -> Result<impl Iterator<Item = (WatchRoot, WatchRule)>> {
    let empty = Either::Left(None.into_iter());
    let (pattern, base) = match &watcher.glob_pattern {
        lsp::GlobPattern::String(pattern) => (SanitizedPath::new(pattern).as_path(), None),
        lsp::GlobPattern::Relative(relative) => {
            let uri = match &relative.base_uri {
                lsp::OneOf::Left(folder) => &folder.uri,
                lsp::OneOf::Right(uri) => uri,
            };
            let Ok(base) = uri.to_file_path() else {
                return Ok(empty);
            };
            (Path::new(&relative.pattern), Some(base))
        }
    };

    let outside_base =
        pattern.is_absolute() && base.as_ref().is_some_and(|base| !pattern.starts_with(base));
    let (pattern, base) = if pattern.is_absolute() {
        worktrees
            .iter()
            .filter_map(|tree| {
                let root = tree.abs_path();
                let relative = pattern.strip_prefix(&root).ok()?;
                (!relative.as_os_str().is_empty()).then_some((relative, Some(root)))
            })
            .min_by_key(|(relative, _)| relative.components().count())
            .unwrap_or((pattern, None))
    } else {
        (pattern, base.map(Arc::<Path>::from))
    };
    let glob = GlobBuilder::new(&pattern.to_string_lossy())
        .literal_separator(true)
        .build()?;
    if outside_base {
        return Ok(empty);
    }
    let glob = glob.compile_matcher();

    let mut prefix = glob_literal_prefix(pattern);
    let exact = prefix == pattern;
    let scope = if exact {
        prefix.pop();
        WatchScope::CHILDREN
    } else {
        pattern
            .strip_prefix(&prefix)
            .map_or(WatchScope::Unbounded, glob_watch_scope)
    };

    let kinds = watcher.kind.unwrap_or_else(WatchKind::all);
    let bind = move |directory, worktree: Option<&Worktree>, base: Option<Arc<Path>>, glob| {
        let root = WatchRoot {
            directory,
            scope,
            worktree: worktree.map(|tree| (tree.id(), tree.abs_path())),
            follows_worktree: worktree.is_some_and(|tree| {
                base.as_ref()
                    .is_none_or(|base| base.starts_with(tree.abs_path()))
            }),
        };
        (root, WatchRule { base, glob, kinds })
    };
    let directory = match &base {
        Some(base) => base.join(prefix),
        None => prefix,
    };
    if !directory.is_absolute() || (directory.parent().is_none() && !exact) {
        let bindings = worktrees
            .iter()
            .copied()
            .filter(|tree| {
                tree.is_local() && !tree.root_entry().is_some_and(|entry| entry.is_file())
            })
            .map(move |tree| {
                let root = tree.abs_path();
                let (directory, base) = if directory.is_absolute() {
                    (root.clone(), base.clone())
                } else {
                    (root.join(&directory).into(), Some(root))
                };
                bind(directory, Some(tree), base, glob.clone())
            });
        return Ok(Either::Right(bindings));
    }

    let worktree = worktrees
        .iter()
        .copied()
        .filter(|tree| directory.starts_with(tree.abs_path()))
        .max_by_key(|tree| tree.abs_path().components().count());
    if worktree.is_some_and(Worktree::is_remote) {
        return Ok(empty);
    }
    Ok(Either::Left(
        Some(bind(directory.into(), worktree, base, glob)).into_iter(),
    ))
}

struct DirectoryWatch {
    registrations: HashMap<LanguageServerId, HashMap<String, Vec<WatchRule>>>,
    running: RunningWatch,
    startup: watch::Sender<StartupState>,
}

struct RunningWatch {
    settings: Option<Arc<WorktreeSettings>>,
    task: Task<()>,
}

enum StartupState {
    Starting,
    Ready,
    Failed(anyhow::Error),
    Canceled,
}

async fn wait_for_startup(mut roots: Vec<watch::Receiver<StartupState>>) -> Result<()> {
    loop {
        let mut ready = true;
        for root in &mut roots {
            match &*root.borrow() {
                StartupState::Starting => ready = false,
                StartupState::Ready => {}
                StartupState::Failed(error) => return Err(anyhow!("{error:#}")),
                StartupState::Canceled => anyhow::bail!("directory watch canceled"),
            }
        }
        if ready {
            return Ok(());
        }
        select_all(roots.iter_mut().map(watch::Receiver::changed))
            .await
            .0?;
    }
}

impl Drop for DirectoryWatch {
    fn drop(&mut self) {
        if !matches!(*self.startup.receiver().borrow(), StartupState::Failed(_)) {
            self.startup.send(StartupState::Canceled).ok();
        }
    }
}

impl DirectoryWatch {
    fn new(root: &WatchRoot, fs: &Arc<dyn Fs>, cx: &Context<LspStore>) -> Self {
        Self {
            registrations: HashMap::default(),
            running: RunningWatch::spawn(root, fs, root.settings(cx), cx),
            startup: watch::channel(StartupState::Starting).0,
        }
    }

    fn refresh(&mut self, root: &WatchRoot, fs: &Arc<dyn Fs>, cx: &Context<LspStore>) {
        let settings = root.settings(cx);
        if !self.running.can_reuse(settings) {
            self.restart(root, fs, settings, cx);
        }
    }

    fn restart(
        &mut self,
        root: &WatchRoot,
        fs: &Arc<dyn Fs>,
        settings: Option<&WorktreeSettings>,
        cx: &Context<LspStore>,
    ) {
        if matches!(*self.startup.receiver().borrow(), StartupState::Failed(_)) {
            self.startup = watch::channel(StartupState::Starting).0;
        } else {
            self.startup.send(StartupState::Starting).ok();
        }
        self.running = RunningWatch::spawn(root, fs, settings, cx);
    }

    fn can_deliver(&self) -> bool {
        matches!(*self.startup.receiver().borrow(), StartupState::Ready)
            && !self.running.task.is_ready()
    }

    fn remove_registration(&mut self, server: LanguageServerId, id: &str) {
        if let Some(registrations) = self.registrations.get_mut(&server) {
            registrations.remove(id);
            if registrations.is_empty() {
                self.registrations.remove(&server);
            }
        }
    }

    fn matches(
        &self,
        server: LanguageServerId,
        registrations: &HashMap<String, Task<()>>,
        path: &Path,
        kind: WatchKind,
    ) -> bool {
        self.registrations.get(&server).is_some_and(|rules| {
            rules.iter().any(|(id, rules)| {
                registrations.get(id).is_some_and(Task::is_ready)
                    && rules.iter().any(|rule| rule.matches(path, kind))
            })
        })
    }
}

impl RunningWatch {
    fn spawn(
        root: &WatchRoot,
        fs: &Arc<dyn Fs>,
        settings: Option<&WorktreeSettings>,
        cx: &Context<LspStore>,
    ) -> Self {
        let settings = settings.cloned().map(Arc::new);
        let is_excluded = Arc::new({
            let root = root.clone();
            let settings = settings.clone();
            move |path: &Path| root.excludes(settings.as_deref(), path)
        });
        let root = root.clone();
        let fs = fs.clone();
        let task = cx.spawn(async move |store, cx| {
            let events = cx
                .background_spawn({
                    let root = root.clone();
                    async move {
                        fs.watch_directory(
                            &root.directory,
                            WatchOptions {
                                scope: root.scope,
                                is_excluded,
                                latency: Duration::from_millis(100),
                            },
                        )
                        .await
                    }
                })
                .await;
            let Ok(Some(mut events)) = store.update(cx, |store, _| {
                let watch = store
                    .as_local_mut()?
                    .watched_files
                    .directories
                    .get_mut(&root)?;
                match events {
                    Ok(events) => {
                        watch.startup.send(StartupState::Ready).ok();
                        Some(events)
                    }
                    Err(error) => {
                        let error = error.context(format!(
                            "Failed to watch {} for LSP",
                            root.directory.display()
                        ));
                        log::error!("{error:#}");
                        watch.startup.send(StartupState::Failed(error)).ok();
                        None
                    }
                }
            }) else {
                return;
            };
            while let Some(events) = events.next().await {
                if store
                    .update(cx, |store, _| {
                        if let Some(local) = store.as_local() {
                            local.notify_watched_files(&root, events);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self { settings, task }
    }

    fn can_reuse(&self, settings: Option<&WorktreeSettings>) -> bool {
        !self.task.is_ready()
            && self
                .settings
                .as_ref()
                .map(|settings| &settings.file_scan_exclusions)
                == settings.map(|settings| &settings.file_scan_exclusions)
    }
}

#[derive(Default)]
pub(super) struct WatchedFiles {
    directories: BTreeMap<WatchRoot, DirectoryWatch>,
}

impl WatchedFiles {
    pub(super) fn register(
        &mut self,
        server: LanguageServerId,
        id: &str,
        watchers: &[FileSystemWatcher],
        worktrees: &[Entity<Worktree>],
        fs: &Arc<dyn Fs>,
        cx: &mut Context<LspStore>,
    ) -> Result<impl Future<Output = Result<()>> + use<>> {
        let worktrees = worktrees
            .iter()
            .map(|worktree| worktree.read(cx))
            .collect::<Vec<_>>();
        let mut rules = BTreeMap::<WatchRoot, Vec<WatchRule>>::default();
        for watcher in watchers {
            for (root, rule) in resolve_watcher(watcher, &worktrees)? {
                rules.entry(root).or_default().push(rule);
            }
        }

        self.directories.retain(|root, watch| {
            if !rules.contains_key(root) {
                watch.remove_registration(server, id);
            }
            !watch.registrations.is_empty()
        });
        let mut startups = Vec::with_capacity(rules.len());
        for (root, rules) in rules {
            let watch = self
                .directories
                .entry(root.clone())
                .and_modify(|watch| watch.refresh(&root, fs, cx))
                .or_insert_with_key(|root| DirectoryWatch::new(root, fs, cx));
            watch
                .registrations
                .entry(server)
                .or_default()
                .insert(id.into(), rules);
            startups.push(watch.startup.receiver());
        }
        Ok(wait_for_startup(startups))
    }

    pub(super) fn refresh_settings(&mut self, fs: &Arc<dyn Fs>, cx: &mut Context<LspStore>) {
        for (root, watch) in &mut self.directories {
            watch.refresh(root, fs, cx);
        }
    }

    pub(super) fn unregister(&mut self, server: LanguageServerId, id: &str) {
        self.directories.retain(|_, watch| {
            watch.remove_registration(server, id);
            !watch.registrations.is_empty()
        });
    }

    pub(super) fn remove_server(&mut self, server: LanguageServerId) {
        self.directories.retain(|_, watch| {
            watch.registrations.remove(&server);
            !watch.registrations.is_empty()
        });
    }

    pub(super) fn remove_worktree(&mut self, id: WorktreeId) {
        self.directories.retain(|root, _| {
            root.worktree
                .as_ref()
                .is_none_or(|(source, _)| *source != id)
        });
    }

    pub(super) fn move_worktree(
        &mut self,
        id: WorktreeId,
        new: Arc<Path>,
        fs: &Arc<dyn Fs>,
        cx: &mut Context<LspStore>,
    ) {
        let moved = self
            .directories
            .extract_if(.., |root, _| {
                root.worktree
                    .as_ref()
                    .is_some_and(|(source, _)| *source == id)
            })
            .collect::<Vec<_>>();
        for (mut root, mut watch) in moved {
            if !root.follows_worktree {
                root.worktree = None;
                watch.restart(&root, fs, None, cx);
                self.directories.insert(root, watch);
                continue;
            }
            let Some((_, old)) = &mut root.worktree else {
                continue;
            };
            let Ok(relative) = root.directory.strip_prefix(&*old) else {
                continue;
            };
            root.directory = new.join(relative).into();
            for rule in watch
                .registrations
                .values_mut()
                .flat_map(|registrations| registrations.values_mut())
                .flatten()
            {
                if let Some(base) = &mut rule.base
                    && let Ok(relative) = base.strip_prefix(&*old)
                {
                    *base = new.join(relative).into();
                }
            }
            *old = new.clone();
            watch.restart(&root, fs, root.settings(cx), cx);
            self.directories.insert(root, watch);
        }
    }
}

impl LocalLspStore {
    fn notify_watched_files(&self, source: &WatchRoot, events: Vec<PathEvent>) {
        let directories = &self.watched_files.directories;
        let Some(watch) = directories.get(source) else {
            return;
        };
        if !watch.can_deliver() {
            return;
        }
        for &server_id in watch.registrations.keys() {
            let Some(server) = self.language_server_for_id(server_id) else {
                continue;
            };
            let Some(registrations) = self.language_server_dynamic_registrations.get(&server_id)
            else {
                continue;
            };
            let registrations = &registrations.did_change_watched_files;
            let changes: Vec<_> = events
                .iter()
                .filter_map(|event| {
                    let (kind, typ) = match event.kind? {
                        PathEventKind::Created => (WatchKind::Create, lsp::FileChangeType::CREATED),
                        PathEventKind::Removed => (WatchKind::Delete, lsp::FileChangeType::DELETED),
                        PathEventKind::Changed | PathEventKind::Rescan => {
                            (WatchKind::Change, lsp::FileChangeType::CHANGED)
                        }
                    };
                    let path = &event.path;
                    if !watch.matches(server_id, registrations, path, kind) {
                        return None;
                    }
                    // An explicit root can follow a symlink that a parent watch skips. Keep both
                    // watches, but let the last matching watch in key order report the event for
                    // this server. A pending or excluded watch can't deliver it.
                    if directories
                        .range(source..)
                        .skip(1)
                        .take_while(|(root, _)| root.directory.starts_with(&source.directory))
                        .any(|(root, candidate)| {
                            root.covers(path)
                                && candidate.can_deliver()
                                && candidate.matches(server_id, registrations, path, kind)
                                && !root.excludes(candidate.running.settings.as_deref(), path)
                        })
                    {
                        return None;
                    }
                    Some(lsp::FileEvent {
                        uri: file_path_to_lsp_url(path).log_err()?,
                        typ,
                    })
                })
                .collect();
            if !changes.is_empty() {
                server
                    .notify::<lsp::notification::DidChangeWatchedFiles>(
                        lsp::DidChangeWatchedFilesParams { changes },
                    )
                    .log_err();
            }
        }
    }
}
