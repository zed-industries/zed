use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{BackgroundExecutor, SharedString};
use serde::Deserialize;
use serde_json::{Value, json};
use util::command::{Command, new_command};

use crate::{
    CommandDefinition, Connection, DesignDocument, DesignState, EngineAdapter, OpenedProject,
    Problem, ProblemItem, Recovery, SaveMode, SaveOutcome, mcp,
};

const EXECUTABLE_VARIABLE: &str = "ZEE_KELVIN";
/// Names the folder of KiCad's settings, which has one folder per version.
const SETTINGS_VARIABLE: &str = "KICAD_CONFIG_HOME";
const SETTINGS_VERSION: &str = "10.0";
/// Names the folder with what KiCad's plugin manager installed.
const PACKAGES_VARIABLE: &str = "KICAD10_3RD_PARTY";
const BOARD_UNITS_PER_MM: f64 = 1_000_000.;
const SHEET_UNITS_PER_MM: f64 = 10_000.;

/// Kelvin edits KiCad schematics and boards. See `tooling/kelvin` for the
/// pinned version and the patches that `--host` needs.
pub struct Kelvin {
    executable: PathBuf,
    settings: Option<Settings>,
}

/// Where KiCad keeps its settings, and where Kelvin gets its own copy.
struct Settings {
    kicad: PathBuf,
    copy: PathBuf,
    packages: Option<PathBuf>,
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
    path: String,
}

/// A manufacturer whose limits a board is checked against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BoardHouse {
    Jlcpcb,
    PcbWay,
    OshPark,
}

impl BoardHouse {
    pub const ALL: [Self; 3] = [Self::Jlcpcb, Self::PcbWay, Self::OshPark];

    pub fn name(self) -> &'static str {
        match self {
            Self::Jlcpcb => "JLCPCB",
            Self::PcbWay => "PCBWay",
            Self::OshPark => "OSH Park",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Jlcpcb => "jlcpcb",
            Self::PcbWay => "pcbway",
            Self::OshPark => "oshpark",
        }
    }
}

const PART_FIELDS: &str =
    "Reference,Value,Footprint,Description,Manufacturer,MPN,LCSC,${QUANTITY},${DNP}";

/// Parts of a schematic that are the same.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListedPart {
    pub count: usize,
    pub references: String,
    pub value: String,
    pub footprint: String,
    pub description: String,
    pub manufacturer: String,
    pub part_number: String,
    /// The number at the supplier LCSC.
    pub supplier_number: String,
    pub is_left_out: bool,
}

impl ListedPart {
    fn read(line: &str) -> Result<Self> {
        let fields: Vec<_> = line.split('\t').map(|field| field.trim()).collect();
        let [
            references,
            value,
            footprint,
            description,
            manufacturer,
            part_number,
            supplier_number,
            count,
            left_out,
        ] = fields[..]
        else {
            anyhow::bail!("Kelvin listed a part in an unknown form: {line}");
        };
        Ok(Self {
            count: count.parse().context("a part has no count")?,
            references: references.into(),
            value: value.into(),
            footprint: footprint.into(),
            description: description.into(),
            manufacturer: manufacturer.into(),
            part_number: part_number.into(),
            supplier_number: supplier_number.into(),
            is_left_out: !left_out.is_empty(),
        })
    }
}

