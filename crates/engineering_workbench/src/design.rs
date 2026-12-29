use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use engineering_engine::{
    DesignDocument, EngineAdapter, EngineSession, EngineStatus, Recovery, SaveMode, SessionEvent,
};
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, EventEmitter, SharedString, Subscription, Task,
};
use language::Buffer;
use project::{
    LocalEditReservation, OpenAsText, Project, ProjectPath, WorktreeId,
    trusted_worktrees::TrustedWorktrees,
};
use serde_json::{Value, json};
use workspace::{WorkbenchKind, item::SaveOptions};

/// What sets the files of one workbench apart from those of another.
#[derive(Clone, Copy)]
pub struct Discipline {
    pub kind: WorkbenchKind,
    /// The engine for a design in the folder of a project, and the file that it
    /// opens. Designs with the same file share a session.
    pub engine_for: fn(&Path, &Path) -> Result<(Arc<dyn EngineAdapter>, PathBuf)>,
    /// Whether the engine reads files with this extension.
    pub reads_extension: fn(&str) -> bool,
}

/// An open file of a project, connected to the engine session of its design.
pub struct Design {
    discipline: Discipline,
    project: Entity<Project>,
    abs_path: Arc<Path>,
    project_path: ProjectPath,
    file_name: SharedString,
    session: Option<Entity<EngineSession>>,
    error: Option<SharedString>,
    notice: Option<Notice>,
    /// Keeps the file out of text editors while the design has changes.
    reservation: Option<LocalEditReservation>,
    _connect: Task<()>,
    _session_events: Option<Subscription>,
    _project_events: Subscription,
}

pub(crate) struct Notice {
    pub text: SharedString,
    pub is_error: bool,
    /// The text buffers of the file that keep it from being edited.
    pub text_buffers: Vec<EntityId>,
    /// Tell when the text no longer does that.
    _text_events: Vec<Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DesignEvent {
    /// The content of the design is another one.
    Changed,
    /// Only something about the design changed, such as whether it is saved.
    Updated,
    /// Other files of the project changed, which the design can link to.
    FilesChanged,
    /// The engine made a change that a person has to see checked.
    CheckNeeded,
}

impl EventEmitter<DesignEvent> for Design {}

/// The engines read files that a design names, and run outside Zee.
pub fn require_trust(
    project: &Entity<Project>,
    worktree: WorktreeId,
    kind: WorkbenchKind,
    cx: &mut App,
) -> Result<()> {
    let title = kind.title();
    let project = project.read(cx);
    ensure!(project.is_local(), "{title} requires a local project.");
    let store = project.worktree_store();
    let trust = TrustedWorktrees::try_get_global(cx).context("Project trust is unavailable.")?;
    ensure!(
        trust.update(cx, |trust, cx| trust.require_trust(&store, worktree, cx)),
        "{title} is disabled in restricted projects. Trust the project, then retry."
    );
    Ok(())
}

impl Design {
    pub(crate) fn new(
        discipline: Discipline,
        project: Entity<Project>,
        abs_path: PathBuf,
        project_path: ProjectPath,
        cx: &mut Context<Self>,
    ) -> Self {
        let file_name = abs_path.file_name().unwrap_or(abs_path.as_os_str());
        let file_name = SharedString::new(file_name.to_string_lossy());
        let project_events = cx.subscribe(&project, Self::handle_project_event);
        let mut this = Self {
            discipline,
            project,
            abs_path: abs_path.into(),
            project_path,
            file_name,
            session: None,
            error: None,
            notice: None,
            reservation: None,
            _connect: Task::ready(()),
            _session_events: None,
            _project_events: project_events,
        };
        this.connect(cx);
        this
    }

    pub fn abs_path(&self) -> &Arc<Path> {
        &self.abs_path
    }

    pub fn project_path(&self) -> &ProjectPath {
        &self.project_path
    }

    pub fn file_name(&self) -> &SharedString {
        &self.file_name
    }

    pub fn session(&self) -> Option<&Entity<EngineSession>> {
        self.session.as_ref()
    }

    /// Why the design could not be opened at all.
    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    /// The top folder of the project that the file is in.
    pub fn project_folder(&self, cx: &App) -> Option<PathBuf> {
        let project = self.project.read(cx);
        let worktree = project.worktree_for_id(self.project_path.worktree_id, cx)?;
        Some(worktree.read(cx).abs_path().to_path_buf())
    }

    pub(crate) fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// What the line above the canvas says.
    pub fn notice_text(&self) -> Option<&str> {
        self.notice.as_ref().map(|notice| notice.text.as_ref())
    }

