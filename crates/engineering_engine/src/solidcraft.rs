mod material;
mod part_list;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_zip::base::read::mem::ZipFileReader;
use futures::{FutureExt as _, future::BoxFuture, lock::Mutex as TurnLock};
use gpui::{BackgroundExecutor, SharedString};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use util::command::new_command;

use crate::{
    CommandDefinition, Connection, DesignDocument, DesignState, EngineAdapter, History,
    HistoryStep, OpenedProject, Recovery, SaveMode, SaveOutcome, connection::Requests, mcp,
};

pub use material::{MATERIAL_DEFINITION, material_definition};
pub use part_list::{DesignParts, NO_MATERIAL, PartReader, UsedPart};

const EXECUTABLE_VARIABLE: &str = "ZEE_SOLIDCRAFT";
/// The tools that are not commands of the design, which `execute` runs.
const TOOLS: [&str; 6] = [
    "undo",
    "redo",
    "inspect_design",
    "describe_command",
    "list_commands",
    "measure",
];
/// Commands that read or write a file, which can be anywhere.
const INSERTS: [&str; 7] = [
    "canvas.insert",
    "canvas.decal",
    "pointcloud.insert",
    "file.insert_step",
    "file.insert_mesh",
    "sketch.insert_svg",
    "sketch.insert_dxf",
];
/// Commands that link a file to the design, and their parameter with its path.
/// The design keeps the way to the file, so a copy would not do.
const LINKS: [(&str, &str); 2] = [("component.insert_design", "path"), (INSERT_BOARD, "set")];
const INSERT_BOARD: &str = "file.insert_gerber";
const INSERT_STEP: &str = "file.insert_step";
const EXPORT: &str = "file.export";
const SHEET_EXPORT: &str = "drawing.export";
const MESH_EXPORT: &str = "file.save_mesh";
const BLENDER_EXPORT: &str = "form.blend.export";
const BLENDER_IMPORT: &str = "form.blend.import";
/// The other commands that write a file which they are given a path for.
const PICTURE_EXPORTS: [&str; 2] = ["render.export", "drawing.print"];
const SHOT_REMOVAL: &str = "render.shot.remove";
/// Commands after which a design can have images or scans.
const PICTURES: [&str; 3] = ["canvas.insert", "canvas.decal", "pointcloud.insert"];
/// Commands that write a file only if they get a path.
const MOTION_EXPORTS: [&str; 2] = ["motion.export", "motion.export_animation"];
/// How far a file that comes into a design is from what is there already, in
/// millimetres.
const ASSEMBLY_GAP: f64 = 10.;
/// Makes a component of the bodies that are in none. The engine does not have
/// this as one command.
pub const GATHER_BODIES: &str = "zee.gather_bodies";
/// The only command that takes edges by their names alone.
const CORNER_JOIN: &str = "sheet.corner_join";
/// These know a sketch only by its number.
const FORMS_ON_SKETCHES: [&str; 2] = ["form.pipe", "form.extrude"];
/// They stand on a plane, which a person does not have to make first.
const ANNOTATIONS: [&str; 2] = ["annotation.datum.add", "annotation.frame.add"];
/// Where the reply to an insertion names the component that the bodies of the
/// design became.
const OWN_COMPONENT: &str = "own_component";
/// Marks the design that a preview or playback goes back to.
const CHECKPOINT: &str = "zee";
const FRAMING: &str = "zee-framing";

/// SolidCraft models solid parts. See `tooling/solidcraft` for the pinned
/// release.
pub struct SolidCraft {
    executable: PathBuf,
    /// The one design of a process, in a folder that it may write to.
    design: PathBuf,
    /// The folder of the project, whose files the design can link to.
    project_folder: Option<PathBuf>,
    /// Holds the shapes on their way to a canvas.
    exchange: OnceLock<TempDir>,
    /// What the file was like when the engine last read or wrote it.
    known_file: Mutex<Option<FileStamp>>,
    /// Going back to a checkpoint would undo a change made in the meantime, so
    /// only one request that takes several steps runs at a time.
    turn: Arc<TurnLock<()>>,
    /// Whether the design may have images or scans, once that is known. Only a
    /// packed copy of the design tells where they are, so it is not made for
    /// designs without any.
    has_pictures: Arc<Mutex<Option<bool>>>,
    /// The revision after a joint was driven, if that made a step to undo.
    last_drive: Arc<Mutex<Option<u64>>>,
    /// How many steps there were to undo when a STEP file was last read or saved.
    /// The engine calls such a design unsaved from the start.
    saved_undo: Mutex<usize>,
}

/// Whether a file is in the format that CAD programs exchange. It holds only
/// the shapes, so a design that comes from it is saved as another file.
pub fn is_step(file: &Path) -> bool {
    let extension = file.extension().and_then(|extension| extension.to_str());
    extension.is_some_and(is_step_extension)
}

pub fn is_step_extension(extension: &str) -> bool {
    ["step", "stp"]
        .iter()
        .any(|step| extension.eq_ignore_ascii_case(step))
}

