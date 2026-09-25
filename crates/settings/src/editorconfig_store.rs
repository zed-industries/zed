use anyhow::{Context as _, Result};
use collections::{BTreeMap, BTreeSet, HashSet};
use ec4rs::{
    ConfigParser, PropertyKey as _, Section,
    property::{
        EndOfLine, FinalNewline, IndentSize, IndentStyle, MaxLineLen, TabWidth, TrimTrailingWs,
    },
};
use fs::Fs;
use futures::StreamExt;
use gpui::{Context, EventEmitter, Task};
use paths::EDITORCONFIG_NAME;
use smallvec::SmallVec;
use std::{path::Path, str::FromStr, sync::Arc};
use util::rel_path::RelPath;

use crate::{
    InvalidSettingsError, LocalSettingsPath, WorktreeId, editorconfig_watcher::EditorconfigWatcher,
};

pub type EditorconfigProperties = ec4rs::Properties;

#[derive(Clone)]
pub struct Editorconfig {
    pub is_root: bool,
    pub sections: SmallVec<[Section; 5]>,
}

impl FromStr for Editorconfig {
    type Err = anyhow::Error;

    fn from_str(contents: &str) -> Result<Self, Self::Err> {
        let parser = ConfigParser::new_buffered(contents.as_bytes())
            .context("creating editorconfig parser")?;
        let is_root = parser.is_root;
        let sections = parser
            .collect::<Result<SmallVec<_>, _>>()
            .context("parsing editorconfig sections")?;
        Ok(Self { is_root, sections })
    }
}

#[derive(Clone, Debug)]
pub enum EditorconfigEvent {
    ConfigChanged {
        path: LocalSettingsPath,
        content: Option<String>,
        affected_worktree_ids: Vec<WorktreeId>,
    },
}

impl EventEmitter<EditorconfigEvent> for EditorconfigStore {}

#[derive(Default)]
pub struct EditorconfigStore {
    external_configs: BTreeMap<Arc<Path>, (String, Option<Editorconfig>)>,
    local_config_watchers: BTreeMap<WorktreeId, WorktreeConfigWatcher>,
    worktree_state: BTreeMap<WorktreeId, EditorconfigWorktreeState>,
    local_external_config_watchers: BTreeMap<Arc<Path>, ExternalConfigWatcher>,
    local_external_config_discovery_tasks: BTreeMap<WorktreeId, Task<()>>,
}

struct ConfigWatcher {
    files: EditorconfigWatcher,
    _task: Task<()>,
}

struct WorktreeConfigWatcher {
    root: Arc<Path>,
    watcher: ConfigWatcher,
    directories: BTreeMap<Arc<RelPath>, ConfigStatus>,
}

#[derive(PartialEq)]
enum ConfigStatus {
    Unknown,
    Discovered,
    Excluded,
}

struct ExternalConfigWatcher {
    watcher: ConfigWatcher,
    worktree_ids: BTreeSet<WorktreeId>,
}

#[derive(Default)]
struct EditorconfigWorktreeState {
    internal_configs: BTreeMap<Arc<RelPath>, (String, Option<Editorconfig>)>,
    external_config_paths: BTreeSet<Arc<Path>>,
}

