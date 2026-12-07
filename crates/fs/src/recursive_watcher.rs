use crate::{
    Fs, MTime, Metadata, PathEvent, PathEventKind, WatchScope,
    fs_watcher::{FsWatcher, WatchKey, path_is_under},
};
use anyhow::{Context as _, Result, ensure};
use futures::{FutureExt as _, Stream, StreamExt as _, TryStreamExt as _, stream::BoxStream};
use gpui::BackgroundExecutor;
use scheduler::Timer;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use util::paths::{SanitizedPath, normalize_path};

type ChangeSet = BTreeMap<PathBuf, PathEventKind>;

const SCAN_RETRY_DELAY: Duration = Duration::from_secs(1);

fn lists_at_depth(scope: WatchScope, depth: usize) -> bool {
    depth
        .checked_add(1)
        .is_some_and(|depth| scope.includes_depth(depth))
}

fn listing_watch_scope(scope: WatchScope) -> WatchScope {
    match scope {
        WatchScope::UpTo(_) => WatchScope::UpTo(1),
        WatchScope::Unbounded => WatchScope::Unbounded,
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Fingerprint {
    inode: u64,
    mtime: MTime,
    len: u64,
    is_dir: bool,
    is_symlink: bool,
    is_fifo: bool,
}

impl From<Metadata> for Fingerprint {
    fn from(metadata: Metadata) -> Self {
        Self {
            inode: metadata.inode,
            mtime: metadata.mtime,
            len: metadata.len,
            is_dir: metadata.is_dir,
            is_symlink: metadata.is_symlink,
            is_fifo: metadata.is_fifo,
        }
    }
}

fn get_parent_watch<'a>(
    fs: &dyn Fs,
    path: &'a Path,
    scope: WatchScope,
) -> Option<(&'a Path, WatchScope)> {
    // Native events on the parent reveal replacements. Polling the parent would
    // repeatedly scan unrelated siblings as well.
    let parent = path.parent()?;
    if fs.requires_poll_watcher(parent) {
        return None;
    }
    Some((parent, listing_watch_scope(scope)))
}

/// The scanned state of a directory entry or the watch root.
#[derive(Clone, PartialEq, Eq)]
struct FsEntry {
    metadata: Fingerprint,
    physical_path: Option<Box<Path>>,
}

impl FsEntry {
    async fn read(fs: &dyn Fs, path: &Path) -> Result<Option<Self>> {
        let Some(metadata) = fs.metadata(path).await? else {
            return Ok(None);
        };

        let physical_path = if metadata.is_dir || metadata.is_symlink {
            match fs.canonicalize(path).await {
                Ok(physical_path) => {
                    let normalized = normalize_path(&physical_path);
                    Some(SanitizedPath::new(&normalized).as_path().into())
                }
                Err(error) if error.downcast_ref().is_some_and(crate::is_unresolved_path) => {
                    if !metadata.is_symlink {
                        return Ok(None);
                    }
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        Ok(Some(Self {
            metadata: metadata.into(),
            physical_path,
        }))
    }

    fn directory(&self) -> Option<&Path> {
        self.physical_path
            .as_deref()
            .filter(|_| self.metadata.is_dir)
    }

    fn file_target(&self) -> Option<&Path> {
        self.physical_path
            .as_deref()
            .filter(|_| !self.metadata.is_dir)
    }

    fn has_unresolved_target(&self) -> bool {
        self.metadata.is_symlink && self.physical_path.is_none()
    }

    fn is_same_regular_file(&self, previous: &Self) -> bool {
        let regular_file = |entry: &Self| {
            entry.physical_path.is_none() && !entry.metadata.is_symlink && !entry.metadata.is_fifo
        };
        regular_file(self)
            && regular_file(previous)
            && self.metadata.inode == previous.metadata.inode
    }

    fn indexed_target(&self) -> Option<(&Path, bool, bool)> {
        Some((
            self.physical_path.as_deref()?,
            self.metadata.is_dir,
            self.metadata.is_symlink,
        ))
    }

    fn target_watches<'a>(
        &'a self,
        fs: &dyn Fs,
        entry_scope: WatchScope,
    ) -> impl Iterator<Item = (&'a Path, WatchScope)> + use<'a> {
        let target_watch = self
            .physical_path
            .as_deref()
            .filter(|_| self.metadata.is_symlink || !self.metadata.is_dir)
            .map(|path| (path, entry_scope));

        [
            target_watch,
            target_watch.and_then(|(path, scope)| get_parent_watch(fs, path, scope)),
        ]
        .into_iter()
        .flatten()
    }
}

fn classify_entry_change(old: Option<&FsEntry>, new: Option<&FsEntry>) -> Option<PathEventKind> {
    match (old, new) {
        (None, Some(_)) => Some(PathEventKind::Created),
        (Some(_), None) => Some(PathEventKind::Removed),
        (Some(old), Some(new)) if old != new => Some(PathEventKind::Changed),
        _ => None,
    }
}

struct Symlink {
    parent: PathBuf,
    name: OsString,
    target: Arc<Path>,
    is_directory: bool,
}

#[derive(Clone, Default)]
struct FsSnapshot {
    root: Option<FsEntry>,
    directories: HashMap<PathBuf, Arc<BTreeMap<Box<OsStr>, FsEntry>>>,
    // Shortest logical distance for directories with a finite listing budget.
    listing_depths: Arc<HashMap<PathBuf, usize>>,
    parents: Arc<HashMap<PathBuf, Vec<(PathBuf, OsString)>>>,
    symlinks: Arc<HashMap<WatchKey, Vec<Symlink>>>,
    /// Lets events with different casing find the path stored in `directories`.
    directory_index: Arc<HashMap<WatchKey, PathBuf>>,
    /// Scanned directories, symlink targets, and their ancestors. When the backend
    /// reports a rescan for a parent, the watcher checks this set to find out
    /// whether the rescan covers any tracked path without searching every target.
    relevance_ancestors: Arc<HashSet<WatchKey>>,
}

impl FsSnapshot {
    fn root_directory(&self) -> Option<&Path> {
        self.root.as_ref().and_then(FsEntry::directory)
    }

    fn visit_listable_directories(
        &self,
        scope: WatchScope,
        mut record_depth: impl FnMut(&Path, usize),
        mut record_route: impl FnMut(&Path, &OsStr, &Path),
    ) {
        let mut visited = HashSet::new();
        let mut pending = VecDeque::new();
        if let Some(root) = self.root_directory()
            && lists_at_depth(scope, 0)
        {
            visited.insert(root);
            pending.push_back((root, 0));
        }
        while let Some((parent, depth)) = pending.pop_front() {
            record_depth(parent, depth);
            let child_depth = depth + 1;
            if !lists_at_depth(scope, child_depth) {
                continue;
            }
            let Some(entries) = self.directories.get(parent) else {
                continue;
            };
            for (name, entry) in entries.as_ref() {
                let Some(child) = entry.directory() else {
                    continue;
                };
                record_route(parent, name, child);
                // The first route found by breadth-first traversal is the shortest.
                if visited.insert(child) {
                    pending.push_back((child, child_depth));
                }
            }
        }
    }

    fn rebuild_indexes(&mut self, fs: &dyn Fs, scope: WatchScope) {
        let mut listing_depths = HashMap::new();
        let mut parents = HashMap::<_, Vec<_>>::new();
        self.visit_listable_directories(
            scope,
            |directory, depth| {
                if scope != WatchScope::Unbounded {
                    listing_depths.insert(directory.to_path_buf(), depth);
                }
            },
            |parent, name, child| {
                parents
                    .entry(child.to_path_buf())
                    .or_default()
                    .push((parent.to_path_buf(), name.to_os_string()));
            },
        );
        let root = self.root.as_ref().and_then(FsEntry::directory);
        self.directories.retain(|path, _| {
            (lists_at_depth(scope, 0) && Some(path.as_path()) == root) || parents.contains_key(path)
        });

        // Backreferences let physical events reach every logical alias,
        // including links to files outside the watched tree.
        let mut symlinks = HashMap::<_, Vec<_>>::new();
        let mut folded_target_paths = HashMap::<&Path, Arc<Path>>::new();
        let mut directory_index = HashMap::new();
        let mut relevance_ancestors = HashSet::new();
        let mut index_path_and_ancestors = |path: &Path| {
            let case_insensitive = !fs.is_path_case_sensitive(path);
            let key = WatchKey::new(path, case_insensitive);
            relevance_ancestors.insert(key.clone());
            relevance_ancestors.extend(
                path.ancestors()
                    .skip(1)
                    .map(|ancestor| WatchKey::new(ancestor, case_insensitive)),
            );
            key
        };
        for (parent, entries) in &self.directories {
            let key = index_path_and_ancestors(parent);
            if matches!(key, WatchKey::Folded(_)) {
                directory_index.insert(key, parent.clone());
            }
            for (name, entry) in entries.as_ref() {
                if !entry.metadata.is_symlink {
                    continue;
                }
                let Some(target) = entry.physical_path.as_deref() else {
                    continue;
                };
                let group = symlinks.entry(index_path_and_ancestors(target));
                // A folded lookup key is not a filesystem path. Share the path
                // only with aliases that resolved to the same physical spelling.
                let target_path = match group.key() {
                    WatchKey::Exact(path) => path.clone(),
                    WatchKey::Folded(_) => folded_target_paths
                        .entry(target)
                        .or_insert_with(|| Arc::from(target))
                        .clone(),
                };
                group.or_default().push(Symlink {
                    parent: parent.clone(),
                    name: name.to_os_string(),
                    target: target_path,
                    is_directory: entry.metadata.is_dir,
                });
            }
        }
        if scope != WatchScope::Unbounded {
            self.listing_depths = Arc::new(listing_depths);
        }
        self.parents = Arc::new(parents);
        self.symlinks = Arc::new(symlinks);
        self.directory_index = Arc::new(directory_index);
        self.relevance_ancestors = Arc::new(relevance_ancestors);
    }

    fn has_tracked_path_at_or_below(&self, path: &SanitizedPath) -> bool {
        // The key records the target's volume rule, which may differ from the event
        // ancestor's own rule (or be unavailable if the reported path is gone).
        WatchKey::lookup_keys(path).any(|key| self.relevance_ancestors.contains(&key))
    }

    fn is_relevant_path(&self, path: &SanitizedPath, scope: WatchScope, is_rescan: bool) -> bool {
        if scope != WatchScope::Unbounded {
            return self.links_at(path.as_path()).next().is_some()
                || (is_rescan && self.has_tracked_path_at_or_below(path))
                || path.as_path().ancestors().take(2).any(|directory| {
                    self.directories
                        .contains_key(self.resolve_scanned_path(directory).as_ref())
                });
        }
        self.has_tracked_path_at_or_below(path)
            || path.as_path().ancestors().any(|ancestor| {
                let ancestor = SanitizedPath::new(ancestor);
                self.directories.contains_key(ancestor.as_path())
                    || WatchKey::lookup_keys(ancestor).any(|key| {
                        self.directory_index.contains_key(&key) || self.symlinks.contains_key(&key)
                    })
            })
    }

    fn links_at<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a Symlink> {
        WatchKey::lookup_keys(SanitizedPath::new(path))
            .filter_map(move |key| self.symlinks.get(&key))
            .flatten()
    }

    fn links_below(&self, path: &Path) -> impl Iterator<Item = &Symlink> {
        let path = SanitizedPath::new(path);
        let ancestors = [WatchKey::exact(path), WatchKey::folded(path)]
            .map(|key| self.relevance_ancestors.get(&key))
            .into_iter()
            .flatten();
        self.symlinks
            .iter()
            .filter(move |(target, _)| {
                ancestors
                    .clone()
                    .any(|ancestor| *target != ancestor && target.starts_with(ancestor))
            })
            .flat_map(|(_, links)| links)
    }

    fn resolve_scanned_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        if self.directory_index.is_empty() {
            return Cow::Borrowed(path);
        }
        for ancestor in path.ancestors() {
            let sanitized = SanitizedPath::new(ancestor);
            let exact_match = self.directories.contains_key(sanitized.as_path());
            let directory = match self.directory_index.get(&WatchKey::folded(sanitized)) {
                Some(directory) if !exact_match || directory.as_path() == sanitized.as_path() => {
                    directory
                }
                // On mixed volumes an exact match takes precedence over another
                // directory with the same folded key.
                _ if exact_match => return Cow::Borrowed(path),
                _ => continue,
            };
            let Ok(relative) = path.strip_prefix(ancestor) else {
                continue;
            };

            let Some(event_name) = relative
                .file_name()
                .filter(|name| relative == Path::new(name))
            else {
                return Cow::Owned(directory.join(relative));
            };
            let matched_name = self.directories.get(directory).and_then(|entries| {
                let event_name_key = WatchKey::new(Path::new(event_name), true);
                entries
                    .keys()
                    .find(|entry_name| WatchKey::new(Path::new(entry_name), true) == event_name_key)
            });
            return Cow::Owned(directory.join(matched_name.map_or(relative, Path::new)));
        }
        Cow::Borrowed(path)
    }

    fn entry_at(&self, path: &Path) -> Option<&FsEntry> {
        self.directories.get(path.parent()?)?.get(path.file_name()?)
    }

    fn logical_paths<'a>(
        &'a self,
        root: &'a Path,
        directory: &'a Path,
        scope: WatchScope,
    ) -> impl Iterator<Item = PathBuf> + 'a {
        enum Step<'a> {
            Enter(&'a Path, Option<&'a OsString>),
            Leave(&'a Path),
        }

        let root_directory = self.root_directory();
        let mut pending = Vec::new();
        if root_directory.is_some() {
            pending.push(Step::Enter(directory, None));
        }
        let mut names_from_leaf = Vec::new();
        let mut visited = HashSet::new();
        std::iter::from_fn(move || {
            while let Some(step) = pending.pop() {
                match step {
                    Step::Enter(directory, name) => {
                        let depth = names_from_leaf.len() + usize::from(name.is_some());
                        if !lists_at_depth(scope, depth) {
                            continue;
                        }
                        if !visited.insert(directory) {
                            continue;
                        }
                        names_from_leaf.extend(name);
                        pending.push(Step::Leave(directory));
                        if Some(directory) == root_directory {
                            let mut path = root.to_path_buf();
                            path.extend(names_from_leaf.iter().rev());
                            return Some(path);
                        }
                        if let Some(parents) = self.parents.get(directory) {
                            pending.extend(
                                parents
                                    .iter()
                                    .map(|(parent, name)| Step::Enter(parent, Some(name))),
                            );
                        }
                    }
                    Step::Leave(directory) => {
                        // Other aliases may reach this directory along a different route.
                        visited.remove(directory);
                        names_from_leaf.pop();
                    }
                }
            }
            None
        })
    }

    fn ancestor_directories<'a>(&'a self, root: &Path, path: &Path) -> Option<HashSet<&'a Path>> {
        let mut visited = HashSet::new();
        let Some((mut ancestor, parent)) = self
            .root_directory()
            .zip(path.strip_prefix(root).ok().and_then(Path::parent))
        else {
            return Some(visited);
        };
        // Advancing the cursor must not forget earlier directories: a link
        // can lead back to any of them, including during descendant expansion.
        for component in parent.components() {
            if !visited.insert(ancestor) {
                return None;
            }
            ancestor = self
                .directories
                .get(ancestor)?
                .get(component.as_os_str())?
                .directory()?;
        }
        visited.insert(ancestor);
        Some(visited)
    }

    fn record_descendant_changes(
        &self,
        root: &Path,
        path: &Path,
        directory: &Path,
        scope: WatchScope,
        kind: PathEventKind,
        changes: &mut ChangeSet,
    ) {
        // A link back to a directory on this path must not expand that directory again.
        let Some(visited) = self.ancestor_directories(root, path) else {
            return;
        };

        let Ok(relative) = path.strip_prefix(root) else {
            return;
        };
        let depth = relative.components().count();
        let mut pending = vec![(directory, Cow::Borrowed(path), visited, depth)];
        while let Some((physical_directory, logical_path, mut branch_visited, depth)) =
            pending.pop()
        {
            if !lists_at_depth(scope, depth) {
                continue;
            }
            if !branch_visited.insert(physical_directory) {
                continue;
            }
            let Some(entries) = self.directories.get(physical_directory) else {
                continue;
            };
            for (name, entry) in entries.as_ref() {
                let child_path = logical_path.join(name.as_ref());
                if let Some(child) = entry.directory() {
                    // A sibling route to the same directory still emits its own paths.
                    pending.push((
                        child,
                        Cow::Owned(child_path.clone()),
                        branch_visited.clone(),
                        depth + 1,
                    ));
                }
                changes
                    .entry(child_path)
                    .and_modify(|previous| {
                        // The logical path exists before and after the replacement.
                        if *previous == PathEventKind::Removed && kind == PathEventKind::Created {
                            *previous = PathEventKind::Changed;
                        }
                    })
                    .or_insert(kind);
            }
        }
    }
}

