use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Subscription, Task};
use project::{Project, ProjectEntryId, ProjectItem, ProjectPath};

use crate::registry::{ExtensionViewRegistry, RegisteredCustomView};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionDocumentEvent {
    FileChanged,
    TitleChanged,
}

/// Project-level model backing a file-associated extension custom view.
pub struct ExtensionDocumentItem {
    project: Entity<Project>,
    project_path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    abs_path: PathBuf,
    registered_view: RegisteredCustomView,
    last_mtime: Option<SystemTime>,
    _reload_debounce_task: Option<Task<()>>,
    _subscription: Subscription,
}

impl EventEmitter<ExtensionDocumentEvent> for ExtensionDocumentItem {}

impl ExtensionDocumentItem {
    pub fn new(
        project: Entity<Project>,
        project_path: ProjectPath,
        entry_id: Option<ProjectEntryId>,
        abs_path: PathBuf,
        registered_view: RegisteredCustomView,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_mtime = file_mtime(&abs_path);
        let subscription = cx.subscribe(&project, Self::on_project_event);

        Self {
            project,
            project_path,
            entry_id,
            abs_path,
            registered_view,
            last_mtime,
            _reload_debounce_task: None,
            _subscription: subscription,
        }
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub fn project_path(&self) -> &ProjectPath {
        &self.project_path
    }

    pub fn abs_path(&self) -> &PathBuf {
        &self.abs_path
    }

    pub fn registered_view(&self) -> &RegisteredCustomView {
        &self.registered_view
    }

    pub fn file_name(&self) -> String {
        self.abs_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.abs_path.display().to_string())
    }

    fn on_project_event(
        &mut self,
        _project: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        let project::Event::WorktreeUpdatedEntries(worktree_id, updated_entries) = event else {
            return;
        };
        if *worktree_id != self.project_path.worktree_id {
            return;
        }

        let target_matched = updated_entries.iter().any(|(path, entry_id, _)| {
            path.as_ref() == self.project_path.path.as_ref()
                || self.entry_id.is_some_and(|id| id == *entry_id)
        });
        if !target_matched {
            return;
        }

        let current_mtime = file_mtime(&self.abs_path);
        if current_mtime != self.last_mtime || current_mtime.is_none() {
            self.last_mtime = current_mtime;
            // Debounce file-change reloads so compilers (pdflatex, typst) finish
            // writing the output file before the sidecar re-reads it.
            self._reload_debounce_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.last_mtime = file_mtime(&this.abs_path);
                    cx.emit(ExtensionDocumentEvent::FileChanged);
                    cx.notify();
                });
            }));
        }
    }
}

fn file_mtime(path: &PathBuf) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

impl ProjectItem for ExtensionDocumentItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let registry = ExtensionViewRegistry::try_global(cx)?;
        let registered_view = registry.match_file_path(path.path.as_std_path())?;
        let abs_path = project.read(cx).absolute_path(path, cx)?;
        let entry_id = project
            .read(cx)
            .entry_for_path(path, cx)
            .map(|entry| entry.id);

        let project = project.clone();
        let project_path = path.clone();
        let entity = cx.new(|cx| {
            ExtensionDocumentItem::new(
                project,
                project_path,
                entry_id,
                abs_path,
                registered_view,
                cx,
            )
        });
        Some(Task::ready(Ok(entity)))
    }

    fn entry_id(&self, _cx: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _cx: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}
