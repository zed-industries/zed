use crate::{
    DiagnosticSummary, Event, LspStore, Project, ProjectPath, UpdatedEntriesSet, WorktreeId,
    debounced_delay::DebouncedDelay,
};
use collections::{HashMap, HashSet};
use gpui::{AppContext, Context, Entity, EventEmitter, Subscription, Task, WeakEntity};
use gpui_incremental::{IncrementalMap, MapChanges};
use language::DiagnosticSeverity;
use std::{mem, ops::ControlFlow, sync::Arc, time::Duration};
use util::rel_path::RelPath;

pub struct ProjectDiagnostics {
    summaries: IncrementalMap<ProjectPath, DiagnosticSummary>,
    pending_paths: HashMap<WorktreeId, HashSet<Arc<RelPath>>>,
    debounce: DebouncedDelay<Self>,
    _subscription: Subscription,
}

/// A batch of diagnostic updates in which at least one path's highest severity changes.
#[derive(Clone)]
pub struct SeverityChanged {
    /// Includes paths where only the counts changed so their badges stay up to date.
    pub summaries: MapChanges<ProjectPath, DiagnosticSummary>,
    pub severities: MapChanges<ProjectPath, DiagnosticSeverity>,
}

/// A batch of diagnostic count changes that leave every path's highest severity unchanged.
#[derive(Clone)]
pub struct CountsOnlyChanged(pub MapChanges<ProjectPath, DiagnosticSummary>);

impl EventEmitter<SeverityChanged> for ProjectDiagnostics {}
impl EventEmitter<CountsOnlyChanged> for ProjectDiagnostics {}

impl Project {
    pub fn diagnostics(&mut self, cx: &mut Context<Self>) -> Entity<ProjectDiagnostics> {
        if let Some(diagnostics) = self.diagnostics.as_ref().and_then(WeakEntity::upgrade) {
            return diagnostics;
        }

        let project = cx.entity();
        let diagnostics = cx.new(|cx| ProjectDiagnostics {
            summaries: IncrementalMap::new(self.diagnostic_summaries_by_path(false, cx)),
            pending_paths: HashMap::default(),
            debounce: DebouncedDelay::new(),
            _subscription: cx.subscribe(&project, ProjectDiagnostics::on_project_event),
        });
        self.diagnostics = Some(diagnostics.downgrade());
        diagnostics
    }
}

impl ProjectDiagnostics {
    pub fn summary(&self, path: &ProjectPath) -> Option<&DiagnosticSummary> {
        self.summaries.get(path)
    }

    pub fn severity(&self, path: &ProjectPath) -> Option<DiagnosticSeverity> {
        self.summary(path).and_then(DiagnosticSummary::severity)
    }

    pub fn severities(&self) -> impl Iterator<Item = (&ProjectPath, DiagnosticSeverity)> {
        self.summaries
            .iter()
            .filter_map(|(path, summary)| Some((path, summary.severity()?)))
    }

    fn apply(
        &mut self,
        updates: impl IntoIterator<Item = (ProjectPath, Option<DiagnosticSummary>)>,
        cx: &mut Context<Self>,
    ) {
        let summaries = self.summaries.apply(updates);
        if summaries.is_empty() {
            return;
        }
        let severities = summaries.filter_map(DiagnosticSummary::severity);
        if severities.is_empty() {
            cx.emit(CountsOnlyChanged(summaries));
        } else {
            cx.emit(SeverityChanged {
                summaries,
                severities,
            });
        }
    }

    pub(crate) fn remove_worktree(&mut self, id: WorktreeId, cx: &mut Context<Self>) {
        self.pending_paths.remove(&id);
        let removals = self
            .summaries
            .iter()
            .filter(|(path, _)| path.worktree_id == id)
            .map(|(path, _)| (path.clone(), None))
            .collect::<Vec<_>>();
        self.apply(removals, cx);
    }

    fn on_project_event(
        &mut self,
        project: Entity<Project>,
        event: &Event,
        cx: &mut Context<Self>,
    ) {
        match event {
            Event::DiagnosticsUpdated { paths, .. } => {
                for path in paths {
                    self.pending_paths
                        .entry(path.worktree_id)
                        .or_default()
                        .insert(path.path.clone());
                }
            }
            Event::WorktreeUpdatedEntries(id, changes) => {
                let store = project.read(cx).lsp_store.read(cx);
                if self.queue_changed_entries(store, *id, changes).is_break() {
                    return;
                }
            }
            Event::WorktreeAdded(id) => {
                let store = project.read(cx).lsp_store.read(cx);
                let Some(summaries) = store.diagnostic_summaries.get(id) else {
                    return;
                };
                self.pending_paths
                    .entry(*id)
                    .or_default()
                    .extend(summaries.keys().cloned());
            }
            Event::WorktreeRemoved(id) => return self.remove_worktree(*id, cx),
            _ => return,
        }
        if self.pending_paths.is_empty() {
            return;
        }

        let project = project.downgrade();
        self.debounce
            .fire_new(Duration::from_millis(30), cx, move |this, cx| {
                if let Some(project) = project.upgrade() {
                    this.refresh(&project, cx);
                }
                Task::ready(())
            });
    }

    fn queue_changed_entries(
        &mut self,
        store: &LspStore,
        worktree_id: WorktreeId,
        changes: &UpdatedEntriesSet,
    ) -> ControlFlow<()> {
        let Some(summaries) = store.diagnostic_summaries.get(&worktree_id) else {
            return ControlFlow::Break(());
        };
        let mut paths = changes
            .iter()
            .filter_map(|(path, _, _)| {
                let servers = summaries.get(path)?;
                servers
                    .values()
                    .any(|summary| !summary.is_empty())
                    .then(|| path.clone())
            })
            .peekable();
        if paths.peek().is_none() {
            return ControlFlow::Break(());
        }
        self.pending_paths
            .entry(worktree_id)
            .or_default()
            .extend(paths);
        ControlFlow::Continue(())
    }

    fn refresh(&mut self, project: &Entity<Project>, cx: &mut Context<Self>) {
        let project = project.read(cx);
        let store = project.lsp_store.read(cx);
        let pending = mem::take(&mut self.pending_paths);
        let mut updates = Vec::with_capacity(pending.values().map(HashSet::len).sum());
        for (worktree_id, paths) in pending {
            let worktree = project
                .worktree_for_id(worktree_id, cx)
                .map(|tree| tree.read(cx))
                .filter(|tree| tree.is_visible());
            let summaries = store.diagnostic_summaries.get(&worktree_id);
            for path in paths {
                let summary = worktree
                    .and_then(|tree| tree.entry_for_path(&path))
                    .filter(|entry| !entry.is_ignored)
                    .and_then(|_| summaries?.get(&path))
                    .map(DiagnosticSummary::from_servers)
                    .filter(|summary| !summary.is_empty());
                updates.push((ProjectPath { worktree_id, path }, summary));
            }
        }

        self.apply(updates, cx);
    }
}