struct ScanResult {
    snapshot: FsSnapshot,
    scanned_dirs: HashMap<PathBuf, ScanCoverage>,
    directories_to_retry: HashMap<PathBuf, bool>,
}

struct ScanCoverage {
    listing_depth: usize,
    expanded_depth: Option<usize>,
}

#[derive(Default)]
struct ScanQueue(BTreeMap<usize, Vec<(PathBuf, bool)>>);

impl ScanQueue {
    fn push(&mut self, directory: PathBuf, depth: usize, recursive: bool) {
        self.0
            .entry(depth)
            .or_default()
            .push((directory, recursive));
    }

    fn pop(&mut self) -> Option<(PathBuf, usize, bool)> {
        let mut first = self.0.first_entry()?;
        let depth = *first.key();
        let (directory, recursive) = first.get_mut().pop()?;
        if first.get().is_empty() {
            first.remove_entry();
        }
        Some((directory, depth, recursive))
    }
}

enum ScanRequest<'a> {
    Initial,
    Events(&'a [PathEvent]),
    Retry,
}

enum DirectoryScanError {
    Directory(anyhow::Error),
    Watcher(anyhow::Error),
}

impl DirectoryScanError {
    fn registration(source: anyhow::Error) -> Self {
        // inotify can reject a watch for an unreadable directory before read_dir runs.
        let io_error = source.downcast_ref::<std::io::Error>().or_else(|| {
            match &source.downcast_ref::<notify::Error>()?.kind {
                notify::ErrorKind::Io(error) => Some(error),
                _ => None,
            }
        });
        if io_error.is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied) {
            Self::Directory(source)
        } else {
            Self::Watcher(source)
        }
    }

    fn into_source(self) -> anyhow::Error {
        match self {
            Self::Directory(source) | Self::Watcher(source) => source,
        }
    }
}