/// What the checks of a board house found while its files were written.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct FabricationReport {
    pub checks: Vec<FabricationCheck>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FabricationCheck {
    pub title: SharedString,
    pub detail: SharedString,
    pub level: CheckLevel,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CheckLevel {
    Pass,
    Info,
    Warn,
    #[serde(alias = "FAIL")]
    Fail,
}

/// The exit code of a run that wrote all files and found faults.
const FOUND_FAULTS: i32 = 5;

/// The reply to `erc_markers` and `drc_markers`.
#[derive(Deserialize)]
struct Markers {
    pages: Vec<MarkerPage>,
}

#[derive(Deserialize)]
struct MarkerPage {
    markers: Vec<Marker>,
}

#[derive(Deserialize)]
struct Marker {
    /// The check, the position in file units, the items, and on a schematic
    /// the paths of the sheets, all separated by bars.
    key: String,
    severity: String,
    text: String,
    items: Vec<MarkerItem>,
}

#[derive(Deserialize)]
struct MarkerItem {
    id: String,
    text: String,
}

/// The place of the sheet's path in the key of a schematic marker.
const MARKER_SHEET: usize = 5;

impl Marker {
    fn into_problem(self, units_per_mm: f64, document: Option<SharedString>) -> Problem {
        let mut position = self
            .key
            .split('|')
            .skip(1)
            .map(|part| part.parse::<f64>().ok());
        let mut side = || Some((position.next()?? / units_per_mm) as f32);
        let position = side().zip(side()).map(|(x, y)| [x, y]);
        let text = match self.text.split_once(": ") {
            Some((severity, text)) if severity.eq_ignore_ascii_case(&self.severity) => text,
            _ => &self.text,
        };
        Problem {
            is_error: self.severity == "error",
            text: SharedString::new(text),
            items: self
                .items
                .into_iter()
                .map(|item| ProblemItem {
                    id: item.id.into(),
                    text: item.text.into(),
                })
                .collect(),
            document,
            position,
        }
    }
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
        Self {
            executable,
            settings: None,
        }
    }

    /// Uses the executable named by `ZEE_KELVIN`, or else the installed one.
    pub fn locate() -> Self {
        let engines = paths::data_dir().join("engines");
        let kelvin = Self::new(match std::env::var_os(EXECUTABLE_VARIABLE) {
            Some(executable) => executable.into(),
            None => engines.join("kelvin"),
        });
        // Tests must not depend on the libraries that a person has installed.
        if cfg!(any(test, feature = "test-support")) {
            return kelvin;
        }
        Self {
            settings: Some(Settings {
                kicad: paths::home_dir().join("Library/Preferences/kicad"),
                copy: engines.join("kelvin-settings"),
                packages: Some(
                    paths::home_dir()
                        .join("Documents/KiCad")
                        .join(SETTINGS_VERSION)
                        .join("3rdparty"),
                )
                .filter(|packages| packages.is_dir()),
            }),
            ..kelvin
        }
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
        mcp::handshake(&connection).await?;
        let created = self
            .run(
                &connection,
                "project_new",
                json!({ "path": folder, "create_folder": true }),
            )
            .await?;
        Ok(serde_json::from_value::<NewProject>(created)?.project)
    }

    /// The parts of a saved schematic, with the same parts on one line.
    pub async fn list_parts(&self, schematic: &Path) -> Result<Vec<ListedPart>> {
        ensure!(
            schematic.is_file(),
            "There is no schematic at {}, so its parts can't be listed.",
            schematic.display()
        );
        let folder = tempfile::tempdir()?;
        let list = folder.path().join("parts.tsv");
        let mut command = self.command()?;
        command.args(["sch", "export", "bom"]).arg(schematic);
        // Kelvin takes tabs out of the fields, so they can stand between them.
        command.args(["--field-delimiter", "\t", "--string-delimiter", ""]);
        command.args(["--ref-delimiter", ", ", "--ref-range-delimiter", ""]);
        command.args(["--fields", PART_FIELDS, "--labels", PART_FIELDS]);
        command.args(["--group-by", "Value,Footprint,MPN,LCSC,${DNP}"]);
        command.arg("--output").arg(&list);
        let output = command.output().await?;
        ensure!(
            output.status.success(),
            "The parts were not listed. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let list = std::fs::read_to_string(&list).context("could not read the list of parts")?;
        list.lines().skip(1).map(ListedPart::read).collect()
    }

    /// Writes what a board house needs to make a saved board: Gerber and drill
    /// files, also as one archive, the parts list, and the placements.
    pub async fn fabricate(
        &self,
        board: &Path,
        house: BoardHouse,
        folder: &Path,
    ) -> Result<FabricationReport> {
        let mut command = self.command()?;
        command.args(["pcb", "fab"]).arg(board);
        command
            .args(["--preset", house.id(), "--output"])
            .arg(folder);
        let output = command.output().await?;
        let is_written = output.status.success() || output.status.code() == Some(FOUND_FAULTS);
        ensure!(
            is_written,
            "The files for {} were not written. {}",
            house.name(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let name = board.file_stem().unwrap_or_default().to_string_lossy();
        let report = folder.join(format!("{name}-{}-report.json", house.id()));
        let report = std::fs::read(&report)
            .with_context(|| format!("could not read {}", report.display()))?;
        Ok(serde_json::from_slice(&report)?)
    }

    fn start(&self, arguments: &[&str], executor: &BackgroundExecutor) -> Result<Connection> {
        let mut command = self.command()?;
        command.args(["mcp", "--full-tools", "--host"]);
        command.args(arguments);
        Connection::spawn(command, executor)
    }

    /// Kelvin with the libraries of KiCad.
    fn command(&self) -> Result<Command> {
        ensure!(
            self.executable.is_file(),
            "Kelvin is not installed at {}. Build it with tooling/kelvin/build.",
            self.executable.display()
        );
        let mut command = new_command(&self.executable);
        if let Some(settings) = &self.settings
            && settings.refresh()?
        {
            command.env(SETTINGS_VARIABLE, &settings.copy);
            // KiCad sets this for itself. Without it, Kelvin takes the
            // libraries of KiCad's plugin manager off the list.
            let packages = settings.packages.as_ref();
            if let Some(packages) =
                packages.filter(|_| std::env::var_os(PACKAGES_VARIABLE).is_none())
            {
                command.env(PACKAGES_VARIABLE, packages);
            }
        }
        Ok(command)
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
                group: SharedString::default(),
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
            mcp::handshake(connection).await?;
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
                ..DesignState::default()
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
                ..SaveOutcome::default()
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
        let reply = mcp::call(connection.requests(), command, arguments);
        async move { reply.await?.into_text() }.boxed()
    }

    fn scene<'a>(
        &'a self,
        connection: &'a Connection,
        arguments: Value,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        async move {
            let scene = self.run_raw(connection, "scene", arguments).await?;
            Ok(scene.into_bytes())
        }
        .boxed()
    }

    fn preview<'a>(
        &'a self,
        connection: &'a Connection,
        command: &'a str,
        arguments: Value,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        async move {
            let arguments = json!({ "command": command, "args": arguments });
            let scene = self.run_raw(connection, "preview", arguments).await?;
            Ok(scene.into_bytes())
        }
        .boxed()
    }

    fn can_check(&self) -> bool {
        true
    }

    fn check<'a>(
        &'a self,
        connection: &'a Connection,
        document: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Problem>>> {
        async move {
            let summary = self.run(connection, "summary", json!({})).await?;
            let summary: Summary = serde_json::from_value(summary)?;
            let is_board = document.ends_with(".kicad_pcb");
            let (command, arguments, units_per_mm) = if is_board {
                let has_schematic = !summary.sheets.is_empty();
                let arguments = json!({ "parity": has_schematic });
                ("drc_markers", arguments, BOARD_UNITS_PER_MM)
            } else {
                ("erc_markers", json!({}), SHEET_UNITS_PER_MM)
            };
            let markers = self.run_raw(connection, command, arguments).await?;
            let markers: Markers = serde_json::from_str(&markers)?;
            let markers = markers.pages.into_iter().flat_map(|page| page.markers);
            Ok(markers
                .map(|marker| {
                    let sheet = marker.key.split('|').nth(MARKER_SHEET);
                    let document = if is_board {
                        Some(SharedString::new(document))
                    } else {
                        summary
                            .sheets
                            .iter()
                            .find(|known| Some(known.path.as_str()) == sheet)
                            .map(|known| known.document.clone().into())
                    };
                    marker.into_problem(units_per_mm, document)
                })
                .collect())
        }
        .boxed()
    }
}

impl Settings {
    /// Copies the library tables and the folders that they name from KiCad.
    /// Returns whether there are any. Kelvin rewrites the tables it reads, so
    /// it must not get the originals.
    fn refresh(&self) -> Result<bool> {
        let (from, to) = (
            self.kicad.join(SETTINGS_VERSION),
            self.copy.join(SETTINGS_VERSION),
        );
        let mut has_tables = false;
        for name in ["sym-lib-table", "fp-lib-table", "kicad_common.json"] {
            let file = from.join(name);
            if !file.is_file() {
                continue;
            }
            has_tables |= name.ends_with("-table");
            std::fs::create_dir_all(&to)?;
            // Another Kelvin may be reading the copy, so it is replaced as a
            // whole.
            let copy = tempfile::NamedTempFile::new_in(&to)?;
            std::fs::copy(&file, copy.path())
                .with_context(|| format!("could not copy {}", file.display()))?;
            copy.persist(to.join(name))?;
        }
        Ok(has_tables)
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
    fn test_kelvin_gets_a_copy_of_the_library_tables() {
        let folder = tempfile::tempdir().unwrap();
        let settings = Settings {
            kicad: folder.path().join("kicad"),
            copy: folder.path().join("copy"),
            packages: None,
        };
        assert!(!settings.refresh().unwrap());
        assert!(!settings.copy.exists());
        let table = |root: &Path| root.join(SETTINGS_VERSION).join("sym-lib-table");
        std::fs::create_dir_all(settings.kicad.join(SETTINGS_VERSION)).unwrap();
        for content in ["first", "second"] {
            std::fs::write(table(&settings.kicad), content).unwrap();
            assert!(settings.refresh().unwrap());
            assert_eq!(
                std::fs::read_to_string(table(&settings.copy)).unwrap(),
                content
            );
        }
    }

    #[test]
    fn test_markers_become_problems() {
        let marker = |key: &str, text: &str| Marker {
            key: key.into(),
            severity: "error".into(),
            text: text.into(),
            items: Vec::new(),
        };
        let problem = marker(
            "pin_not_connected|762000|-381000|a|b|/c|/c|",
            "Error: Loose",
        )
        .into_problem(SHEET_UNITS_PER_MM, None);
        assert_eq!(problem.position, Some([76.2, -38.1]));
        assert_eq!(problem.text, "Loose");
        assert!(problem.is_error);
        let problem = marker("other", "Net a: b").into_problem(BOARD_UNITS_PER_MM, None);
        assert_eq!(problem.position, None);
        assert_eq!(problem.text, "Net a: b");
    }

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
