//! Engineering tools that run as separate processes behind one interface.

mod connection;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
pub mod kelvin;
mod session;

use std::path::Path;

use anyhow::Result;
use futures::{FutureExt as _, future::BoxFuture};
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

    /// Runs a command and returns its reply as the engine wrote it. Large
    /// replies are parsed straight into their own type from this.
    fn run_raw(
        &self,
        connection: &Connection,
        command: &str,
        arguments: Value,
    ) -> BoxFuture<'static, Result<String>>;

    fn run(
        &self,
        connection: &Connection,
        command: &str,
        arguments: Value,
    ) -> BoxFuture<'static, Result<Value>> {
        let reply = self.run_raw(connection, command, arguments);
        async move {
            let reply = reply.await?;
            Ok(serde_json::from_str(&reply).unwrap_or(Value::String(reply)))
        }
        .boxed()
    }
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
    /// The pages that show this file. A schematic can use one file for
    /// several sheets.
    pub pages: Vec<SharedString>,
}