impl From<anyhow::Error> for DirectoryScanError {
    fn from(source: anyhow::Error) -> Self {
        Self::Directory(source)
    }
}

struct WatchedRoot {
    entry: Option<FsEntry>,
    watch_paths: HashSet<(PathBuf, WatchScope)>,
}

async fn resolve_event_path(fs: &dyn Fs, path: &Path) -> Result<PathBuf> {
    for ancestor in path.ancestors().skip(1) {
        let mut resolved = if ancestor.parent().is_none() {
            fs.canonicalize(ancestor).await?
        } else {
            let canonical = match fs.metadata(ancestor).await {
                Ok(Some(_)) => fs.canonicalize(ancestor).await,
                Ok(None) => continue,
                Err(error) => Err(error),
            };
            match canonical {
                Ok(prefix) => prefix,
                // A higher ancestor can still resolve the accessible prefix.
                Err(error)
                    if error.downcast_ref().is_some_and(|io: &std::io::Error| {
                        crate::is_unresolved_path(io)
                            || io.kind() == std::io::ErrorKind::PermissionDenied
                    }) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            }
        };
        resolved.push(path.strip_prefix(ancestor)?);
        let sanitized = SanitizedPath::new(&resolved);
        return if sanitized.as_path().as_os_str() == resolved.as_os_str() {
            Ok(resolved)
        } else {
            Ok(sanitized.to_path_buf())
        };
    }
    Ok(path.to_path_buf())
}

struct RecursiveWatcher {
    fs: Arc<dyn Fs>,
    root: PathBuf,
    scope: WatchScope,
    watcher: Arc<FsWatcher>,
    root_watches: HashSet<(PathBuf, WatchScope)>,
    snapshot: FsSnapshot,
    /// Directories awaiting another scan. `true` means the retry scans the subtree.
    ///
    /// If a directory scan fails with a local error after startup, such as a
    /// permission error while listing entries, the watcher schedules a retry and
    /// keeps the last successful listing in the snapshot. When the retry succeeds,
    /// the watcher compares the new listing with the snapshot to detect changes.
    ///
    /// If a previously scanned subdirectory disappears, the watcher schedules a
    /// subtree scan. If the subdirectory reappears at the same path before the
    /// parent scan, scanning the parent alone can leave stale entries in the snapshot.
    ///
    /// Also retry directories containing unresolved symlinks: no physical watch
    /// can signal that a missing target somewhere in the chain has appeared.
    directories_to_retry: HashMap<PathBuf, bool>,
    retry_timer: Option<Timer>,
    events: Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,

    executor: scheduler::BackgroundExecutor,
}

impl RecursiveWatcher {
    fn root_is_case_insensitive(&self) -> bool {
        !self.fs.is_path_case_sensitive(&self.root)
    }

    fn is_within_scope(
        &self,
        path: &SanitizedPath,
        root: &SanitizedPath,
        case_insensitive: bool,
    ) -> bool {
        // Folding can change how Windows parses a verbatim UNC prefix.
        // Measure depth before folding so scope still uses the original components.
        path_is_under(path, root, case_insensitive)
            && (self.scope == WatchScope::Unbounded
                || self.scope.includes_depth(
                    path.as_path()
                        .components()
                        .count()
                        .saturating_sub(root.as_path().components().count()),
                ))
    }

    /// Drops events outside the watched tree, its link targets, and their ancestors.
    /// Matches remaining paths to the snapshot on case-insensitive filesystems.
    async fn normalize_events(&mut self, events: &[PathEvent]) -> Result<Vec<PathEvent>> {
        let case_insensitive = self.root_is_case_insensitive();
        let mut normalized = Vec::with_capacity(events.len());
        let root = SanitizedPath::new(&self.root);
        let physical_directory = if self.scope == WatchScope::Unbounded {
            None
        } else {
            self.snapshot.root_directory().map(|directory| {
                (
                    SanitizedPath::new(directory),
                    !self.fs.is_path_case_sensitive(directory),
                )
            })
        };
        let file_target = self
            .snapshot
            .root
            .as_ref()
            .and_then(FsEntry::file_target)
            .map(|target| {
                (
                    SanitizedPath::new(target),
                    !self.fs.is_path_case_sensitive(target),
                )
            });

        for event in events {
            let event_path = SanitizedPath::new(&event.path);
            let is_rescan = event.kind == Some(PathEventKind::Rescan);
            let matches_file_target = file_target.is_some_and(|(target, case_insensitive)| {
                path_is_under(target, event_path, case_insensitive)
                    && (is_rescan || path_is_under(event_path, target, case_insensitive))
            });
            let matches_root_directory =
                physical_directory.is_some_and(|(directory, case_insensitive)| {
                    path_is_under(directory, event_path, case_insensitive)
                        && (is_rescan
                            || event_path.as_path().components().count()
                                == directory.as_path().components().count())
                });
            if matches_file_target || matches_root_directory {
                normalized.push(PathEvent {
                    path: self.root.clone(),
                    kind: event.kind,
                });
                continue;
            }

            let under_root = self.is_within_scope(event_path, root, case_insensitive);
            let covers_root = path_is_under(root, event_path, case_insensitive);
            if !under_root
                && !covers_root
                && !self
                    .snapshot
                    .is_relevant_path(event_path, self.scope, is_rescan)
            {
                continue;
            }

            let normalized_path = if covers_root && (under_root || is_rescan) {
                self.root.clone()
            } else if under_root && case_insensitive {
                resolve_event_path(self.fs.as_ref(), event_path.as_path()).await?
            } else {
                event_path.as_path().to_path_buf()
            };

            normalized.push(PathEvent {
                path: normalized_path,
                kind: event.kind,
            });
        }
        Ok(normalized)
    }

    async fn refresh_root_watches(&mut self) -> Result<WatchedRoot> {
        let fs = self.fs.as_ref();
        let root_scope = if lists_at_depth(self.scope, 0) {
            listing_watch_scope(self.scope)
        } else {
            self.scope
        };
        let mut watch_paths = HashSet::new();
        let mut ensure_root_watch = |path: &Path, scope| -> Result<()> {
            self.watcher.ensure(path, scope)?;
            watch_paths.insert((path.to_path_buf(), scope));
            Ok(())
        };

        if let Some((parent, scope)) = get_parent_watch(fs, &self.root, self.scope) {
            ensure_root_watch(parent, scope)?;
        }

        let mut has_symlink_ancestor = false;
        for ancestor in self.root.ancestors().skip(1) {
            if !self
                .fs
                .metadata(ancestor)
                .await?
                .is_some_and(|metadata| metadata.is_symlink)
            {
                continue;
            }
            has_symlink_ancestor = true;
            if let Some((parent, scope)) = get_parent_watch(fs, ancestor, self.scope) {
                ensure_root_watch(parent, scope)?;
            }
        }

        let entry = FsEntry::read(fs, &self.root).await?;
        if entry
            .as_ref()
            .is_none_or(|entry| !entry.metadata.is_symlink)
        {
            ensure_root_watch(&self.root, root_scope)?;
        }
        let Some(mut entry) = entry else {
            return Ok(WatchedRoot {
                entry: None,
                watch_paths,
            });
        };
        if has_symlink_ancestor && !entry.metadata.is_symlink && entry.physical_path.is_none() {
            // Some backends report the resolved path even when only an ancestor is a link.
            let target = fs.canonicalize(&self.root).await?;
            entry.physical_path = Some(SanitizedPath::new(&target).as_path().into());
        }
        if has_symlink_ancestor
            && self.scope != WatchScope::Unbounded
            && let Some(directory) = entry.directory()
        {
            ensure_root_watch(directory, root_scope)?;
        }
        let target_scope = if entry.directory().is_some() {
            root_scope
        } else {
            self.direct_entry_scope()
        };
        for (path, scope) in entry.target_watches(fs, target_scope) {
            ensure_root_watch(path, scope)?;
        }

        Ok(WatchedRoot {
            entry: Some(entry),
            watch_paths,
        })
    }

