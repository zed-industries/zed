use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{BackgroundExecutor, SharedString};
use serde::Deserialize;
use serde_json::{Value, json};
use util::command::new_command;

use crate::{
    CommandDefinition, Connection, DesignDocument, DesignState, EngineAdapter, OpenedProject,
    Recovery, SaveMode, SaveOutcome,
};

const EXECUTABLE_VARIABLE: &str = "ZEE_CIRCUITJS";
/// The settings that CircuitJS1 gives a new circuit: the time step, the speed,
/// the speed of the current, and the range of voltages.
const EMPTY_CIRCUIT: &str = "$ 1 0.000005 10.20027730826997 50 5 50 5e-11\n";

/// CircuitJS simulates circuits while a person changes them. See
/// `tooling/circuitjs` for the program, which speaks JSON-RPC without MCP.
pub struct CircuitJs {
    executable: PathBuf,
    /// The one circuit of a process.
    circuit: PathBuf,
    /// Holds copies of unsaved work.
    recovery_folder: PathBuf,
}

#[derive(Deserialize)]
struct State {
    revision: u64,
    undo: usize,
    redo: usize,
    is_modified: bool,
    parts: usize,
    is_changed_on_disk: bool,
    has_recovery: bool,
}

#[derive(Deserialize)]
struct CatalogueEntry {
    class: SharedString,
    name: SharedString,
    group: SharedString,
}

impl CircuitJs {
    pub fn new(executable: PathBuf, circuit: PathBuf, recovery_folder: PathBuf) -> Self {
        Self {
            executable,
            circuit,
            recovery_folder,
        }
    }

    /// Uses the executable named by `ZEE_CIRCUITJS`, or else the installed one.
    pub fn locate(circuit: PathBuf) -> Self {
        let executable = match std::env::var_os(EXECUTABLE_VARIABLE) {
            Some(executable) => executable.into(),
            None => paths::data_dir().join("engines").join("zee-circuit"),
        };
        let recovery_folder = paths::data_dir().join("circuit_recovery");
        Self::new(executable, circuit, recovery_folder)
    }

    /// Writes an empty circuit to a file, which must not exist.
    pub fn create_design(file: &Path) -> Result<()> {
        use std::io::Write as _;
        std::fs::File::create_new(file)
            .and_then(|mut file| file.write_all(EMPTY_CIRCUIT.as_bytes()))
            .with_context(|| format!("could not create {}", file.display()))
    }

    async fn ask<T: for<'a> Deserialize<'a>>(
        connection: &Connection,
        method: &str,
        parameters: Value,
    ) -> Result<T> {
        let reply = connection.request(method, parameters).await?;
        Ok(serde_json::from_str(reply.get())?)
    }

    fn file_name(&self) -> SharedString {
        let name = self.circuit.file_name().unwrap_or_default();
        SharedString::new(name.to_string_lossy())
    }

    fn design_state(&self, state: State) -> DesignState {
        let named = |is_named: bool| is_named.then(|| self.file_name()).into_iter().collect();
        DesignState {
            revision: state.revision,
            undo_depth: state.undo,
            redo_depth: state.redo,
            changed_on_disk: named(state.is_changed_on_disk),
            recoverable: named(state.has_recovery),
            documents: vec![DesignDocument {
                path: self.file_name(),
                kind: "circuit".into(),
                item_count: state.parts,
                is_modified: state.is_modified,
                pages: Vec::new(),
            }],
            ..DesignState::default()
        }
    }
}

impl EngineAdapter for CircuitJs {
    fn name(&self) -> SharedString {
        "CircuitJS".into()
    }

    fn connect(&self, executor: &BackgroundExecutor) -> Result<Connection> {
        ensure!(
            self.executable.is_file(),
            "The circuit simulator is not installed at {}. Build it with tooling/circuitjs/build.",
            self.executable.display()
        );
        Connection::spawn(new_command(&self.executable), executor)
    }

    /// The commands are the parts that can be placed, by their classes.
    fn open<'a>(
        &'a self,
        connection: &'a Connection,
        _project: &'a Path,
    ) -> BoxFuture<'a, Result<OpenedProject>> {
        async move {
            let open = json!({ "path": self.circuit, "recovery": self.recovery_folder });
            let state = Self::ask(connection, "open", open).await?;
            let entries: Vec<CatalogueEntry> =
                Self::ask(connection, "catalogue", json!({})).await?;
            Ok(OpenedProject {
                commands: entries
                    .into_iter()
                    .map(|entry| CommandDefinition {
                        name: entry.class,
                        title: entry.name,
                        description: SharedString::default(),
                        group: entry.group,
                        arguments: Value::Null,
                        read_only: false,
                    })
                    .collect(),
                state: self.design_state(state),
            })
        }
        .boxed()
    }

    fn state<'a>(&'a self, connection: &'a Connection) -> BoxFuture<'a, Result<DesignState>> {
        async move {
            let state = Self::ask(connection, "state", json!({})).await?;
            Ok(self.design_state(state))
        }
        .boxed()
    }

    fn reopen<'a>(
        &'a self,
        connection: &'a Connection,
        _project: &'a Path,
        discard_changes: bool,
    ) -> BoxFuture<'a, Result<()>> {
        async move {
            let discard = json!({ "is_on": discard_changes });
            connection.request("reopen", discard).await?;
            Ok(())
        }
        .boxed()
    }

    fn save<'a>(
        &'a self,
        connection: &'a Connection,
        _mode: SaveMode,
    ) -> BoxFuture<'a, Result<SaveOutcome>> {
        async move {
            connection.request("save", json!({})).await?;
            Ok(SaveOutcome::default())
        }
        .boxed()
    }

    fn recover<'a>(
        &'a self,
        connection: &'a Connection,
        recovery: Recovery,
    ) -> BoxFuture<'a, Result<()>> {
        async move {
            let restore = json!({ "is_on": recovery == Recovery::Restore });
            connection.request("recover", restore).await?;
            Ok(())
        }
        .boxed()
    }

    /// A circuit moves all the time, so its canvas asks for each frame itself.
    fn scene<'a>(
        &'a self,
        _connection: &'a Connection,
        _arguments: Value,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        async { Ok(Vec::new()) }.boxed()
    }

    fn run_raw(
        &self,
        connection: &Connection,
        command: &str,
        arguments: Value,
    ) -> BoxFuture<'static, Result<String>> {
        let reply = connection.request(command, arguments);
        async move { Ok(reply.await?.get().to_owned()) }.boxed()
    }
}
