use std::{path::Path, sync::Arc};

use anyhow::{Result, anyhow};
use collections::HashMap;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, Global, SharedString, Task,
    WeakEntity,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{CommandDefinition, Connection, DesignState, EngineAdapter};

/// One engine process with one open project. Every view of the project, and
/// every agent that works on it, shares this session.
pub struct EngineSession {
    adapter: Arc<dyn EngineAdapter>,
    project: Arc<Path>,
    status: EngineStatus,
    connection: Option<Arc<Connection>>,
    commands: Arc<[CommandDefinition]>,
    state: DesignState,
    _lifecycle: Task<()>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EngineStatus {
    Starting,
    Ready,
    Failed(SharedString),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionEvent {
    StatusChanged,
    DesignChanged,
}

impl EventEmitter<SessionEvent> for EngineSession {}

#[derive(Default)]
struct OpenSessions(HashMap<Arc<Path>, WeakEntity<EngineSession>>);

impl Global for OpenSessions {}

impl EngineSession {
    /// Returns the session that already has this project open, or starts one.
    pub fn for_project(
        adapter: Arc<dyn EngineAdapter>,
        project: Arc<Path>,
        cx: &mut App,
    ) -> Entity<Self> {
        let open = cx
            .default_global::<OpenSessions>()
            .0
            .get(&project)
            .and_then(|session| session.upgrade());
        if let Some(session) = open {
            return session;
        }
        let session = cx.new(|cx| Self::new(adapter, project.clone(), cx));
        let sessions = &mut cx.default_global::<OpenSessions>().0;
        sessions.retain(|_, session| session.upgrade().is_some());
        sessions.insert(project, session.downgrade());
        session
    }

    pub fn new(
        adapter: Arc<dyn EngineAdapter>,
        project: Arc<Path>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            adapter,
            project,
            status: EngineStatus::Starting,
            connection: None,
            commands: Arc::default(),
            state: DesignState::default(),
            _lifecycle: Task::ready(()),
        };
        this.start(cx);
        this
    }

    pub fn engine_name(&self) -> SharedString {
        self.adapter.name()
    }

    pub fn project(&self) -> &Arc<Path> {
        &self.project
    }

    pub fn status(&self) -> &EngineStatus {
        &self.status
    }

    pub fn commands(&self) -> &Arc<[CommandDefinition]> {
        &self.commands
    }

    pub fn state(&self) -> &DesignState {
        &self.state
    }

    pub fn process_id(&self) -> Option<u32> {
        self.connection.as_ref()?.process_id()
    }

    /// Starts a new engine process and opens the project from disk again.
    pub fn restart(&mut self, cx: &mut Context<Self>) {
        self.start(cx);
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.connection = None;
        self.set_status(EngineStatus::Starting, cx);
        let adapter = self.adapter.clone();
        let project = self.project.clone();
        self._lifecycle = cx.spawn(async move |this, cx| {
            if let Err(error) = Self::run_engine(&this, adapter, project, cx).await {
                log::error!("engine failed: {error:#}");
                if let Err(error) = this.update(cx, |this, cx| {
                    this.connection = None;
                    this.set_status(EngineStatus::Failed(format!("{error:#}").into()), cx);
                }) {
                    log::debug!("the session closed before its engine failed: {error}");
                }
            }
        });
    }

    async fn run_engine(
        this: &WeakEntity<Self>,
        adapter: Arc<dyn EngineAdapter>,
        project: Arc<Path>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let executor = cx.background_executor().clone();
        let (connection, opened) = cx
            .background_spawn(async move {
                let connection = Arc::new(adapter.connect(&executor)?);
                let opened = adapter.open(&connection, &project).await?;
                anyhow::Ok((connection, opened))
            })
            .await?;
        let stopped = connection.stopped();
        this.update(cx, |this, cx| {
            this.connection = Some(connection);
            this.commands = opened.commands.into();
            this.state = opened.state;
            this.set_status(EngineStatus::Ready, cx);
            cx.emit(SessionEvent::DesignChanged);
        })?;
        match stopped {
            Some(stopped) => Err(anyhow!(
                stopped
                    .await
                    .unwrap_or_else(|_| "the engine stopped".to_owned())
            )),
            None => Ok(()),
        }
    }

    fn set_status(&mut self, status: EngineStatus, cx: &mut Context<Self>) {
        self.status = status;
        cx.emit(SessionEvent::StatusChanged);
        cx.notify();
    }

    fn connection(&self) -> Result<Arc<Connection>> {
        self.connection
            .clone()
            .ok_or_else(|| anyhow!("{} is not running", self.adapter.name()))
    }

    /// Reads from the design without changing it.
    pub fn query(
        &self,
        command: &str,
        arguments: Value,
        cx: &mut Context<Self>,
    ) -> Task<Result<Value>> {
        match self.connection() {
            Ok(connection) => {
                cx.background_spawn(self.adapter.run(&connection, command, arguments))
            }
            Err(error) => Task::ready(Err(error)),
        }
    }

    /// Like [`Self::query`], for replies that are too large to go through
    /// [`Value`].
    pub fn query_as<T: DeserializeOwned + Send + 'static>(
        &self,
        command: &str,
        arguments: Value,
        cx: &mut Context<Self>,
    ) -> Task<Result<T>> {
        match self.connection() {
            Ok(connection) => {
                let reply = self.adapter.run_raw(&connection, command, arguments);
                cx.background_spawn(async move { Ok(serde_json::from_str(&reply.await?)?) })
            }
            Err(error) => Task::ready(Err(error)),
        }
    }