/// The file itself, or one with a number if the name is taken.
pub fn free_name(file: &Path) -> PathBuf {
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    let extension = file.extension().unwrap_or_default().to_string_lossy();
    let numbered = (2..).map(|number| file.with_file_name(format!("{stem}-{number}.{extension}")));
    let mut names = std::iter::once(file.to_owned()).chain(numbered);
    names
        .find(|name| !name.exists())
        .unwrap_or_else(|| file.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct FileStamp {
    modified: SystemTime,
    size: u64,
}

impl FileStamp {
    fn of(file: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(file).ok()?;
        Some(Self {
            modified: metadata.modified().ok()?,
            size: metadata.len(),
        })
    }
}

#[derive(Deserialize)]
struct Design {
    revision: u64,
    undo: usize,
    redo: usize,
    dirty: bool,
    marker: usize,
    timeline: Vec<Feature>,
}

#[derive(Deserialize)]
struct Feature {
    id: u64,
    name: SharedString,
    #[serde(rename = "type")]
    kind: SharedString,
    #[serde(default)]
    suppressed: bool,
    error: Option<SharedString>,
}

#[derive(Deserialize)]
struct Command {
    id: SharedString,
    #[serde(default)]
    label: SharedString,
    #[serde(default)]
    panel: SharedString,
    #[serde(default)]
    params: SharedString,
    enabled: bool,
    disabled_reason: Option<SharedString>,
}

#[derive(Deserialize)]
struct Commands {
    commands: Vec<Command>,
}

#[derive(Deserialize)]
struct BatchReply {
    ok: bool,
    failed: Option<FailedStep>,
}

#[derive(Deserialize)]
struct FailedStep {
    error: String,
}

impl SolidCraft {
    pub fn new(executable: PathBuf, design: PathBuf) -> Self {
        Self {
            executable,
            design,
            project_folder: None,
            exchange: OnceLock::new(),
            has_pictures: Arc::default(),
            known_file: Mutex::default(),
            turn: Arc::default(),
            last_drive: Arc::default(),
            saved_undo: Mutex::default(),
        }
    }

    /// Uses the executable named by `ZEE_SOLIDCRAFT`, or else the installed one.
    pub fn locate(design: PathBuf) -> Self {
        let executable = match std::env::var_os(EXECUTABLE_VARIABLE) {
            Some(executable) => executable.into(),
            None => paths::data_dir().join("engines").join("solidcraft-cli"),
        };
        Self::new(executable, design)
    }

    /// Lets the design link to files of the project outside its own folder.
    pub fn within(mut self, project_folder: &Path) -> Self {
        self.project_folder = Some(project_folder.to_owned());
        self
    }

    fn linked_folders(&self) -> impl Iterator<Item = &Path> {
        let project = self.project_folder.as_deref();
        self.design
            .parent()
            .into_iter()
            .chain(project.filter(|folder| folder.is_dir()))
    }

    fn check_link(&self, command: &str, parameters: &Value) -> Result<()> {
        let Some((_, name)) = LINKS.iter().find(|(link, _)| *link == command) else {
            return Ok(());
        };
        let file = parameters[name].as_str().context("Choose a file.")?;
        let path = Path::new(file)
            .canonicalize()
            .with_context(|| format!("could not read {file}"))?;
        let is_inside = self.linked_folders().any(|folder| {
            let folder = folder.canonicalize();
            folder.is_ok_and(|folder| path.starts_with(folder))
        });
        ensure!(
            is_inside,
            "{} is outside this project. Move it into the project folder first: the design only \
             links to the file, and reads it again when it changes.",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
        Ok(())
    }

    /// Writes an empty design to the file of this adapter, which must not exist.
    pub async fn create_design(&self, executor: &BackgroundExecutor) -> Result<()> {
        ensure!(
            !self.design.exists(),
            "{} already exists.",
            self.design.display()
        );
        let connection = self.start_design(executor).await?;
        self.tool(&connection, "save", json!({ "path": self.design }))
            .await?;
        Ok(())
    }

    fn tool(
        &self,
        connection: &Connection,
        tool: &str,
        arguments: Value,
    ) -> BoxFuture<'static, Result<String>> {
        let reply = mcp::call(connection.requests(), tool, arguments);
        async move { reply.await?.into_result() }.boxed()
    }

    fn expect_pictures(&self, command: &str) {
        if PICTURES.contains(&command) {
            *self.has_pictures.lock() = Some(true);
        } else if insertion_commands().any(|insertion| insertion == command) {
            // The other design can bring some along.
            *self.has_pictures.lock() = None;
        }
    }

    fn exchange(&self) -> Result<&Path> {
        if let Some(folder) = self.exchange.get() {
            return Ok(folder.path());
        }
        let folder = tempfile::Builder::new().prefix("zee-shapes-").tempdir()?;
        Ok(self.exchange.get_or_init(|| folder).path())
    }

    async fn list_commands(&self, connection: &Connection, fields: Value) -> Result<Vec<Command>> {
        let arguments = json!({ "fields": fields, "limit": 100_000 });
        let reply = self.tool(connection, "list_commands", arguments).await?;
        Ok(serde_json::from_str::<Commands>(&reply)?.commands)
    }

    async fn design(&self, connection: &Connection) -> Result<Design> {
        inspect(connection.requests()).await
    }

    async fn has_welds(&self, connection: &Connection) -> Result<bool> {
        #[derive(Deserialize)]
        struct Welds {
            welds: Vec<serde::de::IgnoredAny>,
        }
        let reply = self.execute(connection, "weld.status", json!({})).await?;
        Ok(!serde_json::from_str::<Welds>(&reply)?.welds.is_empty())
    }

    /// Like `visible_scene`, with the beads of welds, which the engine exports
    /// only as bodies. This changes the design, so it needs a visit.
    async fn scene_with_beads(&self, connection: &Connection, planes: Value) -> Result<Vec<u8>> {
        #[derive(Deserialize)]
        struct Beads {
            converted: Vec<Bead>,
        }
        #[derive(Deserialize)]
        struct Bead {
            body: String,
        }
        let mut names = Vec::new();
        if self.has_welds(connection).await? {
            match self.execute(connection, "weld.to_bodies", json!({})).await {
                Ok(reply) => {
                    let beads = serde_json::from_str::<Beads>(&reply)?.converted;
                    names.extend(beads.into_iter().map(|bead| bead.body));
                }
                // None of them can be built now, so there is nothing to show.
                Err(error) => log::info!("no bead shows: {error:#}"),
            }
        }
        self.visible_scene(connection, planes, &names).await
    }

    fn has_visible_body(design: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Bodies {
            bodies: Vec<Body>,
        }
        #[derive(Deserialize)]
        struct Body {
            visible: bool,
        }
        let bodies = serde_json::from_str::<Bodies>(design)?.bodies;
        Ok(bodies.iter().any(|body| body.visible))
    }

    /// Reads what a canvas shows: the length of a JSON text in four bytes, that
    /// text, which has the sketches, and a GLB file if there are visible bodies.
    /// The caller has the turn.
    async fn visible_scene(
        &self,
        connection: &Connection,
        planes: Value,
        beads: &[String],
    ) -> Result<Vec<u8>> {
        let arguments = json!({ "measure": false, "timeline": false });
        let design = self.tool(connection, "inspect_design", arguments).await?;
        let mut with_planes: Value = serde_json::from_str(&design)?;
        with_planes["planes"] = planes;
        with_planes["beads"] = json!(beads);
        if *self.has_pictures.lock() != Some(false) {
            match self.pictures(connection).await {
                Ok(pictures) => {
                    self.has_pictures
                        .lock()
                        .get_or_insert_with(|| !pictures.is_empty());
                    with_planes["pictures"] = json!(pictures.images);
                    with_planes["clouds"] = json!(pictures.clouds);
                }
                Err(error) => log::warn!("could not read the images of the design: {error:#}"),
            }
        }
        let design = with_planes.to_string();
        let mut scene = u32::try_from(design.len())?.to_le_bytes().to_vec();
        scene.extend_from_slice(design.as_bytes());
        if !Self::has_visible_body(&design)? {
            return Ok(scene);
        }
        let file = self.exchange()?.join("scene.glb");
        let parameters = json!({ "path": file, "overwrite": true, "visible_only": true });
        self.execute(connection, "file.export", parameters).await?;
        let bodies = std::fs::read(&file).context("could not read the exported shapes")?;
        scene.extend(bodies);
        Ok(scene)
    }

    /// Reads the images and scans of the design, whose files go to the exchange
    /// folder. The engine tells where they are only in the design file.
    async fn pictures(&self, connection: &Connection) -> Result<Pictures> {
        let folder = tempfile::tempdir_in(self.exchange()?)?;
        let file = folder.path().join("design.sc");
        self.execute(connection, "file.package", json!({ "path": file }))
            .await?;
        let archive = ZipFileReader::new(std::fs::read(&file)?).await?;
        let mut entries = Vec::new();
        for (index, entry) in archive.file().entries().iter().enumerate() {
            entries.push((index, entry.filename().as_str()?.to_owned()));
        }
        let index_of = |name: &str| {
            let entry = entries.iter().find(|(_, entry)| entry == name);
            entry
                .map(|(index, _)| *index)
                .with_context(|| format!("the design lacks {name}"))
        };
        let mut document = Vec::new();
        archive
            .reader_with_entry(index_of("document.json")?)
            .await?
            .read_to_end_checked(&mut document)
            .await?;
        let document: Value = serde_json::from_slice(&document)?;
        let blobs = self.exchange()?.join("blobs");
        std::fs::create_dir_all(&blobs)?;
        let mut pictures = Pictures::default();
        for (list, blob, found) in [
            ("canvases", "image_blob", &mut pictures.images),
            ("point_clouds", "points_blob", &mut pictures.clouds),
        ] {
            for item in document[list].as_array().into_iter().flatten() {
                let mut item = item.clone();
                let name = item[blob].as_str().context("an image has no file")?;
                let title = Path::new(name).file_name();
                // The name tells the content, so a file never changes.
                let file = blobs.join(title.context("an image has no file")?);
                if !file.exists() {
                    let mut content = Vec::new();
                    archive
                        .reader_with_entry(index_of(name)?)
                        .await?
                        .read_to_end_checked(&mut content)
                        .await?;
                    let written = tempfile::NamedTempFile::new_in(&blobs)?;
                    std::fs::write(written.path(), content)?;
                    written.persist(&file)?;
                }
                item["file"] = json!(file);
                if list == "canvases" {
                    item["plane"] = json!(fixed_plane(&item["plane"]));
                }
                found.push(item);
            }
        }
        self.frame_images(connection, &mut pictures.images).await?;
        Ok(pictures)
    }

    /// Finds the corners of images on faces and constructed planes, which move
    /// with the part, by having the engine draw a frame around each.
    async fn frame_images(&self, connection: &Connection, images: &mut [Value]) -> Result<()> {
        #[derive(Deserialize)]
        struct Frame {
            sketch: u64,
            bottom_left: String,
            bottom_right: String,
            top_left: String,
        }
        let mut images: Vec<_> = images
            .iter_mut()
            .filter(|image| image["plane"].is_null())
            .collect();
        if images.is_empty() {
            return Ok(());
        }
        let driven = *self.last_drive.lock();
        let revision = self.design(connection).await?.revision;
        self.visit_as(FRAMING, connection, async {
            for image in &mut images {
                let canvas = json!({ "canvas": image["id"] });
                let framed = match self
                    .execute(connection, "canvas.frame_sketch", canvas)
                    .await
                {
                    Ok(reply) => serde_json::from_str::<Frame>(&reply)?,
                    Err(error) => {
                        log::info!("an image cannot be shown: {error:#}");
                        continue;
                    }
                };
                let arguments = json!({ "measure": false, "timeline": false, "bodies": false });
                let reply = self.tool(connection, "inspect_design", arguments).await?;
                let reply: Value = serde_json::from_str(&reply)?;
                let mut sketches = reply["sketches"].as_array().into_iter().flatten();
                let sketch = sketches.find(|sketch| sketch["id"] == framed.sketch);
                let points = sketch.and_then(|sketch| sketch["points"].as_array());
                let at = |name: &str| {
                    let mut points = points.into_iter().flatten();
                    let point = points.find(|point| point["id"] == name);
                    point.map(|point| point["world"].clone())
                };
                let corners = [&framed.bottom_left, &framed.bottom_right, &framed.top_left];
                image["frame"] = json!(corners.map(|name| at(name)));
            }
            Ok(())
        })
        .await?;
        // As in `planes`.
        if driven.is_some() && driven == Some(revision) {
            let revision = self.design(connection).await?.revision;
            *self.last_drive.lock() = Some(revision);
        }
        Ok(())
    }

    /// The engine may only read and write in the folder of the design, so files
    /// from elsewhere go through the exchange folder. Returns where the engine
    /// writes and where that file belongs.
    fn exchange_file(
        &self,
        command: &str,
        parameters: &mut Value,
    ) -> Result<Option<(PathBuf, PathBuf)>> {
        let is_insert = INSERTS.contains(&command) || command == BLENDER_IMPORT;
        let writes = [EXPORT, SHEET_EXPORT, MESH_EXPORT, BLENDER_EXPORT].contains(&command)
            || PICTURE_EXPORTS.contains(&command)
            || MOTION_EXPORTS.contains(&command) && !parameters["path"].is_null();
        if !is_insert && !writes {
            return Ok(None);
        }
        let file = parameters["path"].as_str().context("Choose a file.")?;
        let file = PathBuf::from(file);
        let name = file.file_name().context("The file has no name.")?;
        // A folder of its own, so that the file can keep its name.
        let folder = tempfile::tempdir_in(self.exchange()?)?.keep();
        let copy = folder.join(name);
        parameters["path"] = json!(copy);
        if is_insert {
            std::fs::copy(&file, &copy)
                .with_context(|| format!("could not read {}", file.display()))?;
            return Ok(None);
        }
        if command == EXPORT {
            parameters["overwrite"] = json!(true);
        }
        Ok(Some((copy, file)))
    }

    /// Finds where the constructed planes are, which the engine tells only for
    /// sketches on them. The caller has the turn.
    async fn planes(&self, connection: &Connection, design: &Value) -> Result<Value> {
        let steps = design["timeline"].as_array().into_iter().flatten();
        let hidden = design["hidden_origin"].as_array();
        let is_hidden = |name: &str| hidden.is_some_and(|hidden| hidden.contains(&json!(name)));
        let names: Vec<_> = steps
            .filter(|step| step["type"] == "ConstructionPlane" && step["error"].is_null())
            .filter(|step| step["suppressed"] != true)
            .filter_map(|step| step["name"].as_str())
            .filter(|name| !is_hidden(name))
            .collect();
        if names.is_empty() || !design["active_sketch"].is_null() {
            return Ok(json!([]));
        }
        let planes = self
            .visit(connection, async {
                let mut planes = Vec::new();
                for name in names {
                    let on_plane = json!({ "plane": name });
                    // A plane after the marker of the history does not exist yet.
                    if let Err(error) = self.execute(connection, "sketch.create", on_plane).await {
                        log::debug!("{name} cannot be shown: {error:#}");
                        continue;
                    }
                    let arguments = json!({ "measure": false, "timeline": false, "bodies": false });
                    let reply = self.tool(connection, "inspect_design", arguments).await?;
                    let reply: Value = serde_json::from_str(&reply)?;
                    let sketches = reply["sketches"].as_array();
                    let sketch = sketches.into_iter().flatten().find(|sketch| {
                        !reply["active_sketch"].is_null() && sketch["id"] == reply["active_sketch"]
                    });
                    if let Some(sketch) = sketch.filter(|sketch| !sketch["world_plane"].is_null()) {
                        planes.push(json!({ "name": name, "plane": sketch["world_plane"] }));
                    }
                    self.execute(connection, "sketch.finish", json!({})).await?;
                }
                Ok(planes)
            })
            .await?;
        // Going back counts as a revision, but a person who drags a joint did
        // nothing else.
        let last = *self.last_drive.lock();
        if last.is_some() && last == design["revision"].as_u64() {
            let revision = self.design(connection).await?.revision;
            *self.last_drive.lock() = Some(revision);
        }
        Ok(json!(planes))
    }

    fn execute(
        &self,
        connection: &Connection,
        command: &str,
        parameters: Value,
    ) -> BoxFuture<'static, Result<String>> {
        let reply = execute(connection.requests(), command, parameters);
        async move { reply.await?.into_result() }.boxed()
    }

    /// Changes the design, reads from it, and puts it back with its history of
    /// undo steps. The caller has the turn.
    async fn visit<T>(
        &self,
        connection: &Connection,
        visit: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.visit_as(CHECKPOINT, connection, visit).await
    }

    /// A visit during another one needs a name of its own.
    async fn visit_as<T>(
        &self,
        name: &str,
        connection: &Connection,
        visit: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let checkpoint = json!({ "name": name });
        self.tool(connection, "checkpoint", checkpoint).await?;
        let visited = visit.await;
        let restore = json!({ "name": name, "keep": false });
        self.tool(connection, "restore_checkpoint", restore)
            .await
            .context("could not go back to the design")?;
        visited
    }

    fn note_file(&self) {
        *self.known_file.lock() = FileStamp::of(&self.design);
    }

    async fn load(&self, connection: &Connection) -> Result<()> {
        // Read first, so that a change during the loading shows afterwards.
        let stamp = FileStamp::of(&self.design);
        self.tool(connection, "open", json!({ "path": self.design }))
            .await?;
        *self.known_file.lock() = stamp;
        *self.saved_undo.lock() = 0;
        Ok(())
    }

    fn is_modified(&self, design: &Design) -> bool {
        if is_step(&self.design) {
            design.undo != *self.saved_undo.lock()
        } else {
            design.dirty
        }
    }

    /// Starts an empty design that is in no file yet.
    async fn start_design(&self, executor: &BackgroundExecutor) -> Result<Connection> {
        let connection = self.connect(executor)?;
        mcp::handshake(&connection).await?;
        let name = self.design.file_stem().unwrap_or_default();
        let name = json!({ "name": name.to_string_lossy() });
        self.tool(&connection, "new_design", name).await?;
        Ok(connection)
    }
}

/// The command that brings a file into a design, and its parameters.
pub fn insertion(file: &Path) -> Option<(&'static str, Value)> {
    let extension = file.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "sc" => Some(("component.insert_design", json!({ "path": file }))),
        "kicad_pcb" => Some((INSERT_BOARD, json!({ "set": file }))),
        extension if is_step_extension(extension) => Some((INSERT_STEP, json!({ "path": file }))),
        _ => None,
    }
}