    fn physical_event_path<'a>(
        &self,
        snapshot: &'a FsSnapshot,
        root_directory: &'a Path,
        path: &'a Path,
    ) -> Cow<'a, Path> {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return Cow::Borrowed(path);
        };
        if relative.as_os_str().is_empty() {
            return Cow::Borrowed(root_directory);
        }
        let mut directory = root_directory;
        let mut remaining = relative.components().peekable();
        while let Some(component) = remaining.next() {
            if remaining.peek().is_none() {
                return Cow::Owned(directory.join(component));
            }
            let Some(child) = snapshot
                .directories
                .get(directory)
                .and_then(|entries| entries.get(component.as_os_str()))
                .and_then(FsEntry::directory)
            else {
                let mut unresolved = directory.join(component);
                unresolved.extend(remaining);
                return Cow::Owned(unresolved);
            };
            directory = child;
        }
        Cow::Borrowed(directory)
    }

    fn event_directory_target<'a>(
        &self,
        snapshot: &'a FsSnapshot,
        event_path: &Path,
        physical_path: &Path,
    ) -> Option<&'a Path> {
        let target = snapshot.entry_at(physical_path)?.directory()?;
        let remaining = event_path.strip_prefix(&self.root).ok();
        if remaining
            .is_some_and(|relative| !lists_at_depth(self.scope, relative.components().count()))
        {
            return None;
        }
        Some(target)
    }

    fn directories_to_rescan(
        &self,
        root_directory: Option<&Path>,
        events: &[PathEvent],
    ) -> (Vec<(PathBuf, bool)>, Option<HashSet<PathBuf>>) {
        let Some(root_directory) = root_directory else {
            return (Vec::new(), None);
        };
        let snapshot = &self.snapshot;
        let mut pending = Vec::new();
        let mut content_paths = Some(HashSet::new());
        for event in events {
            if event.kind == Some(PathEventKind::Rescan) {
                content_paths = None;
            }
            if event.kind == Some(PathEventKind::Rescan) && self.root.starts_with(&event.path) {
                pending.push((root_directory.to_path_buf(), true));
                continue;
            }
            let direct_links = snapshot.links_at(&event.path);
            pending.extend(direct_links.map(|link| (link.parent.clone(), false)));
            if event.kind == Some(PathEventKind::Rescan) {
                // The root itself can be reached through a link. Unlike a child
                // entry it has no parent bucket in the snapshot's symlink index.
                let root_key = WatchKey::new(
                    root_directory,
                    !self.fs.is_path_case_sensitive(root_directory),
                );
                if WatchKey::lookup_keys(SanitizedPath::new(&event.path))
                    .any(|ancestor| ancestor != root_key && root_key.starts_with(&ancestor))
                {
                    pending.push((root_directory.to_path_buf(), true));
                }
                for link in snapshot.links_below(&event.path) {
                    // Only the known target subtree needs rescanning, not the ancestor
                    // that the backend reported (which may contain unrelated trees).
                    pending.push((link.parent.clone(), false));
                    if link.is_directory {
                        pending.push((link.target.to_path_buf(), true));
                    }
                }
            }

            let physical_path = self.physical_event_path(snapshot, root_directory, &event.path);
            let scanned_path = snapshot.resolve_scanned_path(&physical_path);
            if let Some(content_paths) = &mut content_paths {
                content_paths.insert(scanned_path.to_path_buf());
            }
            if scanned_path.as_ref() == root_directory
                || snapshot.directories.contains_key(scanned_path.as_ref())
            {
                pending.push((scanned_path.to_path_buf(), true));
            }
            if event.kind == Some(PathEventKind::Rescan)
                && let Some(target) =
                    self.event_directory_target(snapshot, &event.path, &scanned_path)
                && target != scanned_path.as_ref()
            {
                pending.push((target.to_path_buf(), true));
            }
            if let Some(parent) = scanned_path
                .ancestors()
                .skip(1)
                .find(|directory| snapshot.directories.contains_key(*directory))
            {
                pending.push((parent.to_path_buf(), false));
            }
        }
        (pending, content_paths)
    }

    fn direct_entry_scope(&self) -> WatchScope {
        match self.scope {
            WatchScope::UpTo(_) => WatchScope::UpTo(0),
            WatchScope::Unbounded => WatchScope::Unbounded,
        }
    }

    async fn read_watched_directory(
        &mut self,
        directory: &Path,
    ) -> Result<Option<BTreeMap<Box<OsStr>, FsEntry>>, DirectoryScanError> {
        if !self
            .fs
            .metadata(directory)
            .await?
            .is_some_and(|metadata| metadata.is_dir)
        {
            return Ok(None);
        }
        // Register before reading so changes during the scan are not missed.
        self.watcher
            .ensure(directory, listing_watch_scope(self.scope))
            .map_err(DirectoryScanError::registration)?;
        let mut entries = BTreeMap::new();
        let mut paths = self
            .fs
            .read_dir(directory)
            .await
            .with_context(|| format!("reading directory {}", directory.display()))?;
        let entry_scope = self.direct_entry_scope();
        while let Some(path) = paths.try_next().await? {
            let Some(name) = path.file_name() else {
                continue;
            };
            let Some(entry) = FsEntry::read(self.fs.as_ref(), &path).await? else {
                continue;
            };
            for (watch_path, scope) in entry.target_watches(self.fs.as_ref(), entry_scope) {
                self.watcher
                    .ensure(watch_path, scope)
                    .map_err(DirectoryScanError::Watcher)?;
            }
            entries.insert(Box::from(name), entry);
        }
        Ok(Some(entries))
    }

    async fn scan_directories(
        &mut self,
        snapshot: &mut FsSnapshot,
        requests: Vec<(PathBuf, bool)>,
        content_paths: Option<&HashSet<PathBuf>>,
        directories_to_retry: &mut HashMap<PathBuf, bool>,
        initial_scan: bool,
    ) -> Result<(HashMap<PathBuf, ScanCoverage>, bool, bool)> {
        let bounded = self.scope != WatchScope::Unbounded;
        let mut pending = ScanQueue::default();
        for (directory, recursive) in requests {
            let depth = if !bounded || snapshot.root_directory() == Some(directory.as_path()) {
                0
            } else if let Some(depth) = snapshot.listing_depths.get(&directory) {
                *depth
            } else {
                continue;
            };
            pending.push(directory, depth, recursive);
        }

        let mut directory_links_changed = false;
        let mut scanned = HashMap::<PathBuf, ScanCoverage>::new();
        let mut failed = HashSet::new();
        let mut missing = HashSet::new();
        let mut shallowest_removal_parent: Option<usize> = None;
        let mut shallowest_changed_parent: Option<usize> = None;
        let mut updated_depths = HashMap::new();
        while let Some((directory, depth, recursive)) = pending.pop() {
            if !lists_at_depth(self.scope, depth) || missing.contains(&directory) {
                continue;
            }
            // Edges out of a directory at depth D cannot affect whether a
            // directory can be reached in D steps. Reuse the cached graph for
            // scans at the same depth, even if each changes its outgoing edges.
            if shallowest_removal_parent.is_some_and(|changed| depth > changed) {
                if shallowest_changed_parent.is_some_and(|changed| depth > changed) {
                    updated_depths.clear();
                    snapshot.visit_listable_directories(
                        self.scope,
                        |directory, depth| {
                            updated_depths.insert(directory.to_path_buf(), depth);
                        },
                        |_, _, _| {},
                    );
                    shallowest_changed_parent = None;
                }
                let Some(&current_depth) = updated_depths.get(&directory) else {
                    continue;
                };
                if current_depth != depth {
                    pending.push(directory, current_depth, recursive);
                    continue;
                }
            }
            let depth = if shallowest_removal_parent.is_none_or(|changed| depth <= changed) {
                let previous_depth = snapshot.listing_depths.get(&directory).copied();
                let scanned_depth = scanned
                    .get(&directory)
                    .map(|coverage| coverage.listing_depth);
                previous_depth
                    .into_iter()
                    .chain(scanned_depth)
                    .fold(depth, usize::min)
            } else {
                depth
            };
            let is_root = snapshot.root_directory() == Some(directory.as_path());
            let recursive = recursive
                || directories_to_retry
                    .get(&directory)
                    .copied()
                    .unwrap_or(false);
            if failed.contains(&directory) {
                directories_to_retry.insert(directory, recursive);
                continue;
            }
            if scanned.get(&directory).is_some_and(|previous| {
                if recursive {
                    previous
                        .expanded_depth
                        .is_some_and(|expanded| expanded <= depth)
                } else {
                    previous.listing_depth <= depth
                }
            }) {
                continue;
            }
            let child_depth = if bounded { depth + 1 } else { 0 };
            let mut entries = match self.read_watched_directory(&directory).await {
                Ok(Some(entries)) => entries,
                Ok(None) if is_root => {
                    anyhow::bail!("watched root disappeared while scanning");
                }
                Ok(None) => {
                    missing.insert(directory.clone());
                    // The parent may still be unreadable. Until it confirms the
                    // removal, a replacement at this path needs a fresh subtree scan.
                    if snapshot.directories.contains_key(&directory) {
                        directories_to_retry.insert(directory.clone(), true);
                    }
                    for (parent, _) in snapshot.parents.get(&directory).into_iter().flatten() {
                        scanned.remove(parent);
                        if !bounded {
                            pending.push(parent.clone(), 0, false);
                        } else if let Some(&parent_depth) = snapshot.listing_depths.get(parent) {
                            pending.push(parent.clone(), parent_depth, false);
                        }
                    }
                    continue;
                }
                Err(DirectoryScanError::Directory(source)) if !initial_scan => {
                    failed.insert(directory.clone());
                    if directories_to_retry
                        .insert(directory.clone(), recursive)
                        .is_none()
                    {
                        log::warn!(
                            "failed to scan watched directory {}: {source:#}",
                            directory.display()
                        );
                    }
                    // Losing permission to list a directory need not prevent reading
                    // its already-known children (e.g. a searchable Unix directory).
                    if recursive
                        && lists_at_depth(self.scope, child_depth)
                        && let Some(previous) = snapshot.directories.get(&directory)
                    {
                        for child in previous.values().filter_map(FsEntry::directory) {
                            pending.push(child.to_path_buf(), child_depth, true);
                        }
                    }
                    continue;
                }
                Err(error) => return Err(error.into_source()),
            };
            let coverage = scanned.entry(directory.clone()).or_insert(ScanCoverage {
                listing_depth: depth,
                expanded_depth: None,
            });
            coverage.listing_depth = coverage.listing_depth.min(depth);
            if recursive {
                coverage.expanded_depth = Some(depth);
            }
            let old_directories = snapshot.directories.get(&directory);
            if lists_at_depth(self.scope, child_depth) {
                for (name, entry) in &entries {
                    let Some(child) = entry.directory() else {
                        continue;
                    };
                    let directory_replaced = old_directories
                        .and_then(|old| old.get(name))
                        .is_some_and(|old| {
                            old.directory() == Some(child)
                                && old.metadata.inode != entry.metadata.inode
                        });
                    let route_is_shorter = bounded
                        && snapshot
                            .listing_depths
                            .get(child)
                            .is_some_and(|previous| child_depth < *previous);
                    if recursive
                        || directory_replaced
                        || route_is_shorter
                        || !snapshot.directories.contains_key(child)
                    {
                        pending.push(
                            child.to_path_buf(),
                            child_depth,
                            recursive || directory_replaced,
                        );
                    }
                }
            }
            let mut deferred_content = false;
            if !recursive
                && let Some(content_paths) = content_paths
                && let Some(previous) = old_directories
            {
                // A shallow scan still reconciles structure and symlinks. Leave
                // unrelated saves for their own backend event instead of reporting
                // them here and again when that event arrives in the next batch.
                for (name, entry) in &mut entries {
                    if let Some(old) = previous.get(name)
                        && entry.metadata != old.metadata
                        && entry.is_same_regular_file(old)
                        && !content_paths.contains(&directory.join(name.as_ref()))
                    {
                        entry.metadata = old.metadata.clone();
                        deferred_content = true;
                    }
                }
            }
            let was_pending = directories_to_retry.remove(&directory).is_some();
            // If an event prompted only a partial read, the pending retry may
            // still need to report edits made while the directory was unreadable.
            if (was_pending && deferred_content)
                || entries.values().any(FsEntry::has_unresolved_target)
            {
                directories_to_retry.insert(directory.clone(), false);
            }
            if old_directories.is_some_and(|old| old.as_ref() == &entries) {
                continue;
            }
            if old_directories.is_none_or(|old| {
                !old.iter()
                    .filter_map(|(name, entry)| entry.indexed_target().map(|target| (name, target)))
                    .eq(entries.iter().filter_map(|(name, entry)| {
                        entry.indexed_target().map(|target| (name, target))
                    }))
            }) {
                directory_links_changed = true;
                if bounded && lists_at_depth(self.scope, child_depth) {
                    let route_removed = old_directories.is_some_and(|old| {
                        old.iter().any(|(name, entry)| {
                            entry.directory().is_some_and(|old_target| {
                                entries.get(name).and_then(FsEntry::directory) != Some(old_target)
                            })
                        })
                    });
                    if route_removed {
                        shallowest_removal_parent =
                            Some(shallowest_removal_parent.map_or(depth, |old| old.min(depth)));
                    }
                    shallowest_changed_parent =
                        Some(shallowest_changed_parent.map_or(depth, |old| old.min(depth)));
                }
            }
            snapshot.directories.insert(directory, Arc::new(entries));
        }
        Ok((scanned, directory_links_changed, !failed.is_empty()))
    }

    fn reconcile_watches(
        &mut self,
        snapshot: &FsSnapshot,
        root_watches: HashSet<(PathBuf, WatchScope)>,
        directories_to_retry: &HashMap<PathBuf, bool>,
    ) -> Result<()> {
        let entry_scope = self.direct_entry_scope();
        let required = root_watches
            .iter()
            .map(|(path, scope)| (path.as_path(), *scope))
            .chain(
                snapshot
                    .directories
                    .keys()
                    .chain(directories_to_retry.keys())
                    .map(|path| (path.as_path(), listing_watch_scope(self.scope))),
            )
            .chain(snapshot.directories.values().flat_map(|entries| {
                entries
                    .values()
                    .flat_map(|entry| entry.target_watches(self.fs.as_ref(), entry_scope))
            }))
            .collect();
        self.watcher.retain_paths(&required)?;
        self.root_watches = root_watches;
        Ok(())
    }

    async fn scan(&mut self, request: ScanRequest<'_>, retrying: bool) -> Result<ScanResult> {
        let WatchedRoot {
            entry: root,
            watch_paths,
        } = self.refresh_root_watches().await?;
        let mut snapshot = self.snapshot.clone();
        let root_directory = root.as_ref().and_then(FsEntry::directory);
        let root_replaced = root
            .as_ref()
            .zip(snapshot.root.as_ref())
            .is_some_and(|(new, old)| new.metadata.inode != old.metadata.inode);
        let root_changed = root_replaced
            || root_directory != snapshot.root_directory()
            || root.as_ref().and_then(FsEntry::file_target)
                != snapshot.root.as_ref().and_then(FsEntry::file_target);
        let initial_scan = matches!(request, ScanRequest::Initial);
        let (pending, content_paths) = match request {
            _ if !lists_at_depth(self.scope, 0) => (Vec::new(), None),
            ScanRequest::Events(events) if !root_changed => {
                self.directories_to_rescan(root_directory, events)
            }
            ScanRequest::Retry if !root_changed => (
                self.directories_to_retry
                    .iter()
                    .map(|(directory, recursive)| (directory.clone(), *recursive))
                    .collect(),
                None,
            ),
            _ => (
                root_directory
                    .map(|directory| (directory.to_path_buf(), true))
                    .into_iter()
                    .collect(),
                None,
            ),
        };
        if root_directory != snapshot.root_directory() {
            snapshot = FsSnapshot::default();
        }
        snapshot.root = root;

        let mut directories_to_retry = self.directories_to_retry.clone();
        let (scanned_dirs, directory_links_changed, had_failed_scan) = self
            .scan_directories(
                &mut snapshot,
                pending,
                content_paths.as_ref(),
                &mut directories_to_retry,
                initial_scan,
            )
            .await?;
        let rebuild_indexes = initial_scan || root_changed || directory_links_changed;
        if rebuild_indexes {
            snapshot.rebuild_indexes(self.fs.as_ref(), self.scope);
            directories_to_retry.retain(|directory, _| {
                if self.scope == WatchScope::Unbounded {
                    snapshot.root_directory() == Some(directory.as_path())
                        || snapshot.parents.contains_key(directory)
                } else {
                    snapshot.listing_depths.contains_key(directory)
                }
            });
        }
        if rebuild_indexes || had_failed_scan || retrying || watch_paths != self.root_watches {
            self.reconcile_watches(&snapshot, watch_paths, &directories_to_retry)?;
        }
        Ok(ScanResult {
            snapshot,
            scanned_dirs,
            directories_to_retry,
        })
    }

    fn update_retry_timer(&mut self) {
        let retry = !self.directories_to_retry.is_empty()
            || self
                .snapshot
                .root
                .as_ref()
                .is_some_and(FsEntry::has_unresolved_target);
        if !retry {
            self.retry_timer = None;
        } else if self.retry_timer.is_none() {
            self.retry_timer = Some(self.executor.timer(SCAN_RETRY_DELAY));
        }
    }

    async fn new(
        fs: Arc<dyn Fs>,
        path: &Path,
        scope: WatchScope,
        executor: &BackgroundExecutor,
        events: Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
        watcher: Arc<FsWatcher>,
    ) -> Result<Self> {
        let mut watcher = Self {
            fs,
            root: path.to_path_buf(),
            scope,
            watcher,
            root_watches: HashSet::new(),
            snapshot: FsSnapshot::default(),
            directories_to_retry: HashMap::new(),
            retry_timer: None,
            events,

            executor: executor.scheduler_executor(),
        };
        let initial = watcher.scan(ScanRequest::Initial, false).await?;
        watcher.snapshot = initial.snapshot;
        watcher.directories_to_retry = initial.directories_to_retry;
        watcher.update_retry_timer();
        Ok(watcher)
    }

    fn record_replaced_descendants(
        &self,
        snapshot: &FsSnapshot,
        path: &Path,
        old: Option<&Path>,
        new: Option<&Path>,
        changes: &mut ChangeSet,
    ) {
        if old == new {
            return;
        }
        for (snapshot, directory, kind) in [
            (&self.snapshot, old, PathEventKind::Removed),
            (snapshot, new, PathEventKind::Created),
        ] {
            if let Some(directory) = directory {
                snapshot.record_descendant_changes(
                    &self.root, path, directory, self.scope, kind, changes,
                );
            }
        }
    }

    fn record_root_changes(&self, snapshot: &FsSnapshot, changes: &mut ChangeSet) {
        let previous = &self.snapshot;
        if let Some(kind) = classify_entry_change(previous.root.as_ref(), snapshot.root.as_ref()) {
            changes.insert(self.root.clone(), kind);
        }
        self.record_replaced_descendants(
            snapshot,
            &self.root,
            previous.root_directory(),
            snapshot.root_directory(),
            changes,
        );
    }

    fn record_directory_changes(
        &self,
        snapshot: &FsSnapshot,
        directory: &Path,
        changes: &mut ChangeSet,
    ) {
        let previous = &self.snapshot;
        let Some(new_entries) = snapshot.directories.get(directory) else {
            return;
        };
        let old_entries = previous.directories.get(directory);
        if old_entries.is_some_and(|old| Arc::ptr_eq(old, new_entries)) {
            return;
        }
        if old_entries.is_none()
            && previous.root_directory() != Some(directory)
            && !previous.parents.contains_key(directory)
        {
            // A newly reachable directory is reported by its parent. A directory
            // already linked from a parent may be getting its first readable scan.
            return;
        }
        let mut prev_entries = old_entries
            .into_iter()
            .flat_map(|entries| entries.iter())
            .peekable();
        let mut current_entries = new_entries.iter().peekable();
        while let Some(name) = [prev_entries.peek(), current_entries.peek()]
            .into_iter()
            .flatten()
            .map(|(name, _)| *name)
            .min()
        {
            let old = prev_entries
                .next_if(|(key, _)| *key == name)
                .map(|(_, entry)| entry);
            let new = current_entries
                .next_if(|(key, _)| *key == name)
                .map(|(_, entry)| entry);
            let Some(kind) = classify_entry_change(old, new) else {
                continue;
            };
            let paths_snapshot = if kind == PathEventKind::Removed {
                previous
            } else {
                snapshot
            };
            let old_directory = old.and_then(FsEntry::directory);
            let new_directory = new.and_then(FsEntry::directory);
            for parent in paths_snapshot.logical_paths(&self.root, directory, self.scope) {
                let path = parent.join(name.as_ref());
                self.record_replaced_descendants(
                    snapshot,
                    &path,
                    old_directory,
                    new_directory,
                    changes,
                );
                changes.insert(path, kind);
            }
        }
    }

    fn record_backend_event(
        &self,
        snapshot: &FsSnapshot,
        event: &PathEvent,
        changes: &mut ChangeSet,
    ) {
        let is_rescan = event.kind == Some(PathEventKind::Rescan);
        let file_target = snapshot.root.as_ref().and_then(FsEntry::file_target);
        if file_target.is_some_and(|target| {
            target == &event.path || (is_rescan && target.starts_with(&event.path))
        }) {
            changes
                .entry(self.root.clone())
                .or_insert(PathEventKind::Changed);
        }
        let rescanned_files = is_rescan
            .then(|| {
                snapshot
                    .links_below(&event.path)
                    .filter(|link| !link.is_directory)
            })
            .into_iter()
            .flatten();
        for link in snapshot.links_at(&event.path).chain(rescanned_files) {
            for parent in snapshot.logical_paths(&self.root, &link.parent, self.scope) {
                changes
                    .entry(parent.join(&link.name))
                    .or_insert(PathEventKind::Changed);
            }
        }

        if event.path == self.root || (is_rescan && self.root.starts_with(&event.path)) {
            if snapshot.root.is_some() {
                changes
                    .entry(self.root.clone())
                    .or_insert(PathEventKind::Changed);
            }
            if is_rescan && let Some(directory) = snapshot.root_directory() {
                snapshot.record_descendant_changes(
                    &self.root,
                    &self.root,
                    directory,
                    self.scope,
                    PathEventKind::Changed,
                    changes,
                );
            }
            return;
        }

        let Some(root_directory) = snapshot.root_directory() else {
            return;
        };
        let physical_path = self.physical_event_path(snapshot, root_directory, &event.path);
        let scanned_path = snapshot.resolve_scanned_path(&physical_path);
        let directory = self
            .event_directory_target(snapshot, &event.path, &scanned_path)
            .unwrap_or(&scanned_path);
        if is_rescan && snapshot.directories.contains_key(directory) {
            for logical in snapshot.logical_paths(&self.root, directory, self.scope) {
                snapshot.record_descendant_changes(
                    &self.root,
                    &logical,
                    directory,
                    self.scope,
                    PathEventKind::Changed,
                    changes,
                );
            }
            return;
        }
        if let (Some(parent), Some(name)) = (scanned_path.parent(), scanned_path.file_name())
            && snapshot.entry_at(&scanned_path).is_some()
        {
            for logical_parent in snapshot.logical_paths(&self.root, parent, self.scope) {
                changes
                    .entry(logical_parent.join(name))
                    .or_insert(PathEventKind::Changed);
            }
        }
    }

    async fn apply_events(
        &mut self,
        events: Option<&[PathEvent]>,
        retrying: bool,
    ) -> Result<Vec<PathEvent>> {
        let normalized = if let Some(events) = events {
            let normalized = self.normalize_events(events).await?;
            if normalized.is_empty() && !retrying {
                return Ok(Vec::new());
            }
            Some(normalized)
        } else {
            None
        };

        let request = normalized
            .as_deref()
            .map_or(ScanRequest::Retry, ScanRequest::Events);
        let scan = self.scan(request, retrying).await?;
        let mut changes = ChangeSet::new();
        self.record_root_changes(&scan.snapshot, &mut changes);
        for directory in scan.scanned_dirs.keys() {
            self.record_directory_changes(&scan.snapshot, directory, &mut changes);
        }
        for event in normalized.iter().flatten() {
            self.record_backend_event(&scan.snapshot, event, &mut changes);
        }
        self.snapshot = scan.snapshot;
        self.directories_to_retry = scan.directories_to_retry;
        self.update_retry_timer();
        Ok(changes
            .into_iter()
            .map(|(path, kind)| PathEvent {
                path,
                kind: Some(kind),
            })
            .collect())
    }

    async fn next_changes(&mut self) -> Option<Vec<PathEvent>> {
        loop {
            let events = if let Some(timer) = &mut self.retry_timer {
                futures::select_biased! {
                    _ = timer.fuse() => None,
                    events = self.events.next().fuse() => Some(events?),
                }
            } else {
                Some(self.events.next().await?)
            };
            if events.is_none() {
                self.retry_timer = None;
            }

            let mut retrying = false;
            loop {
                match self.apply_events(events.as_deref(), retrying).await {
                    Ok(changes) if changes.is_empty() => break,
                    Ok(changes) => return Some(changes),
                    Err(error) => {
                        retrying = true;
                        log::warn!(
                            "failed to scan watched path {}: {error:#}",
                            self.root.display()
                        );
                        self.executor.timer(SCAN_RETRY_DELAY).await;
                    }
                }
            }
        }
    }
}