    /// Runs a command that can change the design, then refreshes the state.
    pub fn run(
        &self,
        command: &str,
        arguments: Value,
        cx: &mut Context<Self>,
    ) -> Task<Result<Value>> {
        let connection = match self.connection() {
            Ok(connection) => connection,
            Err(error) => return Task::ready(Err(error)),
        };
        let adapter = self.adapter.clone();
        let reply = adapter.run(&connection, command, arguments);
        cx.spawn(async move |this, cx| {
            let (reply, state) = cx
                .background_spawn({
                    let connection = connection.clone();
                    async move {
                        let reply = reply.await;
                        (reply, adapter.state(&connection).await)
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                let is_current = this
                    .connection
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &connection));
                match state {
                    Ok(state) if is_current && state != this.state => {
                        this.state = state;
                        cx.emit(SessionEvent::DesignChanged);
                        cx.notify();
                    }
                    Ok(_) => {}
                    Err(error) => log::error!("could not read the design state: {error:#}"),
                }
            })?;
            reply
        })
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Entity, TestAppContext};
    use serde_json::json;

    use super::*;
    use crate::fake::FakeEngine;

    fn session(engine: &FakeEngine, cx: &mut TestAppContext) -> Entity<EngineSession> {
        let adapter = Arc::new(engine.clone());
        cx.new(|cx| EngineSession::new(adapter, Path::new("/project/a.kicad_pro").into(), cx))
    }

    #[gpui::test]
    async fn test_runs_commands_and_tracks_state(cx: &mut TestAppContext) {
        let engine = FakeEngine::default();
        let session = session(&engine, cx);
        session.read_with(cx, |session, _| {
            assert_eq!(session.status(), &EngineStatus::Starting)
        });
        cx.run_until_parked();
        session.read_with(cx, |session, _| {
            assert_eq!(session.status(), &EngineStatus::Ready);
            assert_eq!(session.state().revision, 0);
            assert_eq!(session.commands().len(), 1);
        });

        let edit = session.update(cx, |session, cx| session.run("edit", json!({}), cx));
        assert_eq!(edit.await.unwrap(), json!({ "revision": 1 }));
        session.read_with(cx, |session, _| assert_eq!(session.state().revision, 1));

        let refused = session.update(cx, |session, cx| session.run("unknown", json!({}), cx));
        assert!(refused.await.unwrap_err().to_string().contains("unknown"));
    }

    #[gpui::test]
    async fn test_views_of_one_project_share_a_session(cx: &mut TestAppContext) {
        let engine = FakeEngine::default();
        let open = |project: &str, cx: &mut App| {
            EngineSession::for_project(Arc::new(engine.clone()), Path::new(project).into(), cx)
        };
        let (first, second, other) =
            cx.update(|cx| (open("/a", cx), open("/a", cx), open("/b", cx)));
        assert_eq!(first, second);
        assert_ne!(first, other);

        let closed = first.entity_id();
        drop((first, second));
        cx.run_until_parked();
        let reopened = cx.update(|cx| open("/a", cx));
        assert_ne!(reopened.entity_id(), closed);
    }

    #[gpui::test]
    async fn test_reports_a_stopped_engine_and_restarts(cx: &mut TestAppContext) {
        let engine = FakeEngine::default();
        let session = session(&engine, cx);
        cx.run_until_parked();

        engine.stop();
        cx.run_until_parked();
        session.read_with(cx, |session, _| {
            assert!(matches!(session.status(), EngineStatus::Failed(_)))
        });
        let refused = session.update(cx, |session, cx| session.run("edit", json!({}), cx));
        assert!(refused.await.is_err());

        session.update(cx, |session, cx| session.restart(cx));
        cx.run_until_parked();
        session.read_with(cx, |session, _| {
            assert_eq!(session.status(), &EngineStatus::Ready)
        });
        let edit = session.update(cx, |session, cx| session.run("edit", json!({}), cx));
        assert!(edit.await.is_ok());
    }
}