    pub(crate) fn dismiss_notice(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        cx.notify();
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        let worktree = self.project_path.worktree_id;
        if let Err(error) = require_trust(&self.project, worktree, self.discipline.kind, cx) {
            self.error = Some(format!("{error:#}").into());
            cx.notify();
            return;
        }
        let design = self.abs_path.clone();
        let engine_for = self.discipline.engine_for;
        let project = self.project.read(cx);
        let worktree = project.worktree_for_id(self.project_path.worktree_id, cx);
        let folder = worktree.map(|worktree| worktree.read(cx).abs_path());
        let folder = folder.unwrap_or_else(|| design.clone());
        self._connect = cx.spawn(async move |this, cx| {
            let engine = cx
                .background_spawn(async move { engine_for(&design, &folder) })
                .await;
            if let Err(error) = this.update(cx, |this, cx| {
                match engine {
                    Ok((engine, file)) => {
                        let session = EngineSession::for_project(engine, file.into(), cx);
                        this._session_events =
                            Some(cx.subscribe(&session, Self::handle_session_event));
                        this.session = Some(session);
                        // Another view can have opened the session before.
                        cx.emit(DesignEvent::Changed);
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            }) {
                log::debug!("the design closed before its engine started: {error}");
            }
        });
        cx.notify();
    }

    pub(crate) fn retry(&mut self, cx: &mut Context<Self>) {
        match &self.session {
            Some(session) => session.update(cx, |session, cx| session.restart(cx)),
            None => self.connect(cx),
        }
    }

    fn handle_session_event(
        &mut self,
        _: Entity<EngineSession>,
        event: &SessionEvent,
        cx: &mut Context<Self>,
    ) {
        if !self.is_dirty(cx) {
            self.reservation = None;
        }
        cx.emit(match event {
            SessionEvent::DesignChanged => DesignEvent::Changed,
            SessionEvent::StatusChanged | SessionEvent::StateChanged => DesignEvent::Updated,
        });
        cx.notify();
    }

    /// What the engine knows about this file, if it is part of the design.
    pub fn document<'a>(&self, cx: &'a App) -> Option<&'a DesignDocument> {
        let session = self.session.as_ref()?.read(cx);
        let folder = session.project().parent()?;
        session
            .state()
            .documents
            .iter()
            .find(|document| folder.join(document.path.as_ref()) == *self.abs_path)
    }

