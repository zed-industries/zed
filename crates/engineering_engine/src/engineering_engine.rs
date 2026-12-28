//! Engineering tools that run as separate processes behind one interface.

mod connection;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
pub mod kelvin;
mod session;

use std::path::Path;

use anyhow::Result;
use futures::future::BoxFuture;
use gpui::{BackgroundExecutor, SharedString};
use serde_json::Value;

pub use connection::Connection;
pub use session::{EngineSession, EngineStatus, SessionEvent};

/// Connects one engine to the shared interface.
pub trait EngineAdapter: Send + Sync + 'static {
    fn name(&self) -> SharedString;

    fn connect(&self, executor: &BackgroundExecutor) -> Result<Connection>;

    /// Prepares a fresh connection and opens the project in it.
    fn open<'a>(
        &'a self,
        connection: &'a Connection,
        project: &'a Path,
    ) -> BoxFuture<'a, Result<OpenedProject>>;

    fn state<'a>(&'a self, connection: &'a Connection) -> BoxFuture<'a, Result<DesignState>>;

    fn run(
        &self,
        connection: &Connection,
        command: &str,
        arguments: Value,
    ) -> BoxFuture<'static, Result<Value>>;
}

pub struct OpenedProject {
    pub commands: Vec<CommandDefinition>,
    pub state: DesignState,
}

/// One entry of an engine's catalogue.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandDefinition {
    pub name: SharedString,
    pub title: SharedString,
    pub description: SharedString,
    pub arguments: Value,
    pub read_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesignState {
    pub revision: u64,
    pub undo_depth: usize,
    pub redo_depth: usize,
    pub documents: Vec<DesignDocument>,
    /// Files that the engine could not read completely.
    pub problems: Vec<SharedString>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DesignDocument {
    /// The path of the file, relative to the project folder.
    pub path: SharedString,
    pub kind: SharedString,
    pub item_count: usize,
    pub is_modified: bool,
}
