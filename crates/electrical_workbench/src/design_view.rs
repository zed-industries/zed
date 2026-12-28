use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use engineering_engine::{
    DesignDocument, EngineSession, EngineStatus, SessionEvent, kelvin::Kelvin,
};
use gpui::{Entity, EventEmitter, FocusHandle, Focusable, Subscription, Task};
use language::Capability;
use project::{Project, ProjectPath, trusted_worktrees::TrustedWorktrees};
use ui::prelude::*;
use workspace::{
    Item, ItemNavHistory,
    item::{ItemBufferKind, ItemEvent},
};

/// A schematic or board, shown from the engine session of its project.
pub struct DesignView {
    project: Entity<Project>,
    pub(crate) abs_path: Arc<Path>,
    project_path: ProjectPath,
    file_name: SharedString,
    focus_handle: FocusHandle,
    nav_history: Option<ItemNavHistory>,
    session: Option<Entity<EngineSession>>,
    error: Option<SharedString>,
    _connect: Task<()>,
    _session_events: Option<Subscription>,
}

pub enum DesignViewEvent {
    UpdateTab,
}

impl DesignView {
    pub fn new(
        project: Entity<Project>,
        abs_path: PathBuf,
        project_path: ProjectPath,
        cx: &mut Context<Self>,
    ) -> Self {
        let file_name = SharedString::new(
            abs_path
                .file_name()
                .unwrap_or(abs_path.as_os_str())
                .to_string_lossy(),
        );
        let mut this = Self {
            project,
            abs_path: abs_path.into(),
            project_path,
            file_name,
            focus_handle: cx.focus_handle(),
            nav_history: None,
            session: None,
            error: None,
            _connect: Task::ready(()),
            _session_events: None,
        };
        this.connect(cx);
        this
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        if let Err(error) = self.require_trust(cx) {
            self.error = Some(format!("{error:#}").into());
            cx.notify();
            return;
        }
        let design = self.abs_path.clone();
        self._connect = cx.spawn(async move |this, cx| {
            let project = cx
                .background_spawn(async move { Kelvin::project_file(&design) })
                .await;
            if let Err(error) = this.update(cx, |this, cx| {
                match project {
                    Ok(project) => {
                        let session = EngineSession::for_project(
                            Arc::new(Kelvin::locate()),
                            project.into(),
                            cx,
                        );
                        this._session_events =
                            Some(cx.subscribe(&session, Self::handle_session_event));
                        this.session = Some(session);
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

    fn retry(&mut self, cx: &mut Context<Self>) {
        match &self.session {
            Some(session) => session.update(cx, |session, cx| session.restart(cx)),
            None => self.connect(cx),
        }
    }

    /// The engine reads files that a design names, and runs outside Zee.
    fn require_trust(&self, cx: &mut App) -> Result<()> {
        let project = self.project.read(cx);
        ensure!(
            project.is_local(),
            "Electrical CAD requires a local project."
        );
        let worktree = self.project_path.worktree_id;
        let store = project.worktree_store();
        let trust =
            TrustedWorktrees::try_get_global(cx).context("Project trust is unavailable.")?;
        ensure!(
            trust.update(cx, |trust, cx| trust.require_trust(&store, worktree, cx)),
            "Electrical CAD is disabled in restricted projects. Trust the project, then retry."
        );
        Ok(())
    }

    fn handle_session_event(
        &mut self,
        _: Entity<EngineSession>,
        _: &SessionEvent,
        cx: &mut Context<Self>,
    ) {
        cx.emit(DesignViewEvent::UpdateTab);
        cx.notify();
    }

    fn document<'a>(&self, cx: &'a App) -> Option<&'a DesignDocument> {
        let session = self.session.as_ref()?.read(cx);
        let folder = session.project().parent()?;
        session
            .state()
            .documents
            .iter()
            .find(|document| folder.join(document.path.as_ref()) == *self.abs_path)
    }

    fn render_message(
        &self,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
        action: Option<&'static str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .p_4()
            .child(Headline::new(title).size(HeadlineSize::Small))
            .child(Label::new(detail).color(Color::Muted))
            .when_some(action, |message, action| {
                message.child(
                    div().debug_selector(|| "retry-engine".into()).child(
                        Button::new("retry-engine", action)
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_body(&self, cx: &Context<Self>) -> AnyElement {
        if let Some(error) = &self.error {
            return self.render_message(
                "Could not open this design",
                error.clone(),
                Some("Retry"),
                cx,
            );
        }
        let Some(session) = &self.session else {
            return self.render_message("Opening design…", "", None, cx);
        };
        let session = session.read(cx);
        match session.status() {
            EngineStatus::Starting => self.render_message(
                "Opening design…",
                format!("Starting {}", session.engine_name()),
                None,
                cx,
            ),
            EngineStatus::Failed(reason) => self.render_message(
                format!("{} stopped", session.engine_name()),
                reason.clone(),
                Some("Restart"),
                cx,
            ),
            EngineStatus::Ready => match self.document(cx) {
                Some(document) => self.render_message(
                    self.file_name.clone(),
                    format!(
                        "{} items · revision {}",
                        document.item_count,
                        session.state().revision
                    ),
                    None,
                    cx,
                ),
                None => self.render_message(
                    "This file is not part of the open project",
                    format!(
                        "{} does not use {}.",
                        session.project().display(),
                        self.file_name
                    ),
                    None,
                    cx,
                ),
            },
        }
    }
}

impl EventEmitter<DesignViewEvent> for DesignView {}

impl Focusable for DesignView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for DesignView {
    type Event = DesignViewEvent;

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.file_name.clone()
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::new(self.abs_path.to_string_lossy()))
    }

    fn active_project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn capability(&self, _: &App) -> Capability {
        Capability::ReadOnly
    }

    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        match event {
            DesignViewEvent::UpdateTab => emit(ItemEvent::UpdateTab),
        }
    }

    fn set_nav_history(&mut self, history: ItemNavHistory, _: &mut Window, _: &mut Context<Self>) {
        self.nav_history = Some(history);
    }

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(history) = &mut self.nav_history {
            history.push_path(self.project_path.clone(), self.abs_path.to_path_buf(), cx);
        }
    }
}

impl Render for DesignView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .key_context("DesignView")
            .bg(cx.theme().colors().editor_background)
            .child(self.render_body(cx))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use collections::HashSet;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use project::trusted_worktrees::{self, PathTrust};
    use workspace::Workspace;

    use super::*;

    const BOARD: &str = r#"(kicad_pcb
	(version 20241229)
	(generator "pcbnew")
	(generator_version "9.0")
	(general (thickness 1.6))
	(paper "A4")
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
	(net 0 "")
	(segment (start 10 10) (end 20 10) (width 0.2) (layer "F.Cu") (net 0) (uuid "00000000-0000-4000-8000-000000000001"))
)
"#;

    fn click_retry(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        let button = cx.debug_bounds("retry-engine").unwrap();
        cx.simulate_click(button.center(), Modifiers::default());
    }

    fn wait_until(
        view: &Entity<DesignView>,
        cx: &mut VisualTestContext,
        is_expected: impl Fn(&DesignView, &App) -> bool,
    ) {
        for _ in 0..500 {
            cx.run_until_parked();
            if view.read_with(cx, |view, cx| is_expected(view, cx)) {
                return;
            }
            // The engine is a real process, so the test clock cannot stand in.
            std::thread::sleep(Duration::from_millis(20));
        }
        view.read_with(cx, |view, cx| {
            let status = view
                .session
                .as_ref()
                .map(|session| session.read(cx).status().clone());
            panic!("the view stayed at {status:?}, error {:?}", view.error);
        });
    }

    fn has_opened(view: &DesignView, cx: &App) -> bool {
        view.document(cx).is_some()
            && view
                .session
                .as_ref()
                .is_some_and(|session| *session.read(cx).status() == EngineStatus::Ready)
    }

    #[gpui::test]
    async fn test_restarts_a_killed_engine(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let board = root.join("a.kicad_pcb");
        std::fs::write(&board, BOARD).unwrap();
        std::fs::write(root.join("a.kicad_pro"), "{}").unwrap();

        let file_system = fs::RealFs::new(None, cx.executor());
        let project = Project::test_with_worktree_trust(file_system, [root.as_path()], cx).await;
        let project_path = project.read_with(cx, |project, cx| {
            project.project_path_for_absolute_path(&board, cx).unwrap()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let view =
                cx.new(|cx| DesignView::new(project.clone(), board, project_path.clone(), cx));
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        view.read_with(cx, |view, _| {
            assert!(view.error.as_ref().unwrap().contains("restricted"));
            assert!(view.session.is_none());
        });

        cx.update(|_, cx| {
            let store = project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .unwrap()
                .update(cx, |trust, cx| {
                    let worktree = PathTrust::Worktree(project_path.worktree_id);
                    trust.trust(&store, HashSet::from_iter([worktree]), cx);
                });
        });
        click_retry(cx);
        wait_until(&view, cx, has_opened);

        let session = view.read_with(cx, |view, _| view.session.clone().unwrap());
        let process = session.read_with(cx, |session, _| session.process_id().unwrap());
        let killed = smol::process::Command::new("kill")
            .args(["-9", &process.to_string()])
            .status()
            .await
            .unwrap();
        assert!(killed.success());
        wait_until(&view, cx, |view, cx| {
            let session = view.session.as_ref().unwrap().read(cx);
            matches!(session.status(), EngineStatus::Failed(_))
        });

        click_retry(cx);
        wait_until(&view, cx, has_opened);
        let restarted = session.read_with(cx, |session, _| session.process_id().unwrap());
        assert_ne!(process, restarted);
    }
}