/// What a design has to look at besides its bodies.
#[derive(Default)]
struct Pictures {
    images: Vec<Value>,
    clouds: Vec<Value>,
}

impl Pictures {
    fn is_empty(&self) -> bool {
        self.images.is_empty() && self.clouds.is_empty()
    }
}

/// Where one of the planes is that every design has, turned over or not. The
/// file of a design tells of other planes only where they once were.
fn fixed_plane(plane: &Value) -> Option<Value> {
    if plane["type"] == "flipped" {
        let mut turned = fixed_plane(&plane["base"])?;
        for side in turned["y_dir"].as_array_mut()? {
            *side = json!(-side.as_i64()?);
        }
        return Some(turned);
    }
    if plane["type"] != "origin" {
        return None;
    }
    let (x, y) = match plane["name"].as_str()? {
        "XY" => ([1, 0, 0], [0, 1, 0]),
        "XZ" => ([1, 0, 0], [0, 0, -1]),
        "YZ" => ([0, 1, 0], [0, 0, 1]),
        _ => return None,
    };
    Some(json!({ "origin": [0, 0, 0], "x_dir": x, "y_dir": y }))
}

fn insertion_commands() -> impl Iterator<Item = &'static str> {
    let links = LINKS.iter().map(|(command, _)| *command);
    links.chain(std::iter::once(INSERT_STEP))
}

