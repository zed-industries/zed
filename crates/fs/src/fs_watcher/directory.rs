use super::{
    NATIVE_WATCH_LIMIT_COOLDOWN, OsWatcher, WatcherRegistrationId, is_max_files_watch_error,
    path_is_under, poll_interval,
};
use crate::{Fs, PathEvent, PathEventKind, RealFs, WatchOptions, WatchScope};
use anyhow::{Context as _, Result};
use futures::{
    FutureExt as _, StreamExt as _,
    stream::{self, BoxStream},
};
use gpui::{BackgroundExecutor, Timer};
use notify::{
    Event, EventKind, RecursiveMode,
    event::{ModifyKind, RenameMode},
};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use util::{ResultExt, paths::SanitizedPath};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchEntries {
    Directories,
    All,
}

impl WatchEntries {
    fn includes(self, is_dir: bool) -> bool {
        is_dir || self == Self::All
    }
}

pub(crate) struct WatchEntry {
    path: PathBuf,
    is_dir: bool,
}

pub(crate) trait DirectoryWatchFs: Fs {
    fn watcher(&self, mode: RecursiveMode, poll: bool) -> &Arc<OsWatcher>;
    fn is_directory_without_following_links(&self, path: &Path) -> bool;
    fn visit_watch_entries(
        &self,
        directory: &Path,
        filter: WatchEntries,
        visit: &mut dyn FnMut(WatchEntry) -> Result<()>,
    ) -> Result<()>;
}

impl DirectoryWatchFs for RealFs {
    fn is_directory_without_following_links(&self, path: &Path) -> bool {
        path.symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
    }

    fn watcher(&self, mode: RecursiveMode, poll: bool) -> &Arc<OsWatcher> {
        self.watchers.get(mode, poll)
    }

