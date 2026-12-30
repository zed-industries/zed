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

/// A simulator that keeps going while a person changes the design. The programs
/// are in Zee's `tooling` folder and speak JSON-RPC without MCP.
pub struct Program {
    name: &'static str,
    /// Names the executable, instead of the installed one.
    variable: &'static str,
    executable: &'static str,
    /// The folder with the program, in `tooling`.
    source: &'static str,
    /// Where copies of unsaved work are, in the data folder.
    recovery_folder: &'static str,
    document_kind: &'static str,
    empty_design: &'static str,
}

pub const CIRCUITS: Program = Program {
    name: "CircuitJS",
    variable: "ZEE_CIRCUITJS",
    executable: "zee-circuit",
    source: "circuitjs",
    recovery_folder: "circuit_recovery",
    document_kind: "circuit",
    // The settings that CircuitJS1 gives a new circuit: the time step, the
    // speed, the speed of the current, and the range of voltages.
    empty_design: "$ 1 0.000005 10.20027730826997 50 5 50 5e-11\n",
};

pub const MECHANISMS: Program = Program {
    name: "Rapier",
    variable: "ZEE_MECHANISM",
    executable: "zee-mechanism",
    source: "mechanism",
    recovery_folder: "mechanism_recovery",
    document_kind: "mechanism",
    empty_design: "{\n  \"version\": 1,\n  \"has_gravity\": true\n}\n",
};

pub const CONTROLLERS: Program = Program {
    name: "Zee Control",
    variable: "ZEE_STUDIES",
    executable: "zee-studies",
    source: "studies",
    recovery_folder: "control_recovery",
    document_kind: "control",
    empty_design: "{\n  \"version\": 1\n}\n",
};

pub const WINGS: Program = Program {
    name: "Zee Wing",
    variable: "ZEE_STUDIES",
    executable: "zee-studies",
    source: "studies",
    recovery_folder: "wing_recovery",
    document_kind: "wing",
    empty_design: "{\n  \"version\": 1\n}\n",
};

pub const PROPELLERS: Program = Program {
    name: "Zee Propeller",
    variable: "ZEE_STUDIES",
    executable: "zee-studies",
    source: "studies",
    recovery_folder: "propeller_recovery",
    document_kind: "propeller",
    empty_design: "{\n  \"version\": 1\n}\n",
};

pub const HEAT_ESTIMATES: Program = Program {
    name: "Zee Heat",
    variable: "ZEE_STUDIES",
    executable: "zee-studies",
    source: "studies",
    recovery_folder: "heat_recovery",
    document_kind: "heat",
    empty_design: "{\n  \"version\": 1\n}\n",
};

impl Program {
    /// Writes an empty design to a file, which must not exist.
    pub fn create_design(&self, file: &Path) -> Result<()> {
        use std::io::Write as _;
        std::fs::File::create_new(file)
            .and_then(|mut file| file.write_all(self.empty_design.as_bytes()))
            .with_context(|| format!("could not create {}", file.display()))
    }
}

/// A process of a simulator with its one open design.
pub struct Simulator {
    program: &'static Program,
    executable: PathBuf,
    design: PathBuf,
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

impl Simulator {
    pub fn new(
        program: &'static Program,
        executable: PathBuf,
        design: PathBuf,
        recovery_folder: PathBuf,
    ) -> Self {
        Self {
            program,
            executable,
            design,
            recovery_folder,
        }
    }

    /// Uses the executable named by the variable of the program, or else the
    /// installed one.
    pub fn locate(program: &'static Program, design: PathBuf) -> Self {
        let executable = match std::env::var_os(program.variable) {
            Some(executable) => executable.into(),
            None => paths::data_dir().join("engines").join(program.executable),
        };
        let recovery_folder = paths::data_dir().join(program.recovery_folder);
        Self::new(program, executable, design, recovery_folder)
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
        let name = self.design.file_name().unwrap_or_default();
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
                kind: self.program.document_kind.into(),
                item_count: state.parts,
                is_modified: state.is_modified,
                pages: Vec::new(),
            }],
            ..DesignState::default()
        }
    }
}

impl EngineAdapter for Simulator {
    fn name(&self) -> SharedString {
        self.program.name.into()
    }

    fn connect(&self, executor: &BackgroundExecutor) -> Result<Connection> {
        ensure!(
            self.executable.is_file(),
            "The simulator is not installed at {}. Build it with tooling/{}/build.",
            self.executable.display(),
            self.program.source
        );
        Connection::spawn(new_command(&self.executable), executor)
    }

    /// The commands are the parts that can be placed, by their classes. Some
    /// simulators have none.
    fn open<'a>(
        &'a self,
        connection: &'a Connection,
        _project: &'a Path,
    ) -> BoxFuture<'a, Result<OpenedProject>> {
        async move {
            let materials = paths::config_dir().join(engineering_materials::OWN_MATERIALS_FILE);
            let open = json!({
                "path": self.design,
                "recovery": self.recovery_folder,
                "materials": materials,
            });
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

    /// A simulation moves all the time, so its canvas asks for each frame itself.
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