impl EditorconfigStore {
    pub(crate) fn set_configs(
        &mut self,
        worktree_id: WorktreeId,
        path: LocalSettingsPath,
        content: Option<&str>,
    ) -> std::result::Result<(), InvalidSettingsError> {
        match (&path, content) {
            (LocalSettingsPath::InWorktree(rel_path), None) => {
                if let Some(state) = self.worktree_state.get_mut(&worktree_id) {
                    state.internal_configs.remove(rel_path);
                }
            }
            (LocalSettingsPath::OutsideWorktree(abs_path), None) => {
                if let Some(state) = self.worktree_state.get_mut(&worktree_id) {
                    state.external_config_paths.remove(abs_path);
                }
                let still_in_use = self
                    .worktree_state
                    .values()
                    .any(|state| state.external_config_paths.contains(abs_path));
                if !still_in_use {
                    self.external_configs.remove(abs_path);
                }
            }
            (LocalSettingsPath::InWorktree(rel_path), Some(content)) => {
                let state = self.worktree_state.entry(worktree_id).or_default();
                let should_update = state
                    .internal_configs
                    .get(rel_path)
                    .map_or(true, |entry| entry.0 != content);
                if should_update {
                    let parsed = match content.parse::<Editorconfig>() {
                        Ok(parsed) => Some(parsed),
                        Err(e) => {
                            state
                                .internal_configs
                                .insert(rel_path.clone(), (content.to_owned(), None));
                            return Err(InvalidSettingsError::Editorconfig {
                                message: e.to_string(),
                                path: LocalSettingsPath::InWorktree(
                                    rel_path
                                        .join(RelPath::from_unix_str(EDITORCONFIG_NAME).unwrap())
                                        .into(),
                                ),
                            });
                        }
                    };
                    state
                        .internal_configs
                        .insert(rel_path.clone(), (content.to_owned(), parsed));
                }
            }
            (LocalSettingsPath::OutsideWorktree(abs_path), Some(content)) => {
                let state = self.worktree_state.entry(worktree_id).or_default();
                state.external_config_paths.insert(abs_path.clone());
                let should_update = self
                    .external_configs
                    .get(abs_path)
                    .map_or(true, |entry| entry.0 != content);
                if should_update {
                    let parsed = match content.parse::<Editorconfig>() {
                        Ok(parsed) => Some(parsed),
                        Err(e) => {
                            self.external_configs
                                .insert(abs_path.clone(), (content.to_owned(), None));
                            return Err(InvalidSettingsError::Editorconfig {
                                message: e.to_string(),
                                path: LocalSettingsPath::OutsideWorktree(
                                    abs_path.join(EDITORCONFIG_NAME).into(),
                                ),
                            });
                        }
                    };
                    self.external_configs
                        .insert(abs_path.clone(), (content.to_owned(), parsed));
                }
            }
        }
        Ok(())
    }

    fn retain_external_config_watchers(
        &mut self,
        root_id: WorktreeId,
        keep: impl Fn(&Path) -> bool,
    ) {
        self.local_external_config_discovery_tasks.remove(&root_id);
        self.local_external_config_watchers
            .retain(|directory, watcher| {
                if !keep(directory) {
                    watcher.worktree_ids.remove(&root_id);
                }
                !watcher.worktree_ids.is_empty()
            });
    }

    pub fn remove_for_worktree(&mut self, root_id: WorktreeId) {
        self.local_config_watchers.remove(&root_id);
        self.retain_external_config_watchers(root_id, |_| false);
        let Some(removed) = self.worktree_state.remove(&root_id) else {
            return;
        };
        let paths_in_use: HashSet<_> = self
            .worktree_state
            .values()
            .flat_map(|w| w.external_config_paths.iter())
            .collect();
        for path in removed.external_config_paths.iter() {
            if !paths_in_use.contains(path) {
                self.external_configs.remove(path);
            }
        }
    }

    pub(crate) fn has_worktree_state(&self, root_id: WorktreeId) -> bool {
        self.worktree_state.contains_key(&root_id)
            || self
                .local_external_config_discovery_tasks
                .contains_key(&root_id)
    }