/// The component that the bodies of a design became when a file came into it.
pub fn own_component(reply: &Value) -> Option<&str> {
    reply[OWN_COMPONENT].as_str()
}

/// Creates a design with two others in it, side by side. Returns what the
/// engine warns about, if anything. The design appears only when it is
/// complete, and nothing is replaced.
pub async fn create_assembly(
    parts: [&Path; 2],
    file: &Path,
    project_folder: &Path,
    executor: &BackgroundExecutor,
) -> Result<Option<String>> {
    ensure!(!file.exists(), "{} already exists.", file.display());
    let engine = SolidCraft::locate(file.to_owned()).within(project_folder);
    let connection = engine.start_design(executor).await?;
    let mut warnings = Vec::new();
    for part in parts {
        let shown = part.file_name().unwrap_or_default().to_string_lossy();
        let (command, parameters) =
            insertion(part).with_context(|| format!("{shown} cannot be part of an assembly"))?;
        let reply = engine
            .run_raw(&connection, command, parameters)
            .await
            .with_context(|| format!("SolidCraft could not insert {shown}"))?;
        warnings.extend(warning_in(&serde_json::from_str(&reply)?));
    }
    engine
        .tool(&connection, "save", json!({ "path": file }))
        .await?;
    Ok((!warnings.is_empty()).then(|| warnings.join(" ")))
}

