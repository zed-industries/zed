use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, ensure};
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{BackgroundExecutor, SharedString};
use serde::Deserialize;
use serde_json::{Value, json};
use util::command::new_command;

use crate::{
    CommandDefinition, Connection, DesignDocument, DesignState, EngineAdapter, OpenedProject,
    Recovery, SaveMode, SaveOutcome,
};

const EXECUTABLE_VARIABLE: &str = "ZEE_KELVIN";

/// Kelvin edits KiCad schematics and boards. See `tooling/kelvin` for the
/// pinned version and the patches that `--host` needs.
pub struct Kelvin {
    executable: PathBuf,
}

#[derive(Deserialize)]
struct ToolPage {
    tools: Vec<Tool>,
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tool {
    name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    input_schema: Value,
    #[serde(default)]
    annotations: ToolAnnotations,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ToolAnnotations {
    read_only_hint: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolReply {
    #[serde(default)]
    content: Vec<ToolContent>,
    #[serde(default)]
    is_error: bool,
}

#[derive(Deserialize)]
struct ToolContent {
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct Summary {
    revision: u64,
    undo: usize,
    redo: usize,
    documents: Vec<SummaryDocument>,
    #[serde(default)]
    sheets: Vec<SummarySheet>,
    #[serde(default)]
    load_errors: Vec<Value>,
}

#[derive(Deserialize)]
struct RecoveryState {
    recovery: Option<RecoverableWork>,
    disk_changes: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct RecoverableWork {
    files: Vec<String>,
}

#[derive(Deserialize)]
struct SaveReply {
    #[serde(default)]
    unfinished: Option<String>,
}

#[derive(Deserialize)]
struct NewProject {
    project: PathBuf,
}

#[derive(Deserialize)]
struct SummarySheet {
    document: String,
    page: String,
}

#[derive(Deserialize)]
struct SummaryDocument {
    document: String,
    kind: String,
    items: usize,
    modified: bool,
}

impl Kelvin {
    pub fn new(executable: PathBuf) -> Self {
        Self { executable }
    }

    /// Uses the executable named by `ZEE_KELVIN`, or else the installed one.
    pub fn locate() -> Self {
        Self::new(match std::env::var_os(EXECUTABLE_VARIABLE) {
            Some(executable) => executable.into(),
            None => paths::data_dir().join("engines").join("kelvin"),
        })
    }

    /// The file to open for a design: the project that a schematic or board
    /// belongs to, or the design itself when it has none. Sheets and boards of
    /// one project must share a session, because Kelvin locks the project.
    pub fn project_file(design: &Path) -> Result<PathBuf> {
        let own_project = design.with_extension("kicad_pro");
        if own_project.is_file() {
            return Ok(own_project);
        }
        let folder = design.parent().context("the design has no folder")?;
        let mut projects = Vec::new();
        for entry in std::fs::read_dir(folder)? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "kicad_pro")
            {
                projects.push(path);
            }
        }
        Ok(match projects.as_slice() {
            [project] => project.clone(),
            _ => design.to_path_buf(),
        })
    }

    /// Creates a project with an empty schematic and board, in a new folder of
    /// its name, and returns the project file.
    pub async fn create_project(
        &self,
        folder_and_name: &Path,
        executor: &BackgroundExecutor,
    ) -> Result<PathBuf> {
        let folder = folder_and_name.with_extension("");
        ensure!(!folder.exists(), "{} already exists.", folder.display());
        // Only this process may write outside a project, and it ends here.
        let connection = self.start(&["--level", "all"], executor)?;
        Self::handshake(&connection).await?;
        let created = self
            .run(
                &connection,
                "project_new",
                json!({ "path": folder, "create_folder": true }),
            )
            .await?;
        Ok(serde_json::from_value::<NewProject>(created)?.project)
    }

    fn start(&self, arguments: &[&str], executor: &BackgroundExecutor) -> Result<Connection> {
        ensure!(
            self.executable.is_file(),
            "Kelvin is not installed at {}. Build it with tooling/kelvin/build.",
            self.executable.display()
        );
        let mut command = new_command(&self.executable);
        command.args(["mcp", "--full-tools", "--host"]);
        command.args(arguments);
        Connection::spawn(command, executor)
    }

    async fn handshake(connection: &Connection) -> Result<()> {
        connection
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "zee", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .await?;
        connection.notify("notifications/initialized", json!({}))
    }

    async fn commands(connection: &Connection) -> Result<Vec<CommandDefinition>> {
        let mut commands = Vec::new();
        let mut cursor = None;
        loop {
            let mut params = json!({ "_meta": { "dev.trykelvin/tools": { "limit": 500 } } });
            if let Some(cursor) = &cursor {
                params["cursor"] = json!(cursor);
            }
            let reply = connection.request("tools/list", params).await?;
            let page: ToolPage = serde_json::from_str(reply.get())?;
            commands.extend(page.tools.into_iter().map(|tool| CommandDefinition {
                name: tool.name.into(),
                title: tool.title.into(),
                description: tool.description.into(),
                arguments: tool.input_schema,
                read_only: tool.annotations.read_only_hint,
            }));
            ensure!(
                page.next_cursor.is_none() || page.next_cursor != cursor,
                "Kelvin repeated a page of its commands"
            );
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(commands);
            }
        }
    }
}

impl EngineAdapter for Kelvin {
    fn name(&self) -> SharedString {
        "Kelvin".into()
    }

    fn connect(&self, executor: &BackgroundExecutor) -> Result<Connection> {
        self.start(&[], executor)
    }

    fn open<'a>(
        &'a self,
        connection: &'a Connection,
        project: &'a Path,
    ) -> BoxFuture<'a, Result<OpenedProject>> {
        async move {
            Self::handshake(connection).await?;
            self.run(connection, "open", json!({ "path": project }))
                .await?;
            Ok(OpenedProject {
                commands: Self::commands(connection).await?,
                state: self.state(connection).await?,
            })
        }
        .boxed()
    }

