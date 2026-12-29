//! Engineering tools that run as separate processes behind one interface.

mod connection;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
pub mod kelvin;
mod mcp;
mod session;
pub mod simulator;
pub mod solidcraft;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{BackgroundExecutor, SharedString};
use serde_json::Value;

pub use connection::Connection;
pub use session::{EngineSession, EngineStatus, SessionEvent};

/// Connects one engine to the shared interface.
///
/// The commands `undo` and `redo` take no arguments and work with every engine.
/// What an engine lacks keeps its default here, and the interface leaves out the
/// controls for it.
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

    /// Reads the project from disk again. Refuses while there are unsaved
    /// changes, unless they are to be discarded.
    fn reopen<'a>(
        &'a self,
        connection: &'a Connection,
        project: &'a Path,
        discard_changes: bool,
    ) -> BoxFuture<'a, Result<()>>;

    /// Writes all changed files of the project. Never writes over a file that
    /// something else changed.
    fn save<'a>(
        &'a self,
        connection: &'a Connection,
        mode: SaveMode,
    ) -> BoxFuture<'a, Result<SaveOutcome>>;

    /// Loads the unsaved work that an earlier session left, or drops it.
    fn recover<'a>(
        &'a self,
        connection: &'a Connection,
        recovery: Recovery,
    ) -> BoxFuture<'a, Result<()>>;

    /// What a canvas draws, in a format that the canvas of this engine reads.
    /// It is empty when there is nothing to draw.
    fn scene<'a>(
        &'a self,
        connection: &'a Connection,
        arguments: Value,
    ) -> BoxFuture<'a, Result<Vec<u8>>>;

    /// The scene as it would be after a command, which is not kept.
    fn preview<'a>(
        &'a self,
        _connection: &'a Connection,
        _command: &'a str,
        _arguments: Value,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        let name = self.name();
        async move { bail!("{name} has no previews") }.boxed()
    }

    /// Whether the engine can look for mistakes in a design.
    fn can_check(&self) -> bool {
        false
    }

    /// Looks for mistakes in a file of the design and in what belongs to it.
    fn check<'a>(
        &'a self,
        _connection: &'a Connection,
        _document: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Problem>>> {
        let name = self.name();
        async move { bail!("{name} cannot check designs") }.boxed()
    }

    /// The scene after each step of the history, from an empty design to all
    /// steps. The design stays as it is.
    fn history_scenes<'a>(
        &'a self,
        _connection: &'a Connection,
    ) -> BoxFuture<'a, Result<Vec<Vec<u8>>>> {
        let name = self.name();
        async move { bail!("{name} has no history to play") }.boxed()
    }

    /// Keeps only the first steps of the history active.
    fn roll_history<'a>(
        &'a self,
        _connection: &'a Connection,
        _position: usize,
    ) -> BoxFuture<'a, Result<()>> {
        let name = self.name();
        async move { bail!("{name} has no history to roll back") }.boxed()
    }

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

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SaveMode {
    /// Refuses to save when the checks of the engine find new errors.
    Checked,
    /// Saves work that a person has not finished, and reports the errors.
    Unfinished,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SaveOutcome {
    /// What a checked save would have refused, in short.
    pub unfinished: Vec<SharedString>,
    /// The new file that has the design now, if it could not go into its own.
    pub saved_as: Option<PathBuf>,
}

/// A mistake that an engine found in a design.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub is_error: bool,
    pub text: SharedString,
    pub items: Vec<ProblemItem>,
    /// The file with the problem, as the design names it.
    pub document: Option<SharedString>,
    /// In millimetres.
    pub position: Option<[f32; 2]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProblemItem {
    pub id: SharedString,
    pub text: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Recovery {
    Restore,
    Discard,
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
    /// The toolbar group of the engine, or nothing when it names none.
    pub group: SharedString,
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
    /// Files that something else changed after the engine read them.
    pub changed_on_disk: Vec<SharedString>,
    /// Files with unsaved work that an earlier session left.
    pub recoverable: Vec<SharedString>,
    /// Commands that cannot run now, each with the reason. Engines that do not
    /// tell leave this empty.
    pub unavailable: BTreeMap<SharedString, SharedString>,
    /// The steps that built the design, for engines that keep them.
    pub history: Option<History>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct History {
    pub steps: Vec<HistoryStep>,
    /// How many steps are active. Those after them are rolled back.
    pub position: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryStep {
    pub id: SharedString,
    pub name: SharedString,
    pub kind: SharedString,
    pub is_suppressed: bool,
    pub problem: Option<SharedString>,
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

/// Copies a file, and fails if something has the name already.
pub fn copy_new(from: &Path, to: &Path) -> Result<()> {
    let mut source = std::fs::File::open(from)?;
    std::fs::File::create_new(to)
        .and_then(|mut target| std::io::copy(&mut source, &mut target))
        .with_context(|| format!("could not create {}", to.display()))?;
    Ok(())
}