/// Writes the solid model of a circuit board to a STEP file. The person has
/// agreed to replace a file that is there already.
pub async fn export_board(
    board: &Path,
    file: &Path,
    executor: &BackgroundExecutor,
) -> Result<Option<String>> {
    let folder = board.parent().context("the board has no folder")?;
    let engine = SolidCraft::locate(board.with_extension("sc")).within(folder);
    let connection = engine.start_design(executor).await?;
    let reply = engine
        .run_raw(&connection, INSERT_BOARD, json!({ "set": board }))
        .await
        .context("SolidCraft could not build the board")?;
    engine
        .run_raw(&connection, EXPORT, json!({ "path": file }))
        .await?;
    Ok(warning_in(&serde_json::from_str(&reply)?))
}

/// Creates a design from commands. The file appears only when it is complete,
/// and nothing that has the name already is replaced.
pub async fn create_part(
    commands: Vec<Value>,
    has_joints: bool,
    file: &Path,
    executor: &BackgroundExecutor,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Solved {
        conflicts: Vec<Value>,
        errors: Vec<Value>,
    }

    ensure!(!file.exists(), "{} already exists.", file.display());
    let draft = tempfile::tempdir()?;
    let draft = draft.path().canonicalize()?;
    let draft_file = draft.join(file.file_name().context("the design has no name")?);
    let engine = SolidCraft::locate(draft_file.clone());
    engine.create_design(executor).await?;
    let connection = engine.connect(executor)?;
    engine.open(&connection, &draft_file).await?;
    engine
        .run_raw(&connection, "batch", json!({ "commands": commands }))
        .await
        .context("SolidCraft could not build the parts")?;
    if has_joints {
        let solved = engine
            .run_raw(&connection, "joint.solve", json!({}))
            .await?;
        let solved: Solved = serde_json::from_str(&solved)?;
        ensure!(
            solved.conflicts.is_empty() && solved.errors.is_empty(),
            "The joints do not fit together in 3D, so nothing was created."
        );
    }
    engine.save(&connection, SaveMode::Unfinished).await?;
    drop(connection);
    crate::copy_new(&draft_file, file)
}

/// Creates a design with a circuit board, which stays linked to the file of the
/// board. Returns what the engine could not show, if anything. The design
/// appears only when it is complete, and nothing is replaced.
pub async fn create_board_model(
    board: &Path,
    file: &Path,
    executor: &BackgroundExecutor,
) -> Result<Option<String>> {
    ensure!(!file.exists(), "{} already exists.", file.display());
    let folder = board.parent().context("the board has no folder")?;
    let engine = SolidCraft::locate(file.to_owned()).within(folder);
    let connection = engine.start_design(executor).await?;
    let reply = engine
        .run_raw(&connection, INSERT_BOARD, json!({ "set": board }))
        .await
        .context("SolidCraft could not build the board")?;
    engine
        .tool(&connection, "save", json!({ "path": file }))
        .await?;
    Ok(warning_in(&serde_json::from_str(&reply)?))
}

/// What a reply of the engine warns about, in a few words.
pub fn warning_in(reply: &Value) -> Option<String> {
    const MOST_WARNINGS: usize = 2;
    if let Some(warning) = reply["warning"].as_str() {
        return Some(warning.to_owned());
    }
    let warnings = reply["warnings"].as_array()?;
    let warnings: Vec<_> = warnings.iter().filter_map(Value::as_str).collect();
    let shown = warnings.get(..MOST_WARNINGS).unwrap_or(&warnings);
    let mut text = shown.join(" ");
    let more = warnings.len() - shown.len();
    if more > 0 {
        text.push_str(&format!(" And {more} more like this."));
    }
    (!text.is_empty()).then_some(text)
}

impl EngineAdapter for SolidCraft {
    fn name(&self) -> SharedString {
        "SolidCraft".into()
    }

    fn connect(&self, executor: &BackgroundExecutor) -> Result<Connection> {
        ensure!(
            self.executable.is_file(),
            "SolidCraft is not installed at {}. Get it with tooling/solidcraft/fetch.",
            self.executable.display()
        );
        ensure!(self.design.parent().is_some(), "the design has no folder");
        let mut command = new_command(&self.executable);
        // Without `--headless` it would join a SolidCraft window that is open.
        command.args(["mcp", "--headless", "--all-tools", "--structured"]);
        for folder in self.linked_folders() {
            command.arg("--allow-path").arg(folder);
        }
        command.arg("--allow-path").arg(self.exchange()?);
        Connection::spawn(command, executor)
    }