    fn visit_watch_entries(
        &self,
        directory: &Path,
        filter: WatchEntries,
        visit: &mut dyn FnMut(WatchEntry) -> Result<()>,
    ) -> Result<()> {
        for entry in std::fs::read_dir(directory)? {
            let Some(entry) = entry
                .with_context(|| format!("cannot read entry in {directory:?}"))
                .log_err()
            else {
                continue;
            };
            let Some(file_type) = entry
                .file_type()
                .with_context(|| format!("cannot determine file type for {:?}", entry.path()))
                .log_err()
            else {
                continue;
            };
            let is_dir = file_type.is_dir();
            if filter.includes(is_dir) {
                visit(WatchEntry {
                    path: entry.path(),
                    is_dir,
                })?;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "test-support")]
impl DirectoryWatchFs for crate::FakeFs {
    fn is_directory_without_following_links(&self, path: &Path) -> bool {
        self.state
            .lock()
            .try_entry(path, false)
            .is_some_and(|(entry, _)| matches!(entry, crate::FakeFsEntry::Dir { .. }))
    }

    fn watcher(&self, _: RecursiveMode, _: bool) -> &Arc<OsWatcher> {
        &self.directory_watcher
    }

    fn visit_watch_entries(
        &self,
        directory: &Path,
        filter: WatchEntries,
        visit: &mut dyn FnMut(WatchEntry) -> Result<()>,
    ) -> Result<()> {
        let entries = {
            let mut state = self.state.lock();
            state.read_dir_call_count += 1;
            state
                .entry(directory)?
                .dir_entries(directory)?
                .iter()
                .filter_map(|(name, entry)| {
                    let is_dir = matches!(entry, crate::FakeFsEntry::Dir { .. });
                    filter.includes(is_dir).then(|| WatchEntry {
                        path: directory.join(name),
                        is_dir,
                    })
                })
                .collect::<Vec<_>>()
        };
        for entry in entries {
            visit(entry)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegistrationRole {
    Root,
    Subdirectory,
    Guard,
}

impl RegistrationRole {
    fn recursive_mode(self, scope: WatchScope) -> RecursiveMode {
        if self == Self::Guard || scope == WatchScope::CHILDREN {
            RecursiveMode::NonRecursive
        } else {
            RecursiveMode::Recursive
        }
    }

    fn event_scope(self, scope: WatchScope, watcher: &OsWatcher) -> WatchScope {
        if !watcher.is_recursive() {
            return WatchScope::CHILDREN;
        }
        match self {
            Self::Root => scope,
            Self::Subdirectory => WatchScope::Unbounded,
            Self::Guard => WatchScope::CHILDREN,
        }
    }
}

struct WatchedDirectory {
    path: Arc<Path>,
    role: RegistrationRole,
    scope: WatchScope,
    case_insensitive: bool,
}

struct Registration {
    watcher: Arc<OsWatcher>,
    id: WatcherRegistrationId,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.watcher.remove(self.id);
    }
}

impl Registration {
    fn mark_stale(&self) {
        self.watcher.mark_stale(self.id);
    }
}

#[derive(Default)]
struct QueuedChange {
    if_present: PendingChange,
    if_missing: Option<PendingChange>,
}

impl QueuedChange {
    fn record(&mut self, kind: Option<PathEventKind>) {
        if let Some(kind) = kind {
            self.if_present.record(kind);
            if let Some(missing) = &mut self.if_missing {
                missing.record(kind);
            }
        } else {
            let missing = self.if_missing.get_or_insert(self.if_present);
            // When FSEvents combines the created and renamed flags, `notify` emits a create
            // before a rename of unknown direction. If the path is missing, treat it as the
            // rename source. `record` would let the create cancel the removal.
            missing.change = PathChange::Removed;
            self.if_present.record(PathEventKind::Created);
        }
    }

    fn resolve(self, exists: impl FnOnce() -> bool) -> PendingChange {
        if let Some(missing) = self.if_missing
            && !exists()
        {
            return missing;
        }
        self.if_present
    }
}

type PendingEvents = BTreeMap<PathBuf, QueuedChange>;

struct PendingWork {
    events: PendingEvents,
    retry_paths: BTreeSet<PathBuf>,
}

struct EventQueue {
    pending: Mutex<PendingEvents>,
    wake_tx: async_channel::Sender<()>,
    wake_rx: async_channel::Receiver<()>,
}

impl EventQueue {
    fn new() -> Self {
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        Self {
            pending: Default::default(),
            wake_tx,
            wake_rx,
        }
    }

    fn push(&self, event: PathEvent) {
        let mut pending = self.pending.lock();
        let wake = pending.is_empty();
        pending.entry(event.path).or_default().record(event.kind);
        if wake {
            self.wake_tx.try_send(()).ok();
        }
    }

    fn take(&self) -> PendingEvents {
        std::mem::take(&mut *self.pending.lock())
    }
}

pub(crate) async fn watch_directory(
    fs: Arc<dyn DirectoryWatchFs>,
    executor: BackgroundExecutor,
    path: &Path,
    options: WatchOptions,
) -> Result<BoxStream<'static, Vec<PathEvent>>> {
    if (options.is_excluded)(path) {
        return Ok(stream::pending().boxed());
    }
    let watch = DirectoryWatch {
        fs,
        executor: executor.clone(),
        logical_root: path.to_owned(),
        options,
    };
    let mut binding = if watch.fs.is_dir(path).await {
        Binding::Active(watch.bind_root(Traversal::InstallWatches).await?)
    } else {
        Binding::Missing
    };
    let (batches_tx, batches_rx) = async_channel::bounded(1);
    let task = executor.spawn(async move {
        loop {
            let mut changes = ChangeBatch::default();
            binding = watch.wait_for_changes(binding, &mut changes).await;
            let events = changes.into_events();
            if !events.is_empty() && batches_tx.send(events).await.is_err() {
                break;
            }
        }
    });
    Ok(
        stream::unfold((batches_rx, task), |(batches_rx, task)| async move {
            let batch = batches_rx.recv().await.ok()?;
            Some((batch, (batches_rx, task)))
        })
        .boxed(),
    )
}

struct DirectoryWatch {
    fs: Arc<dyn DirectoryWatchFs>,
    executor: BackgroundExecutor,
    logical_root: PathBuf,
    options: WatchOptions,
}

enum Traversal<'a> {
    InstallWatches,
    DiscoverChanges(&'a mut ChangeBatch),
    Restore {
        paths_to_scan: &'a BTreeSet<PathBuf>,
        changes: &'a mut ChangeBatch,
    },
}

impl Traversal<'_> {
    fn entries(&self) -> WatchEntries {
        match self {
            Self::InstallWatches | Self::Restore { .. } => WatchEntries::Directories,
            Self::DiscoverChanges(_) => WatchEntries::All,
        }
    }

    fn report_entry(&mut self, mapped: Option<PathBuf>, physical: impl Into<PathBuf>) {
        if let Self::DiscoverChanges(changes) = self {
            changes.confirm_present(mapped.unwrap_or_else(|| physical.into()));
        }
    }
}

impl DirectoryWatch {
    fn register(
        &self,
        path: &Path,
        role: RegistrationRole,
        callback: impl Fn(&Event, &WatchedDirectory) + Send + Sync + 'static,
    ) -> Result<Registration> {
        let mode = role.recursive_mode(self.options.scope);
        let watcher = self.fs.watcher(mode, self.fs.requires_poll_watcher(path));
        let directory = WatchedDirectory {
            path: path.into(),
            role,
            scope: role.event_scope(self.options.scope, watcher),
            case_insensitive: !self.fs.is_path_case_sensitive(path),
        };
        let id = watcher
            .add_registration(
                directory.path.clone(),
                directory.case_insensitive,
                role != RegistrationRole::Subdirectory,
                move |event| callback(event, &directory),
            )?
            .ok_or_else(|| {
                notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(path.to_owned())
            })?;
        Ok(Registration {
            watcher: watcher.clone(),
            id,
        })
    }

    async fn bind_root(&self, traversal: Traversal<'_>) -> Result<RootBinding> {
        let canonical = self.fs.canonicalize(&self.logical_root).await?;
        let root = SanitizedPath::new(&canonical).as_path();
        let events = Arc::new(EventQueue::new());

        // Windows reports a rename of the watched directory to its parent,
        // not to the directory itself.
        let parent_watch = if cfg!(windows)
            && !self.fs.is_fake()
            && !self.fs.requires_poll_watcher(root)
            && let Some(parent) = root.parent()
        {
            match self.watch_root_removal(parent, root.to_owned(), events.clone()) {
                Ok(watch) => Some(watch),
                Err(error) => {
                    if is_max_files_watch_error(&error) {
                        return Err(error);
                    }
                    log::warn!("cannot watch parent {parent:?} for root renames: {error:#}");
                    None
                }
            }
        } else {
            None
        };
        let mut binding = RootBinding {
            root: root.to_owned(),
            _parent_watch: parent_watch,
            events,
            registrations: BTreeMap::new(),
            retry: BTreeSet::new(),
            retry_timer: None,
        };
        binding.watch_subtree(self, root.to_owned(), traversal)?;
        Ok(binding)
    }

    fn watch_root_removal(
        &self,
        parent: &Path,
        root: PathBuf,
        events: Arc<EventQueue>,
    ) -> Result<Registration> {
        self.register(parent, RegistrationRole::Guard, move |event, directory| {
            if event.paths.iter().enumerate().any(|(index, path)| {
                event_kind(event, index) == Some(PathEventKind::Removed)
                    && path_is_under(
                        SanitizedPath::new(&root),
                        SanitizedPath::new(path),
                        directory.case_insensitive,
                    )
            }) {
                events.push(PathEvent {
                    path: root.clone(),
                    kind: Some(PathEventKind::Removed),
                });
            }
        })
    }

    async fn wait_for_changes(&self, binding: Binding, changes: &mut ChangeBatch) -> Binding {
        let paths_to_scan = match binding {
            Binding::Missing => {
                if !self.fs.is_dir(&self.logical_root).await {
                    self.wait_for_missing_component().await;
                    return Binding::Missing;
                }
                return self.bind_new_root(changes).await;
            }
            Binding::Active(mut active) => {
                let work = active.wait_for_work(self).await;
                let update = active.collect_changes(self, work, changes);
                match active.update_coverage(self, update, changes) {
                    Binding::Restoring(paths) => paths,
                    Binding::Missing => {
                        if self.fs.is_dir(&self.logical_root).await {
                            return self.bind_new_root(changes).await;
                        }
                        return Binding::Missing;
                    }
                    binding => return binding,
                }
            }
            Binding::Restoring(paths) => {
                self.executor.timer(poll_interval()).await;
                paths
            }
        };
        match self.restore_root(&paths_to_scan, changes).await {
            Ok(binding) => binding,
            Err(error) => {
                log::warn!("cannot restore directory watches: {error:#}");
                Binding::Restoring(paths_to_scan)
            }
        }
    }

    async fn bind_new_root(&self, changes: &mut ChangeBatch) -> Binding {
        match self.bind_root(Traversal::DiscoverChanges(changes)).await {
            Ok(binding) => {
                changes.confirm_present(self.logical_root.clone());
                Binding::Active(binding)
            }
            Err(error) => {
                log::warn!(
                    "cannot restart watch for {:?}: {error:#}",
                    self.logical_root
                );
                self.executor.timer(poll_interval()).await;
                Binding::Missing
            }
        }
    }

    async fn restore_root(
        &self,
        paths_to_scan: &BTreeSet<PathBuf>,
        changes: &mut ChangeBatch,
    ) -> Result<Binding> {
        if !self
            .fs
            .metadata(&self.logical_root)
            .await?
            .is_some_and(|entry| entry.is_dir)
        {
            return Ok(Binding::Missing);
        }
        let traversal = Traversal::Restore {
            paths_to_scan,
            changes,
        };
        Ok(Binding::Active(self.bind_root(traversal).await?))
    }

    async fn wait_for_missing_component(&self) {
        for ancestor in self.logical_root.ancestors().skip(1) {
            if !self.fs.is_dir(ancestor).await {
                continue;
            }
            let Ok(path) = self.fs.canonicalize(ancestor).await else {
                break;
            };
            let path = SanitizedPath::new(&path).as_path();
            let Some(child) = self
                .logical_root
                .strip_prefix(ancestor)
                .ok()
                .and_then(|rest| rest.components().next())
            else {
                break;
            };
            let child = path.join(child);
            let (wake_tx, wake_rx) = async_channel::bounded(1);
            let watch = self.register(path, RegistrationRole::Guard, {
                let child = child.clone();
                move |event, directory| {
                    if event.need_rescan()
                        || event.paths.iter().enumerate().any(|(index, event_path)| {
                            let event_path = SanitizedPath::new(event_path);
                            let child = SanitizedPath::new(&child);
                            path_is_under(event_path, child, directory.case_insensitive)
                                || (event_kind(event, index) == Some(PathEventKind::Removed)
                                    && path_is_under(child, event_path, directory.case_insensitive))
                        })
                    {
                        wake_tx.try_send(()).ok();
                    }
                }
            });
            let _watch = match watch {
                Ok(watch) => watch,
                Err(error) => {
                    log::warn!("cannot watch ancestor {path:?}: {error:#}");
                    break;
                }
            };
            while !self.fs.is_dir(&child).await {
                futures::select! {
                    _ = wake_rx.recv().fuse() => return,
                    _ = self.executor.timer(poll_interval()).fuse() => {},
                }
                if !self
                    .fs
                    .canonicalize(ancestor)
                    .await
                    .is_ok_and(|current| SanitizedPath::new(&current).as_path() == path)
                {
                    return;
                }
            }
            return;
        }
        self.executor.timer(poll_interval()).await;
    }
}

enum Binding {
    Active(RootBinding),
    Missing,
    Restoring(BTreeSet<PathBuf>),
}

#[derive(Default)]
struct CoverageUpdate {
    root_invalidated: bool,
    restore: bool,
    invalidated: Vec<PathBuf>,
    paths_to_scan: BTreeSet<PathBuf>,
}

struct RootBinding {
    root: PathBuf,
    _parent_watch: Option<Registration>,
    events: Arc<EventQueue>,
    registrations: BTreeMap<PathBuf, Registration>,
    retry: BTreeSet<PathBuf>,
    retry_timer: Option<Timer>,
}

impl RootBinding {
    fn watch_subtree(
        &mut self,
        watch: &DirectoryWatch,
        path: PathBuf,
        mut traversal: Traversal<'_>,
    ) -> Result<()> {
        let scope = watch.options.scope;
        let depth = path.strip_prefix(&self.root)?.components().count();
        let mut pending = vec![(path, depth)];
        let mut deferred = Vec::new();
        while let Some((path, depth)) = pending.pop() {
            if !scope.includes_depth(depth + 1) || self.registrations.contains_key(&path) {
                continue;
            }

            // Restore existing watches first so new directories can't use up the remaining
            // watch slots. The new binding then watches each deferred directory before
            // scanning it to catch entries created during the switch.
            if let Traversal::Restore { paths_to_scan, .. } = &traversal
                && paths_to_scan.contains(&path)
            {
                deferred.push(path);
                continue;
            }

            // Watch before reading so changes during enumeration aren't lost. A directory
            // moved into the tree can arrive without events for any of its contents.
            let registration = if self.has_recursive_backend() {
                None
            } else {
                let Some(registration) = self.register_directory(watch, &path, &traversal)? else {
                    continue;
                };
                Some(registration)
            };
            let recursive = registration
                .as_ref()
                .is_none_or(|registration| registration.watcher.is_recursive());
            if let Err(error) =
                self.visit_children(watch, &path, depth, recursive, &mut traversal, &mut pending)
            {
                log::warn!("cannot read watched directory {path:?}: {error:#}");
            }
            if let Some(registration) = registration {
                self.registrations.insert(path, registration);
            }
        }
        if let Traversal::Restore { changes, .. } = traversal {
            for path in deferred {
                self.watch_subtree(watch, path, Traversal::DiscoverChanges(changes))?;
            }
        }
        Ok(())
    }

    fn register_directory(
        &mut self,
        watch: &DirectoryWatch,
        path: &Path,
        traversal: &Traversal<'_>,
    ) -> Result<Option<Registration>> {
        let role = if path == self.root {
            RegistrationRole::Root
        } else {
            RegistrationRole::Subdirectory
        };
        let events = self.events.clone();
        let error = match watch.register(path, role, move |event, directory| {
            directory.dispatch(event, &events);
        }) {
            Ok(registration) => return Ok(Some(registration)),
            Err(error) => error,
        };

        if is_max_files_watch_error(&error) {
            if role == RegistrationRole::Root || !matches!(traversal, Traversal::DiscoverChanges(_))
            {
                return Err(error).with_context(|| {
                    format!("native watch limit reached while watching {path:?}")
                });
            }
            self.retry.insert(path.to_owned());
            self.retry_timer.get_or_insert_with(|| {
                watch
                    .executor
                    .timer((*NATIVE_WATCH_LIMIT_COOLDOWN).max(Duration::from_millis(500)))
            });
        } else if role == RegistrationRole::Root {
            return Err(error).with_context(|| format!("watching directory {path:?}"));
        } else {
            log::warn!("cannot watch {path:?}: {error:#}");
        }
        Ok(None)
    }

    fn visit_children(
        &self,
        watch: &DirectoryWatch,
        path: &Path,
        depth: usize,
        recursive: bool,
        traversal: &mut Traversal<'_>,
        pending: &mut Vec<(PathBuf, usize)>,
    ) -> Result<()> {
        let descend = watch.options.scope.includes_depth(depth + 2);
        let filter = traversal.entries();
        if filter == WatchEntries::Directories && (recursive || !descend) {
            return Ok(());
        }
        watch.fs.visit_watch_entries(path, filter, &mut |entry| {
            let mapped = self.remap_path(watch, entry.path.strip_prefix(&self.root)?);
            if (watch.options.is_excluded)(mapped.as_deref().unwrap_or(&entry.path)) {
                return Ok(());
            }
            if descend && entry.is_dir {
                traversal.report_entry(mapped, entry.path.as_path());
                pending.push((entry.path, depth + 1));
            } else {
                traversal.report_entry(mapped, entry.path);
            }
            Ok(())
        })
    }

    fn remap_path(&self, watch: &DirectoryWatch, relative: &Path) -> Option<PathBuf> {
        if self.root.as_os_str() == watch.logical_root.as_os_str() {
            None
        } else if relative.as_os_str().is_empty() {
            Some(watch.logical_root.clone())
        } else {
            Some(watch.logical_root.join(relative))
        }
    }

    async fn wait_for_work(&mut self, watch: &DirectoryWatch) -> PendingWork {
        let retry_due = if let Some(timer) = &mut self.retry_timer {
            futures::select_biased! {
                _ = timer.fuse() => true,
                _ = self.events.wake_rx.recv().fuse() => false,
            }
        } else {
            self.events
                .wake_rx
                .recv()
                .await
                .expect("the queue owns its wake sender");
            false
        };
        if !retry_due && !watch.options.latency.is_zero() {
            watch.executor.timer(watch.options.latency).await;
        }

        let retry_paths = if retry_due {
            self.retry_timer = None;
            std::mem::take(&mut self.retry)
        } else {
            BTreeSet::new()
        };
        PendingWork {
            events: self.events.take(),
            retry_paths,
        }
    }

    fn collect_changes(
        &self,
        watch: &DirectoryWatch,
        work: PendingWork,
        changes: &mut ChangeBatch,
    ) -> CoverageUpdate {
        let mut update = CoverageUpdate {
            paths_to_scan: work.retry_paths,
            ..Default::default()
        };
        for (path, queued) in work.events {
            let Ok(relative) = path.strip_prefix(&self.root) else {
                continue;
            };
            let depth = relative.components().count();
            if !watch.options.scope.includes_depth(depth) {
                if queued.if_present.needs_rescan && !self.has_recursive_backend() {
                    update.restore = true;
                }
                continue;
            }
            let logical = self.remap_path(watch, relative);
            if (watch.options.is_excluded)(logical.as_deref().unwrap_or(&path)) {
                continue;
            }

            let pending = queued.resolve(|| watch.fs.path_exists(&path));
            if pending.needs_rescan && !self.has_recursive_backend() {
                update.restore = true;
            }
            let invalidates_watch =
                !matches!(pending.change, PathChange::Unchanged | PathChange::Changed);
            if depth == 0 {
                update.root_invalidated = invalidates_watch;
            } else if invalidates_watch && watch.options.scope.includes_depth(depth + 1) {
                if self.registrations.contains_key(&path) || self.retry.contains(&path) {
                    update.invalidated.push(path.clone());
                }
                if matches!(pending.change, PathChange::Removed | PathChange::Transient) {
                    update.paths_to_scan.remove(&path);
                } else {
                    update.paths_to_scan.insert(path.clone());
                }
            }
            changes.insert(logical.unwrap_or(path), pending);
        }
        update
    }

    fn update_coverage(
        mut self,
        watch: &DirectoryWatch,
        mut update: CoverageUpdate,
        changes: &mut ChangeBatch,
    ) -> Binding {
        if update.root_invalidated {
            if let Some(root) = self.registrations.get(&self.root) {
                root.mark_stale();
            }
            return Binding::Missing;
        }
        for path in update.invalidated {
            self.unwatch_subtree(&path);
        }
        if update.restore {
            update.paths_to_scan.append(&mut self.retry);
            return Binding::Restoring(update.paths_to_scan);
        }
        self.scan_unwatched_directories(watch, update.paths_to_scan, changes);
        Binding::Active(self)
    }

    fn unwatch_subtree(&mut self, path: &Path) {
        if self.registrations.contains_key(path) {
            self.registrations.retain(|entry, registration| {
                if entry.starts_with(path) {
                    registration.mark_stale();
                    false
                } else {
                    true
                }
            });
            self.retry.retain(|entry| !entry.starts_with(path));
        } else {
            self.retry.remove(path);
        }
    }

    fn scan_unwatched_directories(
        &mut self,
        watch: &DirectoryWatch,
        paths: BTreeSet<PathBuf>,
        changes: &mut ChangeBatch,
    ) {
        let mut paths = paths.into_iter().peekable();
        while let Some(path) = paths.next() {
            while paths.next_if(|child| child.starts_with(&path)).is_some() {}
            let Ok(relative) = path.strip_prefix(&self.root) else {
                continue;
            };
            let mut directory = self.root.clone();
            if !relative.components().all(|component| {
                directory.push(component);
                watch.fs.is_directory_without_following_links(&directory)
            }) {
                continue;
            }
            if let Err(error) = self.watch_subtree(watch, path, Traversal::DiscoverChanges(changes))
            {
                log::warn!("cannot watch new directory: {error:#}");
            }
        }
    }

    fn has_recursive_backend(&self) -> bool {
        self.registrations
            .get(&self.root)
            .is_some_and(|root| root.watcher.is_recursive())
    }
}

impl WatchedDirectory {
    fn relative_path<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        if let Ok(relative) = path.strip_prefix(&self.path) {
            return Some(relative);
        }
        if !self.case_insensitive
            || !path_is_under(
                SanitizedPath::new(path),
                SanitizedPath::new(&self.path),
                true,
            )
        {
            return None;
        }
        let mut components = path.components();
        components.nth(self.path.components().count().saturating_sub(1));
        Some(components.as_path())
    }

    fn dispatch(&self, event: &Event, events: &EventQueue) {
        // For a matched rename, notify's inotify backend emits Both in addition to From and To.
        if !event.need_rescan()
            && cfg!(target_os = "linux")
            && event.tracker().is_some()
            && matches!(
                event.kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both))
            )
        {
            return;
        }
        let directory = self.path.as_ref();
        let is_root = self.role == RegistrationRole::Root;
        if event.need_rescan() && !is_root {
            return;
        }
        if event.need_rescan() && event.paths.is_empty() {
            events.push(PathEvent {
                path: directory.to_owned(),
                kind: Some(PathEventKind::Rescan),
            });
            return;
        }
        for (index, path) in event.paths.iter().enumerate() {
            let path = SanitizedPath::new(path).as_path();
            let kind = event_kind(event, index);
            let Some(relative) = self.relative_path(path) else {
                if is_root
                    && matches!(kind, Some(PathEventKind::Removed | PathEventKind::Rescan))
                    && path_is_under(
                        SanitizedPath::new(directory),
                        SanitizedPath::new(path),
                        self.case_insensitive,
                    )
                {
                    events.push(PathEvent {
                        path: directory.to_owned(),
                        kind,
                    });
                }
                continue;
            };
            if !event.need_rescan() && !self.scope.covers_relative(relative) {
                continue;
            }
            if !is_root && relative.as_os_str().is_empty() {
                continue;
            }
            events.push(PathEvent {
                path: directory.join(relative),
                kind,
            });
        }
    }
}