    pub fn is_ready(&self, cx: &App) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|session| *session.read(cx).status() == EngineStatus::Ready)
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|session| session.read(cx).has_unsaved_changes())
    }

    pub fn show_error(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        log::warn!("the design was not changed: {error:#}");
        let open_as_text = error.downcast_ref::<OpenAsText>();
        let text_buffers = open_as_text.map_or_else(Vec::new, |open| open.buffers.clone());
        let text_events = self.text_buffers(&text_buffers, cx);
        let text_events = text_events.into_iter().flat_map(|buffer| {
            [
                cx.observe(&buffer, |this, _, cx| this.check_text(cx)),
                cx.observe_release(&buffer, |this, _, cx| this.check_text(cx)),
            ]
        });
        self.notice = Some(Notice {
            text: format!("{error:#}").into(),
            is_error: true,
            _text_events: text_events.collect(),
            text_buffers,
        });
        cx.notify();
    }

    pub fn show_notice(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.notice = Some(Notice {
            text: text.into(),
            is_error: false,
            text_buffers: Vec::new(),
            _text_events: Vec::new(),
        });
        cx.notify();
    }

    fn text_buffers(&self, ids: &[EntityId], cx: &App) -> Vec<Entity<Buffer>> {
        let buffers = self.project.read(cx).opened_buffers(cx).into_iter();
        buffers
            .filter(|buffer| ids.contains(&buffer.entity_id()))
            .collect()
    }

    /// Takes the notice away once the text of the file has no changes left.
    fn check_text(&mut self, cx: &mut Context<Self>) {
        let Some(notice) = &self.notice else {
            return;
        };
        let buffers = self.text_buffers(&notice.text_buffers, cx);
        if !buffers.iter().any(|buffer| buffer.read(cx).is_dirty()) {
            self.dismiss_notice(cx);
        }
    }

    /// Goes back to the file on disk for text that has changes but no tab.
    pub(crate) fn discard_text(&mut self, cx: &mut Context<Self>) {
        let Some(notice) = &self.notice else {
            return;
        };
        let buffers = self.text_buffers(&notice.text_buffers, cx);
        let reloaded = self.project.update(cx, |project, cx| {
            project.reload_buffers(buffers.into_iter().collect(), false, cx)
        });
        let reloaded = cx.background_spawn(async move { reloaded.await.map(|_| ()) });
        self.report(reloaded, cx);
    }

    /// Runs a command that changes the design. Shows why it was refused, and
    /// then resolves with nothing.
    pub fn change(
        &mut self,
        command: &str,
        arguments: Value,
        cx: &mut Context<Self>,
    ) -> Task<Option<Value>> {
        let session = match self.prepare_change(cx) {
            Ok(session) => session,
            Err(error) => {
                self.show_error(&error, cx);
                return Task::ready(None);
            }
        };
        self.notice = None;
        let changed = session.update(cx, |session, cx| session.run(command, arguments, cx));
        cx.spawn(async move |this, cx| match changed.await {
            Ok(reply) => Some(reply),
            Err(error) => {
                if let Err(closed) = this.update(cx, |this, cx| this.show_error(&error, cx)) {
                    log::debug!("the design closed before its change ended: {closed}");
                }
                None
            }
        })
    }

    /// Takes the file for a change that does not go through [`Self::change`],
    /// such as a drag. Shows why that is refused, and returns whether it is not.
    pub fn begin_change(&mut self, cx: &mut Context<Self>) -> bool {
        match self.prepare_change(cx) {
            Ok(_) => true,
            Err(error) => {
                self.show_error(&error, cx);
                false
            }
        }
    }

    fn prepare_change(&mut self, cx: &mut Context<Self>) -> Result<Entity<EngineSession>> {
        let session = self
            .session
            .clone()
            .context("The design is not open yet.")?;
        ensure!(
            session.read(cx).state().recoverable.is_empty(),
            "Restore or discard the recovered work first."
        );
        if self.reservation.is_none() {
            let project = self.project.read(cx);
            self.reservation = Some(project.reserve_local_edit(&self.project_path, cx)?);
        }
        Ok(session)
    }

    pub fn can_undo(&self, cx: &App) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|session| session.read(cx).state().undo_depth > 0)
    }

    pub fn can_redo(&self, cx: &App) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|session| session.read(cx).state().redo_depth > 0)
    }

    pub fn undo(&mut self, cx: &mut Context<Self>) {
        if self.can_undo(cx) {
            self.change("undo", json!({}), cx).detach();
        }
    }

    pub fn redo(&mut self, cx: &mut Context<Self>) {
        if self.can_redo(cx) {
            self.change("redo", json!({}), cx).detach();
        }
    }

    pub fn roll_history(&mut self, position: usize, cx: &mut Context<Self>) {
        match self.prepare_change(cx) {
            Ok(session) => {
                let rolled = session.update(cx, |session, cx| session.roll_history(position, cx));
                self.report(rolled, cx);
            }
            Err(error) => self.show_error(&error, cx),
        }
    }

    /// Returns the new file that has the design now, if it could not go into its
    /// own.
    pub(crate) fn save(
        &mut self,
        options: SaveOptions,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<PathBuf>>> {
        let Some(session) = self.session.clone().filter(|_| self.is_dirty(cx)) else {
            return Task::ready(Ok(None));
        };
        let mode = if options.autosave {
            SaveMode::Checked
        } else {
            SaveMode::Unfinished
        };
        let saved = session.update(cx, |session, cx| session.save(mode, cx));
        cx.spawn(async move |this, cx| {
            let outcome = match saved.await {
                // Unfinished work stays unsaved until a person saves it.
                Err(error) if mode == SaveMode::Checked => {
                    log::info!("the design was not saved automatically: {error:#}");
                    return Ok(None);
                }
                outcome => outcome?,
            };
            this.update(cx, |this, cx| {
                this.dismiss_notice(cx);
                if !outcome.unfinished.is_empty() {
                    let problems = outcome.unfinished.join(", ");
                    let notice = format!("Saved. The checks found new problems: {problems}.");
                    this.show_notice(notice, cx);
                }
                if let Some(file) = &outcome.saved_as {
                    let shown = file.file_name().unwrap_or_default().to_string_lossy();
                    let notice = format!(
                        "Saved as {shown}. {} is unchanged, because its format holds only the \
                         shape.",
                        this.file_name
                    );
                    this.show_notice(notice, cx);
                }
                outcome.saved_as
            })
        })
    }

    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        match &self.session {
            Some(session) => session.update(cx, |session, cx| session.discard_changes(cx)),
            None => Task::ready(Ok(())),
        }
    }

    pub(crate) fn discard_changes(&mut self, cx: &mut Context<Self>) {
        let discarded = self.reload(cx);
        self.report(discarded, cx);
    }

    pub(crate) fn recover(&mut self, recovery: Recovery, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let recovered = session.update(cx, |session, cx| session.recover(recovery, cx));
        self.report(recovered, cx);
    }

    fn report(&mut self, task: Task<Result<()>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let shown = this.update(cx, |this, cx| match &result {
                Ok(()) => this.dismiss_notice(cx),
                Err(error) => this.show_error(error, cx),
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its change ended: {error}");
            }
        })
        .detach();
    }

    fn handle_project_event(
        &mut self,
        _: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        let project::Event::WorktreeUpdatedEntries(_, changes) = event else {
            return;
        };
        cx.emit(DesignEvent::FilesChanged);
        let is_design = changes.iter().any(|(path, _, _)| {
            path.extension()
                .is_some_and(self.discipline.reads_extension)
        });
        let Some(session) = self
            .session
            .clone()
            .filter(|_| is_design && self.is_ready(cx))
        else {
            return;
        };
        let checked = session.update(cx, |session, cx| session.check_disk(cx));
        cx.background_spawn(async move {
            if let Err(error) = checked.await {
                log::warn!("could not read the changed files again: {error:#}");
            }
        })
        .detach();
    }
}