    fn open<'a>(
        &'a self,
        connection: &'a Connection,
        _project: &'a Path,
    ) -> BoxFuture<'a, Result<OpenedProject>> {
        async move {
            mcp::handshake(connection).await?;
            self.load(connection).await?;
            let fields = json!(["id", "label", "panel", "params", "enabled"]);
            let commands = self.list_commands(connection, fields).await?;
            Ok(OpenedProject {
                commands: commands
                    .into_iter()
                    .map(|command| CommandDefinition {
                        name: command.id,
                        title: command.label,
                        description: command.params,
                        group: command.panel,
                        // `describe_command` has the schema of one command.
                        // All of them together are too large to load ahead.
                        arguments: Value::Null,
                        read_only: false,
                    })
                    .collect(),
                state: self.state(connection).await?,
            })
        }
        .boxed()
    }

    fn state<'a>(&'a self, connection: &'a Connection) -> BoxFuture<'a, Result<DesignState>> {
        async move {
            let _turn = self.turn.lock().await;
            let design = self.design(connection).await?;
            let fields = json!(["id", "enabled", "disabled_reason"]);
            let commands = self.list_commands(connection, fields).await?;
            let file = self.design.file_name().unwrap_or_default();
            let file = SharedString::new(file.to_string_lossy());
            let is_changed_on_disk = *self.known_file.lock() != FileStamp::of(&self.design);
            Ok(DesignState {
                revision: design.revision,
                undo_depth: design.undo,
                redo_depth: design.redo,
                changed_on_disk: is_changed_on_disk
                    .then(|| file.clone())
                    .into_iter()
                    .collect(),
                documents: vec![DesignDocument {
                    path: file,
                    kind: "part".into(),
                    item_count: design.timeline.len(),
                    is_modified: self.is_modified(&design),
                    pages: Vec::new(),
                }],
                unavailable: commands
                    .into_iter()
                    .filter(|command| !command.enabled)
                    .map(|command| (command.id, command.disabled_reason.unwrap_or_default()))
                    .collect(),
                history: Some(History {
                    position: design.marker,
                    steps: design
                        .timeline
                        .into_iter()
                        .map(|feature| HistoryStep {
                            id: feature.id.to_string().into(),
                            name: feature.name,
                            kind: feature.kind,
                            is_suppressed: feature.suppressed,
                            problem: feature.error,
                        })
                        .collect(),
                }),
                ..DesignState::default()
            })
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
            let _turn = self.turn.lock().await;
            if !discard_changes {
                let design = self.design(connection).await?;
                ensure!(
                    !self.is_modified(&design),
                    "The design has unsaved changes."
                );
            }
            self.load(connection).await
        }
        .boxed()
    }

    fn save<'a>(
        &'a self,
        connection: &'a Connection,
        mode: SaveMode,
    ) -> BoxFuture<'a, Result<SaveOutcome>> {
        async move {
            let _turn = self.turn.lock().await;
            if is_step(&self.design) {
                ensure!(
                    mode != SaveMode::Checked,
                    "a STEP file becomes a part only when a person saves it"
                );
                let file = free_name(&self.design.with_extension("sc"));
                self.tool(connection, "save", json!({ "path": file }))
                    .await?;
                *self.saved_undo.lock() = self.design(connection).await?.undo;
                return Ok(SaveOutcome {
                    saved_as: Some(file),
                    ..SaveOutcome::default()
                });
            }
            // It refuses by itself to replace a file that something else changed.
            self.tool(connection, "save", json!({})).await?;
            self.note_file();
            Ok(SaveOutcome::default())
        }
        .boxed()
    }

    fn recover<'a>(
        &'a self,
        _connection: &'a Connection,
        _recovery: Recovery,
    ) -> BoxFuture<'a, Result<()>> {
        async move { bail!("SolidCraft keeps no recovery copies without its window") }.boxed()
    }

    fn scene<'a>(
        &'a self,
        connection: &'a Connection,
        _arguments: Value,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        async move {
            let _turn = self.turn.lock().await;
            let design = self
                .tool(
                    connection,
                    "inspect_design",
                    json!({ "measure": false, "bodies": false }),
                )
                .await?;
            let planes = self
                .planes(connection, &serde_json::from_str(&design)?)
                .await?;
            if self.has_welds(connection).await? {
                let scene = self.scene_with_beads(connection, planes);
                return self.visit(connection, scene).await;
            }
            self.visible_scene(connection, planes, &[]).await
        }
        .boxed()
    }

    fn preview<'a>(
        &'a self,
        connection: &'a Connection,
        command: &'a str,
        mut arguments: Value,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        async move {
            let _turn = self.turn.lock().await;
            self.check_link(command, &arguments)?;
            self.exchange_file(command, &mut arguments)?;
            self.expect_pictures(command);
            self.visit(connection, async {
                let requests = connection.requests();
                execute_prepared(requests, command, arguments)
                    .await?
                    .into_result()?;
                self.scene_with_beads(connection, json!([])).await
            })
            .await
        }
        .boxed()
    }

    fn history_scenes<'a>(
        &'a self,
        connection: &'a Connection,
    ) -> BoxFuture<'a, Result<Vec<Vec<u8>>>> {
        async move {
            let _turn = self.turn.lock().await;
            let steps = self.design(connection).await?.timeline.len();
            self.visit(connection, async {
                let mut scenes = Vec::with_capacity(steps + 1);
                for position in 0..=steps {
                    let to = json!({ "position": position });
                    self.execute(connection, "timeline.rollback", to).await?;
                    // Beads would add steps and so move the later ones. They
                    // only show once the history is complete.
                    scenes.push(self.visible_scene(connection, json!([]), &[]).await?);
                }
                Ok(scenes)
            })
            .await
        }
        .boxed()
    }

    fn roll_history<'a>(
        &'a self,
        connection: &'a Connection,
        position: usize,
    ) -> BoxFuture<'a, Result<()>> {
        async move {
            let to = json!({ "position": position });
            self.run_raw(connection, "timeline.rollback", to).await?;
            Ok(())
        }
        .boxed()
    }

    /// `batch` takes commands that become one undo step or fail together.
    /// `joint.drive` replaces the last step if `is_same_drag` is set.
    fn run_raw(
        &self,
        connection: &Connection,
        command: &str,
        mut arguments: Value,
    ) -> BoxFuture<'static, Result<String>> {
        let exchanged = self
            .check_link(command, &arguments)
            .and_then(|()| self.exchange_file(command, &mut arguments));
        self.expect_pictures(command);
        let turn = self.turn.clone();
        let requests = connection.requests().clone();
        let command = command.to_owned();
        let last_drive = self.last_drive.clone();
        async move {
            let export = exchanged?;
            // A request is under way as soon as it is made, so not before.
            let _turn = turn.lock().await;
            if command == "joint.drive" {
                return drive_joint(&requests, arguments, &last_drive).await;
            }
            if insertion_commands().any(|insertion| insertion == command) {
                return insert_beside(&requests, &command, arguments).await;
            }
            if command == GATHER_BODIES {
                let name = gather_own_bodies(&requests, false).await?;
                return Ok(json!({ OWN_COMPONENT: name }).to_string());
            }
            let is_batch = command == "batch";
            let reply = if is_batch || TOOLS.contains(&command.as_str()) {
                mcp::call(&requests, &command, arguments)
            } else {
                execute_prepared(&requests, &command, arguments)
            };
            let reply = reply.await?.into_result();
            if let (Ok(_), Some((written, file))) = (&reply, export) {
                std::fs::copy(&written, &file)
                    .with_context(|| format!("could not write {}", file.display()))?;
            }
            if !is_batch {
                return reply;
            }
            // A batch that fails can also come as an error with the report as its text.
            let report = match &reply {
                Ok(report) => report.clone(),
                Err(error) => error.to_string(),
            };
            match serde_json::from_str::<BatchReply>(&report) {
                Ok(batch) if batch.ok => reply,
                Ok(batch) => {
                    let error = batch.failed.map(|failed| failed.error);
                    let error = error.unwrap_or_else(|| "nothing was run".into());
                    // The lines after the first are the modeller's own test log.
                    let reason = error.lines().next().unwrap_or_default();
                    Err(anyhow!("{}", reason.trim_end_matches(':')))
                }
                Err(error) => reply.and(Err(error.into())),
            }
        }
        .boxed()
    }
}