fn event_kind(event: &Event, index: usize) -> Option<PathEventKind> {
    use PathEventKind::*;
    if event.need_rescan() {
        return Some(Rescan);
    }
    match event.kind {
        EventKind::Create(_) => Some(Created),
        EventKind::Remove(_) => Some(Removed),
        EventKind::Modify(ModifyKind::Name(rename)) => match rename {
            RenameMode::From => Some(Removed),
            RenameMode::To => Some(Created),
            RenameMode::Both => Some(if index == 0 { Removed } else { Created }),
            RenameMode::Any | RenameMode::Other => None,
        },
        _ => Some(Changed),
    }
}

#[derive(Clone, Copy, Default)]
enum PathChange {
    #[default]
    Unchanged,
    Changed,
    Created,
    Removed,
    Replaced,
    Transient,
}

#[derive(Clone, Copy, Default)]
struct PendingChange {
    change: PathChange,
    needs_rescan: bool,
}

impl PendingChange {
    fn record(&mut self, kind: PathEventKind) {
        use PathChange::*;
        use PathEventKind as Kind;

        self.change = match (self.change, kind) {
            (Removed | Replaced, Kind::Created) => Replaced,
            (_, Kind::Created) => Created,
            (Created | Transient, Kind::Removed) => Transient,
            (_, Kind::Removed) => Removed,
            (Unchanged, Kind::Changed) => Changed,
            (current, Kind::Changed) => current,
            (current, Kind::Rescan) => {
                self.needs_rescan = true;
                current
            }
        };
    }