    fn internal_configs(
        &self,
        root_id: WorktreeId,
    ) -> impl '_ + Iterator<Item = (&RelPath, &str, Option<&Editorconfig>)> {
        self.worktree_state
            .get(&root_id)
            .into_iter()
            .flat_map(|state| {
                state
                    .internal_configs
                    .iter()
                    .map(|(path, data)| (path.as_ref(), data.0.as_str(), data.1.as_ref()))
            })
    }

    fn external_configs(
        &self,
        worktree_id: WorktreeId,
    ) -> impl '_ + Iterator<Item = (&Path, &str, Option<&Editorconfig>)> {
        self.worktree_state
            .get(&worktree_id)
            .into_iter()
            .flat_map(|state| {
                state.external_config_paths.iter().filter_map(|path| {
                    self.external_configs
                        .get(path)
                        .map(|entry| (path.as_ref(), entry.0.as_str(), entry.1.as_ref()))
                })
            })
    }

    pub fn local_editorconfig_settings(
        &self,
        worktree_id: WorktreeId,
    ) -> impl '_ + Iterator<Item = (LocalSettingsPath, &str, Option<&Editorconfig>)> {
        let external = self
            .external_configs(worktree_id)
            .map(|(path, content, parsed)| {
                (
                    LocalSettingsPath::OutsideWorktree(path.into()),
                    content,
                    parsed,
                )
            });
        let internal = self
            .internal_configs(worktree_id)
            .map(|(path, content, parsed)| {
                (LocalSettingsPath::InWorktree(path.into()), content, parsed)
            });
        external.chain(internal)
    }

    pub fn discover_local_external_configs_chain(
        &mut self,
        worktree_id: WorktreeId,
        worktree_path: Arc<Path>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) {
        // We should only have one discovery task per worktree.
        if self
            .local_external_config_discovery_tasks
            .contains_key(&worktree_id)
        {
            return;
        }

        let task = cx.spawn({
            let fs = fs.clone();
            async move |this, cx| {
                let discovered_paths = {
                    let mut paths = Vec::new();
                    let mut current = worktree_path.parent().map(|p| p.to_path_buf());
                    while let Some(dir) = current {
                        let dir_path: Arc<Path> = Arc::from(dir.as_path());
                        let path = dir.join(EDITORCONFIG_NAME);
                        let present = fs.is_file(&path).await
                            || matches!(fs.is_symlink(&path).await, Ok(true));
                        paths.push((dir_path, present));
                        current = dir.parent().map(|p| p.to_path_buf());
                    }
                    paths
                };

                this.update(cx, |this, cx| {
                    for (dir_path, present) in discovered_paths {
                        // An existing watcher survives a temporary deletion.
                        if !present && !this.local_external_config_watchers.contains_key(&dir_path)
                        {
                            continue;
                        }
                        let config = this
                            .local_external_config_watchers
                            .entry(dir_path.clone())
                            .or_insert_with(|| ExternalConfigWatcher {
                                watcher: Self::watch(fs.clone(), dir_path, None, cx),
                                worktree_ids: BTreeSet::new(),
                            });
                        if config.worktree_ids.insert(worktree_id) {
                            config.watcher.files.reload_parent();
                        }
                    }
                })
                .ok();
            }
        });

        self.local_external_config_discovery_tasks
            .insert(worktree_id, task);
    }

    fn watch(
        fs: Arc<dyn Fs>,
        root: Arc<Path>,
        worktree_id: Option<WorktreeId>,
        cx: &mut Context<Self>,
    ) -> ConfigWatcher {
        let (watcher, mut updates) = EditorconfigWatcher::new(
            fs.clone(),
            cx.background_executor().clone(),
            root.clone(),
            worktree_id.is_none(),
        );
        let task = cx.spawn(async move |this, cx| {
            while let Some(batch) = updates.next().await {
                this.update(cx, |this, cx| {
                    for update in batch {
                        if let Some(id) = worktree_id {
                            let Some(status) = this
                                .local_config_watchers
                                .get_mut(&id)
                                .and_then(|watch| watch.directories.get_mut(&update.directory))
                                .filter(|status| **status != ConfigStatus::Excluded)
                            else {
                                continue;
                            };
                            if update.present && *status != ConfigStatus::Discovered {
                                *status = ConfigStatus::Discovered;
                                this.discover_local_external_configs_chain(
                                    id,
                                    root.clone(),
                                    fs.clone(),
                                    cx,
                                );
                            }
                            if let Some(content) = update.content {
                                Self::emit_local_change(
                                    this.worktree_state.get(&id),
                                    id,
                                    update.directory,
                                    content,
                                    cx,
                                );
                            }
                        } else if let Some(content) = update.content
                            && let Some(watch) = this.local_external_config_watchers.get(&root)
                        {
                            cx.emit(EditorconfigEvent::ConfigChanged {
                                path: LocalSettingsPath::OutsideWorktree(root.clone()),
                                content,
                                affected_worktree_ids: watch.worktree_ids.iter().copied().collect(),
                            });
                        }
                    }
                })
                .ok();
            }
        });
        ConfigWatcher {
            files: watcher,
            _task: task,
        }
    }

    pub fn update_local_config_watchers(
        &mut self,
        id: WorktreeId,
        root: Arc<Path>,
        fs: Arc<dyn Fs>,
        changes: impl IntoIterator<Item = Arc<RelPath>>,
        allowed: impl Fn(&RelPath) -> Option<bool>,
        cx: &mut Context<Self>,
    ) {
        let worktree =
            self.local_config_watchers
                .entry(id)
                .or_insert_with(|| WorktreeConfigWatcher {
                    watcher: Self::watch(fs.clone(), root.clone(), Some(id), cx),
                    root: root.clone(),
                    directories: BTreeMap::new(),
                });
        let moved = root != worktree.root;
        let parent_changed = worktree.root.parent() != root.parent();
        if moved {
            worktree.watcher = Self::watch(fs.clone(), root.clone(), Some(id), cx);
            worktree.root = root.clone();
        }
        let changed = BTreeSet::from_iter(changes);
        let directories = &mut worktree.directories;
        // Dangling symlinks have no scanner entry. Always check the worktree root.
        for directory in changed.iter().cloned().chain([RelPath::empty_arc()]) {
            directories
                .entry(directory)
                .or_insert(ConfigStatus::Excluded);
        }
        let mut refresh = BTreeMap::new();
        let mut excluded = false;
        let state = self.worktree_state.get(&id);
        directories.retain(|directory, status| {
            let allowed = allowed(directory);
            let enabled = allowed == Some(true);
            let was_enabled = *status != ConfigStatus::Excluded;
            if enabled != was_enabled || (enabled && (moved || changed.contains(directory))) {
                refresh.insert(directory.clone(), enabled);
            }
            if enabled && !was_enabled {
                *status = ConfigStatus::Unknown;
            } else if !enabled && was_enabled {
                excluded |= allowed == Some(false);
                *status = ConfigStatus::Excluded;
                Self::emit_local_change(state, id, directory.clone(), None, cx);
            }
            // Keep excluded directories in case the exclusion is undone before the next scan.
            allowed.is_some()
        });
        let clear_parents = excluded
            && !directories
                .values()
                .any(|status| *status == ConfigStatus::Discovered);
        worktree.watcher.files.refresh(refresh);
        if (parent_changed || clear_parents)
            && self.local_external_config_discovery_tasks.contains_key(&id)
        {
            // Keep watching shared ancestors across moves, even during a temporary deletion.
            let parent = root.parent().filter(|_| !clear_parents);
            let keep = |directory: &Path| parent.is_some_and(|path| path.starts_with(directory));
            self.retain_external_config_watchers(id, keep);
            for (path, _, _) in self.external_configs(id).filter(|(path, _, _)| !keep(path)) {
                cx.emit(EditorconfigEvent::ConfigChanged {
                    path: LocalSettingsPath::OutsideWorktree(path.into()),
                    content: None,
                    affected_worktree_ids: vec![id],
                });
            }
            if parent.is_some() {
                self.discover_local_external_configs_chain(id, root, fs, cx);
            }
        }
    }

    fn emit_local_change(
        state: Option<&EditorconfigWorktreeState>,
        worktree_id: WorktreeId,
        directory: Arc<RelPath>,
        content: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let previous = state.and_then(|state| state.internal_configs.get(&directory));
        // SettingsStore trims local settings and treats whitespace-only files as absent.
        let current = content
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if previous.map(|(text, _)| text.as_str()) != current {
            cx.emit(EditorconfigEvent::ConfigChanged {
                path: LocalSettingsPath::InWorktree(directory),
                content,
                affected_worktree_ids: vec![worktree_id],
            });
        }
    }

    pub fn properties(
        &self,
        for_worktree: WorktreeId,
        for_path: &RelPath,
    ) -> Option<EditorconfigProperties> {
        let state = self.worktree_state.get(&for_worktree);
        let has_internal_configs = state.is_some_and(|state| !state.internal_configs.is_empty());
        let has_external_configs = self.external_configs(for_worktree).next().is_some();
        if !has_internal_configs && !has_external_configs {
            return None;
        }

        let mut properties = EditorconfigProperties::new();
        let internal_root_config_is_root = state
            .and_then(|state| state.internal_configs.get(RelPath::empty()))
            .and_then(|data| data.1.as_ref())
            .is_some_and(|ec| ec.is_root);

        let std_path = for_path.as_std_path();

        if !internal_root_config_is_root {
            for (_, _, parsed_editorconfig) in self.external_configs(for_worktree) {
                if let Some(parsed_editorconfig) = parsed_editorconfig {
                    if parsed_editorconfig.is_root {
                        properties = EditorconfigProperties::new();
                    }
                    for section in &parsed_editorconfig.sections {
                        apply_relevant_properties(section, std_path, &mut properties);
                    }
                }
            }
        }

        if let Some(state) = state {
            let mut internal_configs: SmallVec<[&Editorconfig; 8]> = SmallVec::new();

            for ancestor in for_path.ancestors() {
                if let Some((_, parsed)) = state.internal_configs.get(ancestor) {
                    let config = parsed.as_ref()?;
                    internal_configs.push(config);
                    if config.is_root {
                        break;
                    }
                }
            }

            for config in internal_configs.into_iter().rev() {
                if config.is_root {
                    properties = EditorconfigProperties::new();
                }
                for section in &config.sections {
                    apply_relevant_properties(section, std_path, &mut properties);
                }
            }
        }

        properties.use_fallbacks();
        Some(properties)
    }
}