/// Runs a command after filling in what a person cannot pick or type.
fn execute_prepared<'a>(
    requests: &'a Requests,
    command: &'a str,
    mut arguments: Value,
) -> BoxFuture<'a, Result<mcp::ToolReply>> {
    async move {
        if let Some(definition) = arguments
            .as_object_mut()
            .and_then(|arguments| arguments.remove(MATERIAL_DEFINITION))
        {
            arguments["material"] = material::provide_material(requests, definition).await?;
        }
        if command == CORNER_JOIN {
            for side in ["covering", "covered"] {
                name_edge(requests, &mut arguments[side]).await?;
            }
        }
        if command == SHOT_REMOVAL && arguments["expected_revision"].is_null() {
            let design = json!({ "measure": false });
            let design = mcp::call(requests, "inspect_design", design).await?;
            let design: Value = serde_json::from_str(&design.into_result()?)?;
            arguments["expected_revision"] = design["revision"].clone();
        }
        if command == "form.edit_face" && arguments["freeform"].is_null() {
            // A flat face or a cylinder has no points before it is converted.
            arguments["freeform"] = json!(true);
        }
        if FORMS_ON_SKETCHES.contains(&command)
            && let Some(name) = arguments["sketch"].as_str()
        {
            let design = json!({ "measure": false });
            let design = mcp::call(requests, "inspect_design", design).await?;
            let design: Value = serde_json::from_str(&design.into_result()?)?;
            let mut sketches = design["sketches"].as_array().into_iter().flatten();
            let sketch = sketches.find(|sketch| sketch["name"] == name);
            let sketch = sketch.with_context(|| format!("There is no sketch named {name}."))?;
            arguments["sketch"] = sketch["id"].clone();
        }
        if command == "form.surface" && arguments["face"].is_object() {
            let face = arguments["face"].take();
            arguments["body"] = face["body"].clone();
            arguments["face"] = face["index"].clone();
        }
        if !ANNOTATIONS.contains(&command) || !arguments["plane"].is_null() {
            return execute(requests, command, arguments).await;
        }
        // In this mode, the plane and what stands on it are one step to undo.
        let mode = |command: &'static str| async move {
            execute(requests, command, json!({})).await?.into_result()
        };
        mode("annotation.begin").await?;
        let reply = annotate(requests, command, arguments).await;
        let is_made = reply.as_ref().is_ok_and(|reply| !reply.is_error);
        mode(if is_made {
            "annotation.finish"
        } else {
            "annotation.cancel"
        })
        .await?;
        reply
    }
    .boxed()
}

/// Writes a datum or a tolerance on the plane of the face that it is about.
async fn annotate(
    requests: &Requests,
    command: &str,
    mut arguments: Value,
) -> Result<mcp::ToolReply> {
    #[derive(Deserialize)]
    struct OnFace {
        plane: u64,
        on: Value,
    }

    let face = arguments["controls"]["face"].clone();
    let point = <[f64; 3]>::deserialize(&face).context("Pick a face.")?;
    if let Some(letters) = arguments["datums"].as_str() {
        let letters = letters.split([',', ' ']).filter(|it| !it.is_empty());
        let datums = letters.map(|letters| json!({ "letters": letters.to_uppercase() }));
        arguments["datums"] = datums.collect();
    }
    let on = json!({ "on": { "face": face } });
    let reply = execute(requests, "annotation.plane.add", on).await?;
    let made: OnFace = serde_json::from_str(&reply.into_result()?)?;
    let plane = &made.on["face"]["plane"];
    let side = |name: &str| <[f64; 3]>::deserialize(&plane[name]);
    let (origin, right, up) = (side("origin")?, side("x_dir")?, side("y_dir")?);
    let along = |direction: [f64; 3]| -> f64 {
        let sides = (0..3).map(|side| (point[side] - origin[side]) * direction[side]);
        sides.sum()
    };
    arguments["plane"] = json!(made.plane);
    arguments["at"] = json!([along(right), along(up)]);
    execute(requests, command, arguments).await
}

/// Puts the engine's name for an edge in the place of a point on it.
async fn name_edge(requests: &Requests, edge: &mut Value) -> Result<()> {
    #[derive(Deserialize)]
    struct Picked {
        body: String,
        edges: Vec<[f64; 3]>,
    }
    #[derive(Deserialize)]
    struct Edges {
        edges: Vec<Edge>,
    }
    #[derive(Deserialize)]
    struct Edge {
        name: String,
        start: [f64; 3],
        mid: [f64; 3],
        end: [f64; 3],
    }

    if edge.is_string() {
        return Ok(());
    }
    let picked = Picked::deserialize(&*edge).context("Pick an edge.")?;
    let point = *picked.edges.first().context("Pick an edge.")?;
    let reply = execute(requests, "model.edges", json!({ "body": picked.body })).await?;
    let known: Edges = serde_json::from_str(&reply.into_result()?)?;
    let away = |edge: &Edge| {
        let halves = [(edge.start, edge.mid), (edge.mid, edge.end)];
        let away = halves.map(|(from, to)| distance_to_line(point, from, to));
        away[0].min(away[1])
    };
    let known = known.edges;
    let nearest = known
        .iter()
        .min_by(|one, other| away(one).total_cmp(&away(other)))
        .context("The body has no edges.")?;
    let names: Vec<_> = known.iter().map(|edge| edge.name.as_str()).collect();
    let insides = insides_of_bends(&nearest.name, &names);
    anyhow::ensure!(
        insides.len() < 2,
        "This edge belongs to both bends. Pick one that belongs to a single wall."
    );
    *edge = json!(insides.first().unwrap_or(&nearest.name.as_str()));
    Ok(())
}

/// A corner is joined at the lines where the inside of a bend meets the wall.
/// Finds that line from any other edge of the bend or of its wall. An edge that
/// two bends share has two.
fn insides_of_bends<'a>(edge: &str, names: &[&'a str]) -> Vec<&'a str> {
    let insides = names.iter().copied().filter(|name| {
        let Some((one, other)) = name.split_once('|') else {
            return false;
        };
        [(one, other), (other, one)].iter().any(|(bend, wall)| {
            let Some((step, side)) = bend.split_once(":bend.inner:") else {
                return false;
            };
            let is_wall = ["top", "bottom"]
                .iter()
                .any(|face| *wall == format!("{step}:{face}:{side}"));
            let is_of_flange = edge.split('|').any(|face| {
                let part = face.strip_prefix(step);
                let part = part.and_then(|part| part.strip_suffix(side));
                part.is_some_and(|part| {
                    part.len() > 2 && part.starts_with(':') && part.ends_with(':')
                })
            });
            is_wall && is_of_flange
        })
    });
    insides.collect()
}