    fn into_kind(self) -> Option<PathEventKind> {
        use PathChange::*;

        match (self.change, self.needs_rescan) {
            (Created, _) => Some(PathEventKind::Created),
            (Removed, _) => Some(PathEventKind::Removed),
            (_, true) => Some(PathEventKind::Rescan),
            (Changed | Replaced, false) => Some(PathEventKind::Changed),
            (Unchanged | Transient, false) => None,
        }
    }
}

#[derive(Default)]
struct ChangeBatch {
    paths: BTreeMap<PathBuf, PendingChange>,
}

impl ChangeBatch {
    fn insert(&mut self, path: PathBuf, change: PendingChange) {
        if change.into_kind().is_some() {
            self.paths.insert(path, change);
        }
    }

    fn confirm_present(&mut self, path: PathBuf) {
        let pending = self.paths.entry(path).or_default();
        if matches!(
            pending.change,
            PathChange::Unchanged | PathChange::Transient | PathChange::Removed
        ) {
            pending.record(PathEventKind::Created);
        }
    }

    fn into_events(self) -> Vec<PathEvent> {
        self.paths
            .into_iter()
            .filter_map(|(path, change)| {
                Some(PathEvent {
                    path,
                    kind: Some(change.into_kind()?),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_watcher::OsWatcherKind;
    use PathEventKind::*;

    #[gpui::test]
    fn diagnostics_capture_shallow_watches_created_after_recording_starts(
        cx: &gpui::TestAppContext,
    ) {
        let fs = RealFs::new(None, cx.executor());
        let recording = fs
            .record_watcher_diagnostics()
            .expect("local diagnostics are supported");
        for poll in [false, true] {
            let watcher = fs.watcher(RecursiveMode::NonRecursive, poll);
            watcher.event_sink()(Ok(Event::new(EventKind::Any).add_path("file".into())));
        }
        let snapshot = recording.snapshot();
        let backends = snapshot
            .events
            .iter()
            .map(|event| event.backend)
            .collect::<Vec<_>>();
        assert_eq!(backends, [OsWatcherKind::Native, OsWatcherKind::Poll]);
    }

    #[cfg(feature = "test-support")]
    fn watch_options(scope: WatchScope) -> WatchOptions {
        WatchOptions {
            scope,
            is_excluded: Arc::new(|_| false),
            latency: Duration::ZERO,
        }
    }

    #[cfg(feature = "test-support")]
    fn exhaust_watch_limit(fs: &crate::FakeFs) {
        fs.directory_watcher.state.lock().cooldown_until =
            Some(std::time::Instant::now() + Duration::from_secs(60));
    }

    #[cfg(feature = "test-support")]
    fn restore_watch_capacity(fs: &crate::FakeFs) {
        fs.directory_watcher.state.lock().cooldown_until = None;
    }

    #[cfg(feature = "test-support")]
    fn created(path: PathBuf) -> PathEvent {
        PathEvent {
            path,
            kind: Some(Created),
        }
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn retrying_a_failed_restore_only_reports_entries_in_new_subtrees(
        executor: BackgroundExecutor,
    ) {
        let fs = crate::FakeFs::new(executor.clone());
        let root = Path::new(util::path!("/repo"));
        let existing = root.join("existing");
        fs.create_dir(&existing)
            .await
            .expect("test directory is writable");
        let mut events = fs
            .watch_directory(root, watch_options(WatchScope::Unbounded))
            .await
            .expect("initial watches fit within the limit");

        exhaust_watch_limit(&fs);
        let new = root.join("new");
        fs.create_dir(&new).await.expect("root is writable");
        assert_eq!(events.next().await, Some(vec![created(new.clone())]));
        let missed = new.join("missed");
        fs.insert_file(&missed, Vec::new()).await;
        fs.simulate_watcher_overflow(root);
        assert_eq!(
            events.next().await,
            Some(vec![PathEvent {
                path: root.to_owned(),
                kind: Some(Rescan),
            }])
        );

        restore_watch_capacity(&fs);
        executor.advance_clock(poll_interval());
        assert_eq!(events.next().await, Some(vec![created(missed)]));
        let file = existing.join("after-restore");
        fs.insert_file(&file, Vec::new()).await;
        assert_eq!(events.next().await, Some(vec![created(file)]));
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn watch_limit_fails_initial_registration_but_retries_only_new_subtrees(
        executor: BackgroundExecutor,
    ) {
        let fs = crate::FakeFs::new(executor.clone());
        let root = Path::new(util::path!("/repo"));
        let existing = root.join("existing");
        fs.create_dir(&existing)
            .await
            .expect("test directory is writable");
        let depth_two = WatchScope::UpTo(2usize.try_into().expect("depth is positive"));
        let shallow = fs
            .watch_directory(root, watch_options(WatchScope::CHILDREN))
            .await
            .expect("root exists");
        exhaust_watch_limit(&fs);
        let result = fs.watch_directory(root, watch_options(depth_two)).await;
        let Err(error) = result else {
            panic!("a watch missing an existing subtree cannot be ready");
        };
        assert!(is_max_files_watch_error(&error));
        drop(shallow);
        executor.run_until_parked();
        assert!(fs.registered_watch_paths().is_empty());

        restore_watch_capacity(&fs);
        let mut events = fs
            .watch_directory(root, watch_options(depth_two))
            .await
            .expect("capacity is available");
        exhaust_watch_limit(&fs);
        let new = root.join("new");
        fs.create_dir(&new).await.expect("root is writable");
        executor.run_until_parked();
        assert_eq!(events.next().await, Some(vec![created(new.clone())]));
        let healthy = existing.join("active");
        fs.insert_file(&healthy, Vec::new()).await;
        assert_eq!(events.next().await, Some(vec![created(healthy)]));
        let missed = new.join("missed");
        fs.create_dir(&missed)
            .await
            .expect("the unwatched directory exists");
        fs.insert_file(missed.join("outside"), Vec::new()).await;
        let reads = fs.read_dir_call_count();
        restore_watch_capacity(&fs);
        executor.advance_clock(*NATIVE_WATCH_LIMIT_COOLDOWN + Duration::from_secs(1));
        assert_eq!(events.next().await, Some(vec![created(missed)]));
        assert_eq!(fs.read_dir_call_count() - reads, 1);

        exhaust_watch_limit(&fs);
        let pending = root.join("pending");
        fs.create_dir(&pending).await.expect("root is writable");
        assert_eq!(events.next().await, Some(vec![created(pending.clone())]));
        let file = pending.join("during-cooldown");
        fs.insert_file(&file, Vec::new()).await;
        restore_watch_capacity(&fs);
        fs.simulate_watcher_overflow(root);
        assert_eq!(
            events.next().await,
            Some(vec![
                PathEvent {
                    path: root.to_owned(),
                    kind: Some(Rescan)
                },
                created(file),
            ])
        );
    }

    #[test]
    fn a_missing_rename_source_is_removed_even_with_create_and_write_flags() {
        let mut change = QueuedChange::default();
        for kind in [Some(Created), None, Some(Changed)] {
            change.record(kind);
        }
        assert_eq!(change.resolve(|| false).into_kind(), Some(Removed));
    }

    #[test]
    fn ambiguous_renames_preserve_surrounding_changes() {
        let mut replacement = QueuedChange::default();
        for kind in [Some(Removed), Some(Created), None] {
            replacement.record(kind);
        }
        assert_eq!(replacement.resolve(|| true).into_kind(), Some(Changed));

        for (exists, expected) in [(true, Rescan), (false, Removed)] {
            let mut change = QueuedChange::default();
            for kind in [Some(Removed), None, None, Some(Rescan)] {
                change.record(kind);
            }
            assert_eq!(
                change.resolve(|| exists).into_kind(),
                Some(expected),
                "exists={exists}"
            );
        }
    }

    #[test]
    fn coalesces_changes_without_losing_rescans() {
        let cases: &[(&[PathEventKind], Option<PathEventKind>)] = &[
            (&[Rescan, Created], Some(Created)),
            (&[Removed, Rescan], Some(Removed)),
            (&[Changed, Removed], Some(Removed)),
            (&[Created, Changed], Some(Created)),
            (&[Removed, Changed], Some(Removed)),
            (&[Removed, Created, Created], Some(Changed)),
            (&[Removed, Created, Changed, Created], Some(Changed)),
            (&[Rescan, Created, Removed], Some(Rescan)),
            (&[Created, Removed, Rescan, Removed], Some(Rescan)),
            (&[Created, Removed, Changed], None),
            (&[Rescan, Changed], Some(Rescan)),
            (&[Changed, Rescan], Some(Rescan)),
            (&[Created, Removed, Removed], None),
        ];
        for &(events, expected) in cases {
            let mut change = QueuedChange::default();
            for &kind in events {
                change.record(Some(kind));
            }
            let change = change.resolve(|| unreachable!("all event kinds are known"));
            assert_eq!(change.into_kind(), expected, "{events:?}");
        }
    }

    fn drain_events(queue: &EventQueue) -> Vec<(PathBuf, Option<PathEventKind>)> {
        queue
            .take()
            .into_iter()
            .map(|(path, change)| {
                let change = change.resolve(|| unreachable!("all event kinds are known"));
                (path, change.into_kind())
            })
            .collect()
    }

    #[test]
    fn recursive_watch_filters_deep_events_before_queueing_but_keeps_rescans() {
        let queue = EventQueue::new();
        let watch = WatchedDirectory {
            path: Path::new("packages").into(),
            role: RegistrationRole::Root,
            scope: WatchScope::UpTo(2usize.try_into().expect("depth is positive")),
            case_insensitive: false,
        };
        let manifest = watch.path.join("a/package.json");
        let deep = watch.path.join("a/src/main.rs");
        let event = Event::new(EventKind::Any)
            .add_path(manifest.clone())
            .add_path(deep.clone());
        watch.dispatch(&event, &queue);
        assert_eq!(drain_events(&queue), [(manifest, Some(Changed))]);

        let rescan = Event::new(EventKind::Other)
            .set_flag(notify::event::Flag::Rescan)
            .add_path(deep.clone());
        watch.dispatch(&rescan, &queue);
        assert_eq!(drain_events(&queue), [(deep, Some(Rescan))]);
    }

    #[test]
    fn combined_rename_uses_original_path_positions_when_only_one_side_is_watched() {
        let queue = EventQueue::new();
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path("from/file".into())
            .add_path("to/file".into());
        for directory in ["from", "to"] {
            let watch = WatchedDirectory {
                path: Path::new(directory).into(),
                role: RegistrationRole::Root,
                scope: WatchScope::CHILDREN,
                case_insensitive: false,
            };
            watch.dispatch(&event, &queue);
        }
        assert_eq!(
            drain_events(&queue),
            [
                (PathBuf::from("from/file"), Some(Removed)),
                (PathBuf::from("to/file"), Some(Created)),
            ]
        );
    }
}