    fn state<'a>(&'a self, connection: &'a Connection) -> BoxFuture<'a, Result<DesignState>> {
        async move {
            let summary = self.run(connection, "summary", json!({})).await?;
            let summary: Summary = serde_json::from_value(summary)?;
            let recovery = self.run(connection, "recovery_state", json!({})).await?;
            let recovery: RecoveryState = serde_json::from_value(recovery)?;
            Ok(DesignState {
                changed_on_disk: recovery
                    .disk_changes
                    .iter()
                    .map(|file| {
                        let name = file.file_name().unwrap_or(file.as_os_str());
                        SharedString::new(name.to_string_lossy())
                    })
                    .collect(),
                recoverable: recovery
                    .recovery
                    .into_iter()
                    .flat_map(|work| work.files)
                    .map(Into::into)
                    .collect(),
                revision: summary.revision,
                undo_depth: summary.undo,
                redo_depth: summary.redo,
                documents: summary
                    .documents
                    .into_iter()
                    .map(|document| DesignDocument {
                        pages: summary
                            .sheets
                            .iter()
                            .filter(|sheet| sheet.document == document.document)
                            .map(|sheet| sheet.page.clone().into())
                            .collect(),
                        path: document.document.into(),
                        kind: document.kind.into(),
                        item_count: document.items,
                        is_modified: document.modified,
                    })
                    .collect(),
                problems: summary
                    .load_errors
                    .into_iter()
                    .map(|problem| match problem {
                        Value::String(problem) => problem.into(),
                        problem => problem.to_string().into(),
                    })
                    .collect(),
            })
        }
        .boxed()
    }

    fn reopen<'a>(
        &'a self,
        connection: &'a Connection,
        project: &'a Path,
        discard_changes: bool,
    ) -> BoxFuture<'a, Result<()>> {
        async move {
            let arguments = json!({ "path": project, "discard": discard_changes });
            self.run(connection, "open", arguments).await?;
            Ok(())
        }
        .boxed()
    }

    fn save<'a>(
        &'a self,
        connection: &'a Connection,
        mode: SaveMode,
    ) -> BoxFuture<'a, Result<SaveOutcome>> {
        async move {
            let command = match mode {
                SaveMode::Checked => "save",
                SaveMode::Unfinished => "save_unfinished",
            };
            let reply = self.run(connection, command, json!({})).await?;
            let reply: SaveReply = serde_json::from_value(reply)?;
            Ok(SaveOutcome {
                unfinished: reply
                    .unfinished
                    .as_deref()
                    .map(unfinished_checks)
                    .unwrap_or_default(),
            })
        }
        .boxed()
    }

    fn recover<'a>(
        &'a self,
        connection: &'a Connection,
        recovery: Recovery,
    ) -> BoxFuture<'a, Result<()>> {
        async move {
            let command = match recovery {
                Recovery::Restore => "recovery_load",
                Recovery::Discard => "recovery_discard",
            };
            self.run(connection, command, json!({})).await?;
            Ok(())
        }
        .boxed()
    }

    fn run_raw(
        &self,
        connection: &Connection,
        command: &str,
        arguments: Value,
    ) -> BoxFuture<'static, Result<String>> {
        let reply = connection.request(
            "tools/call",
            json!({ "name": command, "arguments": arguments }),
        );
        async move {
            let reply: ToolReply = serde_json::from_str(reply.await?.get())?;
            let text = reply
                .content
                .into_iter()
                .next()
                .map(|content| content.text)
                .unwrap_or_default();
            if reply.is_error {
                return Err(anyhow!(text));
            }
            Ok(text)
        }
        .boxed()
    }
}

/// Kelvin explains a refused save to an agent at length. The quoted parts
/// name the checks with new errors, such as `"clearance: 3 more"`.
fn unfinished_checks(refusal: &str) -> Vec<SharedString> {
    let checks: Vec<_> = refusal
        .split('"')
        .skip(1)
        .step_by(2)
        .map(|check| SharedString::from(check.replace('_', " ")))
        .collect();
    if checks.is_empty() {
        vec!["The design rule checks did not pass".into()]
    } else {
        checks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_designs_of_one_folder_share_their_project() {
        let folder = tempfile::tempdir().unwrap();
        let path = |name: &str| folder.path().join(name);
        assert_eq!(
            Kelvin::project_file(&path("board.kicad_pcb")).unwrap(),
            path("board.kicad_pcb")
        );
        std::fs::write(path("main.kicad_pro"), "{}").unwrap();
        for design in ["main.kicad_sch", "main.kicad_pcb", "power.kicad_sch"] {
            assert_eq!(
                Kelvin::project_file(&path(design)).unwrap(),
                path("main.kicad_pro")
            );
        }
        std::fs::write(path("other.kicad_pro"), "{}").unwrap();
        assert_eq!(
            Kelvin::project_file(&path("power.kicad_sch")).unwrap(),
            path("power.kicad_sch")
        );
        assert_eq!(
            Kelvin::project_file(&path("other.kicad_pcb")).unwrap(),
            path("other.kicad_pro")
        );
    }
}