fn distance_to_line(point: [f64; 3], from: [f64; 3], to: [f64; 3]) -> f64 {
    let difference = |a: [f64; 3], b: [f64; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let along = difference(to, from);
    let length = dot(along, along);
    let share = if length > 0. {
        (dot(difference(point, from), along) / length).clamp(0., 1.)
    } else {
        0.
    };
    let nearest = [0, 1, 2].map(|side| from[side] + along[side] * share);
    let rest = difference(point, nearest);
    dot(rest, rest).sqrt()
}

async fn inspect(requests: &Requests) -> Result<Design> {
    let arguments = json!({ "measure": false, "bodies": false, "sketches": false });
    let reply = mcp::call(requests, "inspect_design", arguments).await?;
    Ok(serde_json::from_str(&reply.into_result()?)?)
}

#[derive(Deserialize)]
struct ComponentNames {
    components: Vec<ComponentBodies>,
}

#[derive(Deserialize)]
struct ComponentBodies {
    id: u64,
    name: String,
    bodies: Vec<String>,
    #[serde(default)]
    occurrences: Vec<Grounding>,
}

#[derive(Deserialize)]
struct Grounding {
    grounded: bool,
}

/// Where the bodies are, by their names.
async fn extents(requests: &Requests) -> Result<HashMap<String, [[f64; 3]; 2]>> {
    #[derive(Deserialize)]
    struct Measured {
        bodies: Vec<MeasuredBody>,
    }
    #[derive(Deserialize)]
    struct MeasuredBody {
        name: String,
        bbox: Option<Sides>,
    }
    #[derive(Deserialize)]
    struct Sides {
        min: [f64; 3],
        max: [f64; 3],
    }
    let reply = mcp::call(requests, "measure", json!({})).await?;
    let measured: Measured = serde_json::from_str(&reply.into_result()?)?;
    let bodies = measured.bodies.into_iter();
    Ok(bodies
        .filter_map(|body| {
            let sides = body.bbox?;
            Some((body.name, [sides.min, sides.max]))
        })
        .collect())
}

/// Joints only hold components, so the bodies that a design has outside of
/// them become one. It stays where it is, unless something else does and
/// `is_base` is not set: a joint between two fixed parts could move neither.
/// Returns the name.
async fn gather_own_bodies(requests: &Requests, is_base: bool) -> Result<Option<String>> {
    let run = async |command: &str, parameters: Value| {
        execute(requests, command, parameters).await?.into_result()
    };
    let names: ComponentNames = serde_json::from_str(&run("component.list", json!({})).await?)?;
    let mut placed = names.components.iter().flat_map(|it| &it.occurrences);
    let is_fixed = is_base || !placed.any(|it| it.grounded);
    let own = names.components.into_iter().find(|it| it.id == 0);
    let Some(own) = own.filter(|own| !own.bodies.is_empty()) else {
        return Ok(None);
    };
    let made = run("component.from_bodies", json!({ "bodies": own.bodies })).await?;
    let made: Value = serde_json::from_str(&made)?;
    let made = made["components"].as_array().map_or(&[][..], Vec::as_slice);
    let mut shown = None;
    for component in made {
        let mut name = component["body"].as_str().unwrap_or_default().to_owned();
        if made.len() == 1 {
            // The name of the body alone says little next to other parts.
            let better = format!("{} body", own.name);
            let renaming = json!({ "component": component["component"], "name": better });
            run("component.rename", renaming).await?;
            name = better;
        }
        if is_fixed {
            let fixed = json!({ "occurrence": format!("{name}:1"), "grounded": true });
            run("occurrence.ground", fixed).await?;
        }
        shown.get_or_insert(name);
    }
    Ok(shown)
}

/// Brings a file into a design, next to what is there. Without this it would
/// be inside the other parts and fixed there.
async fn insert_beside(requests: &Requests, command: &str, parameters: Value) -> Result<String> {
    let before = extents(requests).await?;
    let inserted = execute(requests, command, parameters)
        .await?
        .into_result()?;
    if before.is_empty() {
        return Ok(inserted);
    }
    let mut reply: Value = serde_json::from_str(&inserted)?;
    let placed = async {
        let own_component = gather_own_bodies(requests, true).await?;
        if own_component.is_some() {
            // The engine fixes the first component of a design.
            let released = json!({ "occurrence": reply["occurrence"], "grounded": false });
            execute(requests, "occurrence.ground", released)
                .await?
                .into_result()?;
        }
        move_beside(requests, &reply["occurrence"], &before).await?;
        anyhow::Ok(own_component)
    };
    // The file is in the design by now, so this is no reason to report a failure.
    match placed.await {
        Ok(Some(name)) => reply[OWN_COMPONENT] = json!(name),
        Ok(None) => {}
        Err(error) => log::warn!("an inserted file is not beside the other parts: {error:#}"),
    }
    Ok(reply.to_string())
}

async fn move_beside(
    requests: &Requests,
    occurrence: &Value,
    before: &HashMap<String, [[f64; 3]; 2]>,
) -> Result<()> {
    let after = extents(requests).await?;
    let new = after.iter().filter(|(name, _)| !before.contains_key(*name));
    let around = |sides: Vec<[[f64; 3]; 2]>| {
        sides
            .into_iter()
            .reduce(|[min, max], [other_min, other_max]| {
                [
                    std::array::from_fn(|axis| min[axis].min(other_min[axis])),
                    std::array::from_fn(|axis| max[axis].max(other_max[axis])),
                ]
            })
    };
    let old = around(before.values().copied().collect());
    let new = around(new.map(|(_, sides)| *sides).collect());
    let (Some(old), Some(new)) = (old, new) else {
        return Ok(());
    };
    let middle = |[min, max]: [[f64; 3]; 2], axis: usize| (min[axis] + max[axis]) / 2.;
    let beside = json!({
        "occurrence": occurrence,
        "space": "world",
        "translate": [
            old[1][0] + ASSEMBLY_GAP - new[0][0],
            middle(old, 1) - middle(new, 1),
            old[0][2] - new[0][2],
        ],
    });
    execute(requests, "occurrence.move", beside)
        .await?
        .into_result()?;
    Ok(())
}

/// Every drive is a step to undo. While a person drags, each one takes the
/// place of the last, but only if nothing else happened in between.
async fn drive_joint(
    requests: &Requests,
    mut arguments: Value,
    last_drive: &Mutex<Option<u64>>,
) -> Result<String> {
    let is_same_drag = arguments
        .as_object_mut()
        .and_then(|arguments| arguments.remove("is_same_drag"))
        == Some(Value::Bool(true));
    let before = inspect(requests).await?;
    let mut undo_depth = before.undo;
    let last = last_drive.lock().take();
    if is_same_drag && last == Some(before.revision) {
        mcp::call(requests, "undo", json!({}))
            .await?
            .into_result()?;
        undo_depth = undo_depth.saturating_sub(1);
    }
    let reply = execute(requests, "joint.drive", arguments)
        .await?
        .into_result()?;
    let after = inspect(requests).await?;
    *last_drive.lock() = (after.undo > undo_depth).then_some(after.revision);
    Ok(reply)
}

fn execute(
    requests: &Requests,
    command: &str,
    parameters: Value,
) -> BoxFuture<'static, Result<mcp::ToolReply>> {
    let arguments = json!({ "command": command, "params": parameters });
    mcp::call(requests, "execute", arguments)
}