fn apply_relevant_properties(
    section: &Section,
    std_path: &Path,
    properties: &mut EditorconfigProperties,
) {
    if !section.applies_to(std_path) {
        return;
    }
    let relevant_keys = [
        IndentStyle::key(),
        IndentSize::key(),
        TabWidth::key(),
        EndOfLine::key(),
        MaxLineLen::key(),
        FinalNewline::key(),
        TrimTrailingWs::key(),
    ];
    for (key, value) in section.props().iter() {
        if relevant_keys.contains(&key) {
            properties.insert_raw_for_key(key, value.clone());
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl EditorconfigStore {
    pub fn watches_local_config(&self, id: WorktreeId, directory: Arc<RelPath>) -> bool {
        self.local_config_watchers
            .get(&id)
            .and_then(|watcher| watcher.directories.get(&directory))
            .is_some_and(|status| *status != ConfigStatus::Excluded)
    }

    pub fn test_state(&self) -> (Vec<WorktreeId>, Vec<Arc<Path>>, Vec<Arc<Path>>) {
        let worktree_ids: Vec<_> = self.worktree_state.keys().copied().collect();
        let external_paths: Vec<_> = self.external_configs.keys().cloned().collect();
        let watcher_paths: Vec<_> = self
            .local_external_config_watchers
            .keys()
            .cloned()
            .collect();
        (worktree_ids, external_paths, watcher_paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, fs_watcher::poll_interval};
    use gpui::{AppContext as _, Entity, TestAppContext};
    use serde_json::json;
    use std::{cell::Cell, rc::Rc};
    use util::path;

    fn poll_configs(cx: &mut TestAppContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(poll_interval());
        cx.run_until_parked();
    }

    fn test_store(cx: &mut TestAppContext) -> (Entity<EditorconfigStore>, Rc<Cell<usize>>) {
        let store = cx.new(|_| EditorconfigStore::default());
        let emissions = Rc::new(Cell::new(0));
        cx.update(|cx| {
            let emissions = emissions.clone();
            cx.subscribe(&store, move |store, event: &EditorconfigEvent, cx| {
                emissions.set(emissions.get() + 1);
                let EditorconfigEvent::ConfigChanged {
                    path,
                    content,
                    affected_worktree_ids,
                } = event;
                store.update(cx, |store, _| {
                    for worktree_id in affected_worktree_ids {
                        store
                            .set_configs(*worktree_id, path.clone(), content.as_deref())
                            .expect("external config applies");
                    }
                });
            })
            .detach();
        });
        (store, emissions)
    }

    fn discover(
        store: &Entity<EditorconfigStore>,
        fs: &Arc<FakeFs>,
        worktree_id: WorktreeId,
        path: &str,
        cx: &mut TestAppContext,
    ) {
        store.update(cx, |store, cx| {
            store.discover_local_external_configs_chain(
                worktree_id,
                Path::new(path).into(),
                fs.clone(),
                cx,
            );
        });
        cx.run_until_parked();
    }

    fn indent_size(
        store: &Entity<EditorconfigStore>,
        worktree_id: WorktreeId,
        cx: &TestAppContext,
    ) -> Option<IndentSize> {
        let file = RelPath::from_unix_str("file.txt").expect("valid relative path");
        store.read_with(cx, |store, _| {
            store
                .properties(worktree_id, file)?
                .get::<IndentSize>()
                .ok()
        })
    }

    #[gpui::test]
    async fn test_external_config_watcher_survives_clearing_and_removal(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/parent"),
            json!({
                ".editorconfig": "root = true\n[*]\nindent_size = 2\n",
                "worktree_a": {},
                "worktree_b": {},
            }),
        )
        .await;
        let (store, _) = test_store(cx);
        let first = WorktreeId::from_usize(1);
        let second = WorktreeId::from_usize(2);
        let parent: Arc<Path> = Path::new(path!("/parent")).into();
        let config_path = Path::new(path!("/parent/.editorconfig"));
        discover(&store, &fs, first, path!("/parent/worktree_a"), cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(2)));

        fs.write(config_path, &[0xff])
            .await
            .expect("invalid UTF-8 is written");
        poll_configs(cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(2)));

        fs.write(config_path, b"")
            .await
            .expect("external config empties");
        poll_configs(cx);
        assert_eq!(indent_size(&store, first, cx), None);
        store.read_with(cx, |store, _| {
            assert!(store.external_configs.is_empty());
            assert_eq!(store.local_external_config_watchers.len(), 1);
        });

        discover(&store, &fs, second, path!("/parent/worktree_b"), cx);
        store.read_with(cx, |store, _| {
            assert!(store.external_configs.is_empty());
            assert_eq!(store.local_external_config_watchers.len(), 1);
            assert_eq!(
                store
                    .local_external_config_watchers
                    .get(&parent)
                    .expect("shared watcher exists")
                    .worktree_ids,
                BTreeSet::from_iter([first, second]),
            );
        });

        fs.write(config_path, b"root = true\n[*]\nindent_size = 6\n")
            .await
            .expect("external config refills");
        poll_configs(cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(6)));
        assert_eq!(indent_size(&store, second, cx), Some(IndentSize::Value(6)));

        fs.remove_file(config_path, Default::default())
            .await
            .expect("external config is deleted");
        poll_configs(cx);
        assert_eq!(indent_size(&store, first, cx), None);
        assert_eq!(indent_size(&store, second, cx), None);
        store.update(cx, |store, _| store.remove_for_worktree(second));
        discover(&store, &fs, second, path!("/parent/worktree_b"), cx);
        store.update(cx, |store, _| store.remove_for_worktree(first));
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert!(store.external_configs.is_empty());
            assert_eq!(store.local_external_config_watchers.len(), 1);
            assert_eq!(
                store
                    .local_external_config_watchers
                    .get(&parent)
                    .expect("surviving watcher exists")
                    .worktree_ids,
                BTreeSet::from_iter([second]),
            );
        });

        fs.atomic_write(
            config_path.to_path_buf(),
            "root = true\n[*]\nindent_size = 8\n".to_owned(),
        )
        .await
        .expect("external config is recreated");
        poll_configs(cx);
        assert_eq!(indent_size(&store, first, cx), None);
        assert_eq!(indent_size(&store, second, cx), Some(IndentSize::Value(8)));
        store.update(cx, |store, _| store.remove_for_worktree(second));
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert!(store.external_configs.is_empty());
            assert!(store.local_external_config_discovery_tasks.is_empty());
            assert!(store.local_external_config_watchers.is_empty());
            assert!(store.worktree_state.is_empty());
        });
        assert!(fs.watch_calls().is_empty());
    }

    #[gpui::test]
    async fn test_external_config_polling_is_quiet_until_changes(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/parent"),
            json!({
                ".editorconfig": "root = true\n[*]\nindent_size = 2\n",
                "worktree_a": {},
                "worktree_b": {},
            }),
        )
        .await;
        let (store, emissions) = test_store(cx);
        let first = WorktreeId::from_usize(1);
        let second = WorktreeId::from_usize(2);
        let config_path = Path::new(path!("/parent/.editorconfig"));
        let read_dir_calls = fs.read_dir_call_count();

        discover(&store, &fs, first, path!("/parent/worktree_a"), cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(2)));
        assert_eq!(emissions.get(), 1);

        poll_configs(cx);
        fs.write(Path::new(path!("/parent/worktree_a/notes.txt")), b"notes")
            .await
            .expect("unrelated file is written");
        fs.create_dir(Path::new(path!("/parent/unrelated/nested")))
            .await
            .expect("unrelated directory is created");
        poll_configs(cx);
        assert_eq!(emissions.get(), 1);

        fs.write(config_path, &[0xff])
            .await
            .expect("invalid UTF-8 is written");
        poll_configs(cx);
        poll_configs(cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(2)));
        assert_eq!(emissions.get(), 1);

        fs.write(config_path, b"root = true\n[*]\nindent_size = 4\n")
            .await
            .expect("external config recovers");
        poll_configs(cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(4)));
        assert_eq!(emissions.get(), 2);

        // Attaching another worktree reloads the unchanged config for it
        discover(&store, &fs, second, path!("/parent/worktree_b"), cx);
        assert_eq!(indent_size(&store, second, cx), Some(IndentSize::Value(4)));
        assert_eq!(emissions.get(), 3);
        assert!(fs.watch_calls().is_empty());
        assert_eq!(fs.read_dir_call_count(), read_dir_calls);
    }

    #[gpui::test]
    async fn test_external_config_reaches_owner_attached_during_read_failure(
        cx: &mut TestAppContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/parent"),
            json!({
                "target": { "editorconfig": "root = true\n[*]\nindent_size = 2\n" },
                "worktree_a": {},
                "worktree_b": {},
            }),
        )
        .await;
        fs.insert_symlink(
            path!("/parent/.editorconfig"),
            path!("target/editorconfig").into(),
        )
        .await;
        let (store, _) = test_store(cx);
        let first = WorktreeId::from_usize(1);
        let second = WorktreeId::from_usize(2);
        let target_path = Path::new(path!("/parent/target/editorconfig"));

        discover(&store, &fs, first, path!("/parent/worktree_a"), cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(2)));
        fs.write(target_path, &[0xff])
            .await
            .expect("invalid UTF-8 is written");
        poll_configs(cx);

        // The link lets another worktree attach while its target is unreadable
        discover(&store, &fs, second, path!("/parent/worktree_b"), cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(2)));
        assert_eq!(indent_size(&store, second, cx), None);

        fs.write(target_path, b"root = true\n[*]\nindent_size = 2\n")
            .await
            .expect("target recovers its accepted content");
        poll_configs(cx);
        assert_eq!(indent_size(&store, first, cx), Some(IndentSize::Value(2)));
        assert_eq!(indent_size(&store, second, cx), Some(IndentSize::Value(2)));
    }

    #[gpui::test]
    async fn test_config_polling_stops_when_released(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/worktree"), json!({})).await;
        let store = cx.new(|_| EditorconfigStore::default());
        let worktree_id = WorktreeId::from_usize(1);
        store.update(cx, |store, cx| {
            store.update_local_config_watchers(
                worktree_id,
                Path::new(path!("/worktree")).into(),
                fs.clone(),
                [],
                |_| Some(true),
                cx,
            );
        });
        cx.run_until_parked();

        let weak_fs = Arc::downgrade(&fs);
        drop(fs);
        poll_configs(cx);
        assert!(weak_fs.upgrade().is_some());

        store.update(cx, |store, _| store.remove_for_worktree(worktree_id));
        cx.run_until_parked();
        assert!(weak_fs.upgrade().is_none());
    }

    #[test]
    fn test_properties_resolution_and_updates() {
        let mut store = EditorconfigStore::default();
        let worktree_id = WorktreeId::from_usize(1);
        let root = LocalSettingsPath::InWorktree(Arc::from(RelPath::empty()));
        let file_path = RelPath::from_unix_str("src/main.rs").unwrap();

        assert_eq!(store.properties(worktree_id, file_path), None);

        store
            .set_configs(
                worktree_id,
                root.clone(),
                Some("root = true\n\n[*]\nindent_size = 4\n"),
            )
            .unwrap();
        let properties = store.properties(worktree_id, file_path).unwrap();
        assert_eq!(
            properties.get::<IndentSize>().ok(),
            Some(IndentSize::Value(4))
        );

        store
            .set_configs(
                worktree_id,
                root.clone(),
                Some("root = true\n\n[*]\nindent_size = 8\n"),
            )
            .unwrap();
        let properties = store.properties(worktree_id, file_path).unwrap();
        assert_eq!(
            properties.get::<IndentSize>().ok(),
            Some(IndentSize::Value(8))
        );

        store.set_configs(worktree_id, root, None).unwrap();
        assert_eq!(store.properties(worktree_id, file_path), None);
    }

    #[test]
    fn test_nested_config_overrides_and_irrelevant_keys() {
        let mut store = EditorconfigStore::default();
        let worktree_id = WorktreeId::from_usize(1);
        let file_path = RelPath::from_unix_str("src/main.rs").unwrap();

        store
            .set_configs(
                worktree_id,
                LocalSettingsPath::InWorktree(Arc::from(RelPath::empty())),
                Some(
                    "root = true\n\n[*]\nindent_size = 4\nmax_line_length = 100\ncurly_bracket_next_line = true\n",
                ),
            )
            .unwrap();
        store
            .set_configs(
                worktree_id,
                LocalSettingsPath::InWorktree(Arc::from(RelPath::from_unix_str("src").unwrap())),
                Some("[*.rs]\nindent_size = 2\n"),
            )
            .unwrap();

        let properties = store.properties(worktree_id, file_path).unwrap();
        assert_eq!(
            properties.get::<IndentSize>().ok(),
            Some(IndentSize::Value(2))
        );
        assert_eq!(
            properties.get::<MaxLineLen>().ok(),
            Some(MaxLineLen::Value(100))
        );
        assert_eq!(
            properties
                .get_raw_for_key("curly_bracket_next_line")
                .into_option(),
            None
        );

        let other_file = RelPath::from_unix_str("src/main.js").unwrap();
        let properties = store.properties(worktree_id, other_file).unwrap();
        assert_eq!(
            properties.get::<IndentSize>().ok(),
            Some(IndentSize::Value(4))
        );
    }

    #[test]
    fn test_no_properties_after_worktree_removal() {
        let mut store = EditorconfigStore::default();
        let worktree_id = WorktreeId::from_usize(1);
        let file_path = RelPath::from_unix_str("src/main.rs").unwrap();

        store
            .set_configs(
                worktree_id,
                LocalSettingsPath::InWorktree(Arc::from(RelPath::empty())),
                Some("root = true\n\n[*]\nindent_size = 4\n"),
            )
            .unwrap();
        assert!(store.properties(worktree_id, file_path).is_some());

        store.remove_for_worktree(worktree_id);
        assert_eq!(store.properties(worktree_id, file_path), None);
    }
}