/// Returns a stream of changes within the requested scope at an absolute path.
pub(super) async fn start(
    fs: Arc<dyn Fs>,
    path: &Path,
    scope: WatchScope,
    executor: &BackgroundExecutor,
    watch: impl Future<
        Output = (
            Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
            Arc<FsWatcher>,
        ),
    >,
) -> Result<BoxStream<'static, Vec<PathEvent>>> {
    ensure!(
        path.is_absolute(),
        "watch path must be absolute: {}",
        path.display()
    );

    let (events, watcher) = watch.await;
    Ok(Box::pin(futures::stream::unfold(
        RecursiveWatcher::new(fs, path, scope, executor, events, watcher).await?,
        |mut watcher| async move {
            let changes = watcher.next_changes().await?;
            Some((changes, watcher))
        },
    )))
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;
    use crate::{FakeFs, RemoveOptions};
    use util::path;

    fn assert_rescan_batch(batch: &[PathEvent], required: &[PathEvent], may_change: &[PathBuf]) {
        let mut seen = HashSet::new();
        for event in batch {
            assert!(seen.insert(&event.path), "duplicate path in {batch:?}");
            assert!(
                required.contains(event)
                    || (event.kind == Some(PathEventKind::Changed)
                        && may_change.contains(&event.path)),
                "unexpected event: {event:?}"
            );
        }
        for event in required {
            assert!(batch.contains(event), "missing {event:?} in {batch:?}");
        }
    }

    #[gpui::test]
    async fn test_watch_recursive_waits_for_explicit_sibling_content_events(
        executor: BackgroundExecutor,
    ) {
        let fs = FakeFs::new(executor.clone());
        let root = Path::new(path!("/repo"));
        let created = root.join("new.json");
        let edited = root.join("only.json");
        fs.write(&edited, b"old").await.unwrap();
        let (events, watcher) = fs.create_watch(root).await;
        let mut watcher = RecursiveWatcher::new(
            fs.clone(),
            root,
            WatchScope::Unbounded,
            &executor,
            events,
            watcher,
        )
        .await
        .unwrap();

        fs.write(&created, b"new").await.unwrap();
        fs.write(&edited, b"saved").await.unwrap();
        let create_event = PathEvent {
            path: created,
            kind: Some(PathEventKind::Created),
        };
        let batch = watcher
            .apply_events(Some(std::slice::from_ref(&create_event)), false)
            .await
            .unwrap();
        assert_eq!(batch, [create_event]);

        let change_event = PathEvent {
            path: edited.clone(),
            kind: Some(PathEventKind::Changed),
        };
        let batch = watcher
            .apply_events(Some(std::slice::from_ref(&change_event)), false)
            .await
            .unwrap();
        assert_eq!(batch, [change_event]);

        fs.write(&edited, b"saved again").await.unwrap();
        let directory_event = PathEvent {
            path: root.to_path_buf(),
            kind: None,
        };
        let batch = watcher
            .apply_events(Some(&[directory_event]), false)
            .await
            .unwrap();
        assert!(batch.contains(&PathEvent {
            path: edited,
            kind: Some(PathEventKind::Changed),
        }));
    }

    #[gpui::test]
    async fn test_watch_recursive_recovers_recreated_subtree_after_root_read_failure(
        executor: BackgroundExecutor,
    ) {
        let fs = FakeFs::new(executor.clone());
        let root = Path::new(path!("/repo"));
        let child = root.join("child");
        let removed = child.join("old");
        let created = child.join("new");
        fs.write(&removed, b"old").await.unwrap();
        let (events, watcher) = fs.create_watch(root).await;
        let mut watcher = RecursiveWatcher::new(
            fs.clone(),
            root,
            WatchScope::Unbounded,
            &executor,
            events,
            watcher,
        )
        .await
        .unwrap();

        fs.set_directory_readable(root, false);
        fs.remove_dir(
            &child,
            RemoveOptions {
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let events = [PathEvent {
            path: child.clone(),
            kind: Some(PathEventKind::Removed),
        }];
        // Complete the failed scan before restoring access, without racing the retry timer.
        let batch = watcher.apply_events(Some(&events), false).await.unwrap();
        assert!(!batch.iter().any(|event| {
            event.path.starts_with(&child) && event.kind == Some(PathEventKind::Removed)
        }));

        fs.write(&created, b"new").await.unwrap();
        fs.set_directory_readable(root, true);
        let recovered = watcher.apply_events(None, false).await.unwrap();
        assert!(recovered.contains(&PathEvent {
            path: removed,
            kind: Some(PathEventKind::Removed)
        }));
        assert!(recovered.contains(&PathEvent {
            path: created,
            kind: Some(PathEventKind::Created)
        }));
    }

    #[gpui::test]
    async fn test_watch_recursive_ancestor_rescan_visits_only_tracked_external_subtrees(
        executor: BackgroundExecutor,
    ) {
        let fs = FakeFs::new(executor.clone());
        let root = Path::new(path!("/repo"));
        let ancestor = Path::new(path!("/external"));
        let target = ancestor.join("dir");
        let nested = target.join("nested");
        let first_alias = root.join("first");
        let second_alias = root.join("second");
        let unrelated = ancestor.join("unrelated");
        let unrelated_in_repo = root.join("unrelated");
        fs.set_path_case_sensitive(ancestor, false);
        fs.create_dir(&unrelated).await.unwrap();
        fs.create_dir(&unrelated_in_repo).await.unwrap();
        fs.write(&nested.join("changed"), b"old").await.unwrap();
        fs.write(&nested.join("removed"), b"old").await.unwrap();
        fs.write(&nested.join("unchanged"), b"same").await.unwrap();
        for alias in [&first_alias, &second_alias] {
            fs.create_symlink(alias, target.clone()).await.unwrap();
        }
        // Inject one backend signal so per-registration rescans cannot mask a missed ancestor.
        let (_, watcher) = fs.create_watch(root).await;
        let backend_events = futures::stream::iter([vec![PathEvent {
            path: PathBuf::from(path!("/EXTERNAL")),
            kind: Some(PathEventKind::Rescan),
        }]]);
        let mut events = start(fs.clone(), root, WatchScope::Unbounded, &executor, async {
            (backend_events.boxed(), watcher)
        })
        .await
        .unwrap();
        for directory in [ancestor, &unrelated, &unrelated_in_repo] {
            let forbidden_path = directory.to_path_buf();
            fs.before_read_dir(
                directory,
                Box::pin(async move {
                    panic!("rescan read an unrelated directory: {forbidden_path:?}")
                }),
            );
        }

        fs.write(&nested.join("changed"), b"updated").await.unwrap();
        fs.remove_file(&nested.join("removed"), RemoveOptions::default())
            .await
            .unwrap();
        fs.write(&nested.join("created"), b"new").await.unwrap();
        fs.write(&unrelated.join("missed"), b"new").await.unwrap();
        let mut required = Vec::new();
        let mut may_change = Vec::new();
        for alias in [first_alias, second_alias] {
            let nested = alias.join("nested");
            for (name, kind) in [
                ("changed", PathEventKind::Changed),
                ("created", PathEventKind::Created),
                ("removed", PathEventKind::Removed),
            ] {
                required.push(PathEvent {
                    path: nested.join(name),
                    kind: Some(kind),
                });
            }
            may_change.extend([alias, nested.clone(), nested.join("unchanged")]);
        }
        assert_rescan_batch(&events.next().await.unwrap(), &required, &may_change);
    }

    #[gpui::test]
    async fn test_path_scope_does_not_list_the_watched_root(executor: BackgroundExecutor) {
        let fs = FakeFs::new(executor.clone());
        let root = Path::new(path!("/repo"));
        let file = root.join("file");
        fs.write(&file, b"old").await.unwrap();
        fs.before_read_dir(root, Box::pin(async { panic!("listed the watched root") }));

        let (events, watcher) = fs.create_watch(root).await;
        let mut watcher = RecursiveWatcher::new(
            fs.clone(),
            root,
            WatchScope::UpTo(0),
            &executor,
            events,
            watcher,
        )
        .await
        .unwrap();
        let rescan = [PathEvent {
            path: root.to_path_buf(),
            kind: Some(PathEventKind::Rescan),
        }];
        let batch = watcher.apply_events(Some(&rescan), false).await.unwrap();
        assert_rescan_batch(&batch, &[], &[root.to_path_buf()]);

        fs.remove_dir(
            root,
            RemoveOptions {
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for unrelated in [
            PathEvent {
                path: file,
                kind: Some(PathEventKind::Removed),
            },
            PathEvent {
                path: PathBuf::from(path!("/other")),
                kind: Some(PathEventKind::Rescan),
            },
        ] {
            let batch = watcher
                .apply_events(Some(&[unrelated]), false)
                .await
                .unwrap();
            assert!(batch.is_empty(), "unrelated event yielded {batch:?}");
        }

        assert_eq!(
            watcher.apply_events(Some(&rescan), false).await.unwrap(),
            [PathEvent {
                path: root.to_path_buf(),
                kind: Some(PathEventKind::Removed),
            }]
        );
    }

    #[gpui::test]
    async fn test_children_scope_does_not_list_child_directories_after_overflow(
        executor: BackgroundExecutor,
    ) {
        let fs = FakeFs::new(executor.clone());
        let root = Path::new(path!("/repo"));
        let child = root.join("nested");
        let file = root.join("file");
        let directory_target = Path::new(path!("/external/dir"));
        let file_target = Path::new(path!("/external/file"));
        let directory_link = root.join("directory-link");
        let file_link = root.join("file-link");
        fs.create_dir(&child).await.unwrap();
        fs.create_dir(directory_target).await.unwrap();
        fs.write(file_target, b"old").await.unwrap();
        fs.write(&file, b"old").await.unwrap();
        fs.create_symlink(&directory_link, directory_target.to_path_buf())
            .await
            .unwrap();
        fs.create_symlink(&file_link, file_target.to_path_buf())
            .await
            .unwrap();
        for directory in [&child, directory_target] {
            let forbidden_path = directory.to_path_buf();
            fs.before_read_dir(
                directory,
                Box::pin(async move {
                    panic!("listed a watched child's directory: {forbidden_path:?}")
                }),
            );
        }

        let (_, watcher) = fs.create_watch(root).await;
        let backend_events = futures::stream::iter([
            vec![PathEvent {
                path: file_target.to_path_buf(),
                kind: Some(PathEventKind::Changed),
            }],
            vec![PathEvent {
                path: PathBuf::from(path!("/")),
                kind: Some(PathEventKind::Rescan),
            }],
        ]);
        let mut events = start(fs.clone(), root, WatchScope::UpTo(1), &executor, async {
            (backend_events.boxed(), watcher)
        })
        .await
        .unwrap();

        // The explicit event must be delivered even with identical metadata.
        assert_eq!(
            events.next().await.unwrap(),
            [PathEvent {
                path: file_link.clone(),
                kind: Some(PathEventKind::Changed),
            }]
        );

        fs.remove_file(&file, RemoveOptions::default())
            .await
            .unwrap();
        assert_rescan_batch(
            &events.next().await.unwrap(),
            &[PathEvent {
                path: file,
                kind: Some(PathEventKind::Removed),
            }],
            &[root.to_path_buf(), directory_link, file_link, child],
        );
    }

    #[gpui::test]
    async fn test_depth_two_observes_entries_without_listing_boundary_directories(
        executor: BackgroundExecutor,
    ) {
        let fs = FakeFs::new(executor.clone());
        let root = Path::new(path!("/repo"));
        let child = root.join("child");
        let boundary = child.join("boundary");
        let outside = boundary.join("outside");
        let file = child.join("file");
        fs.write(&outside, b"old").await.unwrap();
        fs.write(&file, b"old").await.unwrap();
        fs.before_read_dir(
            &boundary,
            Box::pin(async { panic!("listed a directory at the watch depth limit") }),
        );

        let (events, watcher) = fs.create_watch(root).await;
        let mut watcher = RecursiveWatcher::new(
            fs.clone(),
            root,
            WatchScope::UpTo(2),
            &executor,
            events,
            watcher,
        )
        .await
        .unwrap();

        fs.write(&outside, b"updated outside").await.unwrap();
        let batch = watcher
            .apply_events(
                Some(&[PathEvent {
                    path: outside,
                    kind: Some(PathEventKind::Changed),
                }]),
                false,
            )
            .await
            .unwrap();
        assert!(batch.is_empty(), "out-of-scope event yielded {batch:?}");

        let new_child = root.join("new-child");
        let new_file = new_child.join("new-file");
        fs.write(&new_file, b"new").await.unwrap();
        let creation = PathEvent {
            path: new_child.clone(),
            kind: Some(PathEventKind::Created),
        };
        let batch = watcher
            .apply_events(Some(std::slice::from_ref(&creation)), false)
            .await
            .unwrap();
        assert_rescan_batch(
            &batch,
            &[
                creation,
                PathEvent {
                    path: new_file.clone(),
                    kind: Some(PathEventKind::Created),
                },
            ],
            &[],
        );

        fs.remove_file(&file, RemoveOptions::default())
            .await
            .unwrap();
        let batch = watcher
            .apply_events(
                Some(&[PathEvent {
                    path: root.to_path_buf(),
                    kind: Some(PathEventKind::Rescan),
                }]),
                false,
            )
            .await
            .unwrap();
        assert_rescan_batch(
            &batch,
            &[PathEvent {
                path: file,
                kind: Some(PathEventKind::Removed),
            }],
            &[root.to_path_buf(), child, boundary, new_child, new_file],
        );
    }

    #[gpui::test]
    async fn test_depth_two_limits_each_alias_route(executor: BackgroundExecutor) {
        let fs = FakeFs::new(executor.clone());
        let root = Path::new(path!("/repo"));
        let target = Path::new(path!("/external/deep/target"));
        let short = root.join("short");
        let long = root.join("directory").join("long");
        let file = target.join("file");
        let boundary = target.join("boundary");
        fs.write(&file, b"old").await.unwrap();
        fs.create_dir(&boundary).await.unwrap();
        fs.create_dir(long.parent().unwrap()).await.unwrap();
        for alias in [&short, &long] {
            fs.create_symlink(alias, target.to_path_buf())
                .await
                .unwrap();
        }
        fs.before_read_dir(
            &boundary,
            Box::pin(async { panic!("an alias listed a directory at the watch depth limit") }),
        );

        let (events, watcher) = fs.create_watch(root).await;
        let mut watcher = RecursiveWatcher::new(
            fs.clone(),
            root,
            WatchScope::UpTo(2),
            &executor,
            events,
            watcher,
        )
        .await
        .unwrap();
        let batch = watcher
            .apply_events(
                Some(&[PathEvent {
                    path: file,
                    kind: Some(PathEventKind::Changed),
                }]),
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            batch,
            [PathEvent {
                path: short.join("file"),
                kind: Some(PathEventKind::Changed),
            }]
        );

        let created = target.join("created");
        fs.write(&created, b"new").await.unwrap();
        let batch = watcher
            .apply_events(
                Some(&[PathEvent {
                    path: short.clone(),
                    kind: Some(PathEventKind::Rescan),
                }]),
                false,
            )
            .await
            .unwrap();
        assert_rescan_batch(
            &batch,
            &[PathEvent {
                path: short.join("created"),
                kind: Some(PathEventKind::Created),
            }],
            &[short.clone(), short.join("file"), short.join("boundary")],
        );

        fs.remove_file(&short, RemoveOptions::default())
            .await
            .unwrap();
        fs.before_read_dir(
            target,
            Box::pin(async {
                panic!("listed a target now reachable only at the watch depth limit")
            }),
        );
        let batch = watcher
            .apply_events(
                Some(&[
                    PathEvent {
                        path: target.to_path_buf(),
                        kind: Some(PathEventKind::Rescan),
                    },
                    PathEvent {
                        path: short.clone(),
                        kind: Some(PathEventKind::Removed),
                    },
                ]),
                false,
            )
            .await
            .unwrap();
        assert_rescan_batch(
            &batch,
            &[
                PathEvent {
                    path: short.clone(),
                    kind: Some(PathEventKind::Removed),
                },
                PathEvent {
                    path: short.join("file"),
                    kind: Some(PathEventKind::Removed),
                },
                PathEvent {
                    path: short.join("boundary"),
                    kind: Some(PathEventKind::Removed),
                },
                PathEvent {
                    path: short.join("created"),
                    kind: Some(PathEventKind::Removed),
                },
            ],
            &[long],
        );
    }
}
