use std::collections::BTreeMap;

use db::kvp::KeyValueStore;
use engineering_workbench::{BillSource, BuiltDesign, open_project_bill};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, TomlError, value};
use ui::Disclosure;

use super::*;

const PROJECT_EXTENSION: &str = "zee";
const PROJECT_HEADER: &str = "\
# A Zee project. It lists the designs that Zee shows above the files.
# Zee groups new files by their names. What is listed here goes before that,
# so list a file to move it to another design. No file is moved on disk.
# The parts list counts each design once, or as often as its quantity says.
";
const QUANTITY: &str = "quantity";
/// Remembers, with the path of a folder, that a person wants no project there.
const OFFER_KEY: &str = "zee-project-offer-";
/// Folders with a lot of code change often, and designs lie near the top.
const OFFER_SEARCH: usize = 2000;
/// What the engines write beside a design, for other programs.
const EXPORT_EXTENSIONS: [&str; 14] = [
    "stl", "3mf", "obj", "iges", "igs", "pdf", "dxf", "svg", "png", "gif", "csv", "zip", "c", "py",
];
/// Ends the name of a list of parts, with what it can be a list of.
const BILL_SUFFIXES: [(&str, &[&str]); 2] = [
    ("-electrical-bom", &["kicad_sch", "kicad_pcb"]),
    ("-mechanical-bom", &["sc"]),
];
/// Ends the name of the solid model that Zee makes of a circuit board.
const BOARD_MODEL_SUFFIX: &str = "-3d";

/// Files that belong together, such as a circuit, its board, and its case.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct DesignFiles {
    pub(super) name: String,
    pub(super) files: Vec<Arc<RelPath>>,
}

/// The project file of a folder.
pub(super) struct ZeeProject {
    path: ProjectPath,
    /// The content that was read last, or why it could not be.
    listed: Result<Listed, SharedString>,
    designs: Vec<DesignFiles>,
    is_closed: bool,
    closed_designs: HashSet<String>,
    /// Whether the plain list of files shows below the designs.
    shows_files: bool,
    _load: Task<()>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Listed {
    name: Option<String>,
    designs: Vec<DesignFiles>,
    /// How many of a design one product has, if it is not one.
    quantities: BTreeMap<String, usize>,
}

impl ZeeProject {
    fn name(&self) -> String {
        let listed = self.listed.as_ref().ok();
        let name = listed.and_then(|listed| listed.name.clone());
        name.unwrap_or_else(|| {
            let stem = self.path.path.file_stem();
            stem.unwrap_or_default().to_owned()
        })
    }

    #[cfg(test)]
    pub(super) fn designs(&self) -> &[DesignFiles] {
        &self.designs
    }
}

fn read_project(text: &str) -> Result<Listed> {
    let document: DocumentMut = text.parse().map_err(|error: TomlError| {
        let before = error.span().and_then(|span| text.get(..span.start));
        let line = before.map_or(1, |before| before.matches('\n').count() + 1);
        anyhow::anyhow!("Line {line} can't be read: {}.", error.message().trim())
    })?;
    let name = document.get("name").and_then(Item::as_str);
    let mut listed = Listed {
        name: name.map(str::to_owned),
        ..Listed::default()
    };
    let designs = document.get("design").and_then(Item::as_array_of_tables);
    for design in designs.into_iter().flatten() {
        let name = design.get("name").and_then(Item::as_str);
        let name = name.context("A design has no name.")?.to_owned();
        if let Some(quantity) = design.get(QUANTITY) {
            let quantity = quantity.as_integer();
            let quantity = quantity.and_then(|quantity| usize::try_from(quantity).ok());
            let quantity = quantity
                .with_context(|| format!("The quantity of “{name}” is not a whole number."))?;
            listed.quantities.insert(name.clone(), quantity);
        }
        let files = design.get("files").and_then(Item::as_array);
        let files = files.into_iter().flatten().map(|file| {
            let file = file.as_str().context("A file is not a text.")?;
            Ok(RelPath::from_unix_str(file)?.into_arc())
        });
        listed.designs.push(DesignFiles {
            name,
            files: files.collect::<Result<_>>()?,
        });
    }
    Ok(listed)
}

/// Lists a file under a design, or under none to leave it to its name. Keeps
/// everything else that a person wrote.
fn with_file_in(text: &str, file: &RelPath, design: Option<&str>) -> Result<String> {
    let mut document: DocumentMut = text.parse()?;
    let designs = listed_designs(&mut document)?;
    for table in designs.iter_mut() {
        if let Some(files) = table.get_mut("files").and_then(Item::as_array_mut) {
            files.retain(|listed| listed.as_str() != Some(file.as_unix_str()));
        }
    }
    if let Some(design) = design {
        table_of(designs, design)?
            .entry("files")
            .or_insert_with(|| value(Array::new()))
            .as_array_mut()
            .context("The files of a design are not a list.")?
            .push(file.as_unix_str());
    }
    Ok(document.to_string())
}

fn with_quantity(text: &str, design: &str, quantity: usize) -> Result<String> {
    let mut document: DocumentMut = text.parse()?;
    let table = table_of(listed_designs(&mut document)?, design)?;
    if quantity == 1 {
        table.remove(QUANTITY);
    } else if let Some(Item::Value(known)) = table.get_mut(QUANTITY) {
        // A comment behind the number is a person's, so it stays.
        let decor = known.decor().clone();
        *known = i64::try_from(quantity)?.into();
        *known.decor_mut() = decor;
    } else {
        table.insert(QUANTITY, value(i64::try_from(quantity)?));
    }
    Ok(document.to_string())
}

fn listed_designs(document: &mut DocumentMut) -> Result<&mut ArrayOfTables> {
    if document.get("design").is_none() {
        document.insert("design", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    document
        .get_mut("design")
        .and_then(Item::as_array_of_tables_mut)
        .context("“design” is not a list of designs.")
}

/// The entry of a design, which is added if there is none.
fn table_of<'a>(designs: &'a mut ArrayOfTables, design: &str) -> Result<&'a mut Table> {
    let is_wanted = |table: &Table| table.get("name").and_then(Item::as_str) == Some(design);
    if !designs.iter().any(is_wanted) {
        let mut table = Table::new();
        table.insert("name", value(design));
        designs.push(table);
    }
    designs
        .iter_mut()
        .find(|table| is_wanted(table))
        .context("the design was not added")
}

/// Follows a file or folder that got another name.
fn with_renamed(text: &str, old: &RelPath, new: &RelPath) -> Result<Option<String>> {
    let mut document: DocumentMut = text.parse()?;
    let designs = document.get_mut("design");
    let designs = designs.and_then(Item::as_array_of_tables_mut);
    let mut has_changed = false;
    for table in designs.into_iter().flat_map(ArrayOfTables::iter_mut) {
        let Some(files) = table.get_mut("files").and_then(Item::as_array_mut) else {
            continue;
        };
        for file in files.iter_mut() {
            let path = file.as_str().map(RelPath::from_unix_str);
            let Some(Ok(path)) = path else {
                continue;
            };
            let Ok(rest) = path.strip_prefix(old) else {
                continue;
            };
            let renamed = if rest.is_empty() {
                new.to_rel_path_buf()
            } else {
                new.join(rest)
            };
            // The layout of the list is a person's, so it stays.
            let decor = file.decor().clone();
            *file = renamed.as_unix_str().into();
            *file.decor_mut() = decor;
            has_changed = true;
        }
    }
    Ok(has_changed.then(|| document.to_string()))
}

fn has_extension(file: &RelPath, extensions: &[&str]) -> bool {
    file.extension().is_some_and(|extension| {
        let mut extensions = extensions.iter();
        extensions.any(|known| known.eq_ignore_ascii_case(extension))
    })
}

fn folder(file: &RelPath) -> &RelPath {
    file.parent().unwrap_or(RelPath::empty())
}

/// Sorts the files of a project into designs: first as the project file says,
/// then by name. All schematics and boards of one KiCad project are one design.
fn group(
    listed: &[DesignFiles],
    files: &[Arc<RelPath>],
    is_design: impl Fn(&RelPath) -> bool,
) -> Vec<DesignFiles> {
    let mut designs: Vec<_> = listed
        .iter()
        .map(|design| DesignFiles {
            name: design.name.clone(),
            files: design
                .files
                .iter()
                .filter(|file| files.contains(file))
                .cloned()
                .collect(),
        })
        .collect();
    let is_listed = |file: &Arc<RelPath>| listed.iter().any(|design| design.files.contains(file));

    let mut boards: BTreeMap<&RelPath, Vec<&str>> = BTreeMap::new();
    for file in files {
        if has_extension(file, &["kicad_pro"]) {
            let names = boards.entry(folder(file)).or_default();
            names.extend(file.file_stem());
        }
    }
    let name = |file: &RelPath| -> String {
        let stem = file.file_stem().unwrap_or_default();
        if has_extension(file, &["kicad_sch", "kicad_pcb"])
            && let Some(names) = boards.get(folder(file))
            && !names.contains(&stem)
            && let [only] = names.as_slice()
        {
            return (*only).to_owned();
        }
        stem.strip_suffix(BOARD_MODEL_SUFFIX)
            .unwrap_or(stem)
            .to_owned()
    };

    let mut loose: Vec<_> = files
        .iter()
        .filter(|file| !is_listed(file) && is_design(file))
        .collect();
    // A design starts with the file that is closest to the root.
    loose.sort_by_key(|file| (file.components().count(), (*file).clone()));
    for file in loose {
        let name = name(file);
        // The same name in two unrelated folders is a coincidence.
        let is_near = |design: &DesignFiles| {
            design.files.is_empty()
                || design.files.iter().any(|other| {
                    let (folder, other) = (folder(file), folder(other));
                    folder.starts_with(other) || other.starts_with(folder)
                })
        };
        let found = designs
            .iter_mut()
            .find(|design| design.name.eq_ignore_ascii_case(&name) && is_near(design));
        match found {
            Some(design) => design.files.push(file.clone()),
            None => designs.push(DesignFiles {
                name,
                files: vec![file.clone()],
            }),
        }
    }

    for file in files {
        if is_listed(file) || is_design(file) || !has_extension(file, &EXPORT_EXTENSIONS) {
            continue;
        }
        let stem = file.file_stem().unwrap_or_default();
        // A list of parts is named after its design.
        let bill = BILL_SUFFIXES
            .iter()
            .find_map(|(suffix, sources)| Some((stem.strip_suffix(suffix)?, *sources)));
        // The files for a board house are named after the board and the house.
        let is_fabrication = stem.ends_with("-gerbers");
        let made_from = designs.iter().position(|design| {
            design.files.iter().any(|source| {
                let source_name = source.file_stem().unwrap_or_default();
                let is_named = if is_fabrication {
                    has_extension(source, &["kicad_pcb"])
                        && stem
                            .strip_prefix(source_name)
                            .is_some_and(|rest| rest.starts_with('-'))
                        && folder(file).starts_with(folder(source))
                } else if let Some((name, sources)) = bill {
                    name == source_name
                        && has_extension(source, sources)
                        && folder(file).parent() == Some(folder(source))
                } else {
                    stem == source_name && folder(file) == folder(source)
                };
                is_named && is_design(source)
            })
        });
        if let Some(design) = made_from.and_then(|index| designs.get_mut(index)) {
            design.files.push(file.clone());
        }
    }
    for design in &mut designs {
        design
            .files
            .sort_by_key(|file| (!is_design(file), file.components().count(), file.clone()));
    }
    designs
}

/// The files of a folder that a person can have made. What starts with a dot
/// is a backup or belongs to a tool.
fn project_files(worktree: &Worktree) -> Vec<Arc<RelPath>> {
    let files = worktree.files(true, 0).map(|file| file.path.clone());
    files
        .filter(|file| !file.components().any(|part| part.starts_with('.')))
        .collect()
}

fn design_workbench(file: &RelPath, cx: &App) -> Option<WorkbenchKind> {
    let kinds = WorkbenchKind::all_for_path(file, cx);
    kinds
        .into_iter()
        .find(|kind| *kind != WorkbenchKind::Programming)
}

impl ProjectPanel {
    pub(super) fn zee_project(&self, worktree: WorktreeId) -> Option<&ZeeProject> {
        self.zee_projects.get(&worktree)
    }

    /// The plain list of files gives way to the designs, unless a person wants
    /// it, or a folder has no project file.
    pub(super) fn shows_file_list(&self, cx: &App) -> bool {
        let is_naming = self.state.edit_state.is_some();
        let mut worktrees = self.project.read(cx).visible_worktrees(cx);
        is_naming
            || worktrees.any(|worktree| {
                let project = self.zee_project(worktree.read(cx).id());
                project.is_none_or(|project| project.shows_files || project.listed.is_err())
            })
    }

    /// Opens the list of files for a file that no design may have.
    pub(super) fn show_revealed(&mut self, entry: ProjectEntryId, cx: &mut Context<Self>) {
        let Some(path) = self.project.read(cx).path_for_entry(entry, cx) else {
            return;
        };
        if let Some(project) = self.zee_projects.get_mut(&path.worktree_id) {
            let mut files = project.designs.iter().flat_map(|design| &design.files);
            project.shows_files |= !files.any(|file| *file == path.path);
            cx.notify();
        }
    }

    /// The first folder that holds designs but has no project file.
    fn folder_to_offer(&self, cx: &App) -> Option<(WorktreeId, String)> {
        let project = self.project.read(cx);
        if project.is_read_only(cx) || !project.is_local() {
            return None;
        }
        project.visible_worktrees(cx).find_map(|worktree| {
            let worktree = worktree.read(cx);
            worktree.root_dir()?;
            let key = format!("{OFFER_KEY}{}", worktree.abs_path().display());
            if self.zee_project(worktree.id()).is_some() || self.refused_offers.contains(&key) {
                return None;
            }
            let mut files = worktree.files(false, 0).take(OFFER_SEARCH);
            let has_design = files.any(|file| design_workbench(&file.path, cx).is_some());
            has_design.then(|| (worktree.id(), key))
        })
    }

    fn update_offer(&mut self, cx: &mut Context<Self>) {
        let store = KeyValueStore::global(cx);
        while let Some((id, key)) = self.folder_to_offer(cx) {
            let is_shown = self.offer.as_ref().is_some_and(|(_, shown)| *shown == key);
            if is_shown {
                return;
            }
            match store.read_kvp(&key) {
                Ok(None) => {
                    self.offer = Some((id, key));
                    return;
                }
                Ok(Some(_)) => {}
                Err(error) => log::error!("could not read whether to offer a project: {error:#}"),
            }
            self.refused_offers.insert(key);
        }
        self.offer = None;
    }

    pub(super) fn render_offer(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (id, key) = self.offer.clone()?;
        Some(
            h_flex()
                .debug_selector(|| "project-offer".into())
                .flex_none()
                .w_full()
                .p_1()
                .pl_2()
                .gap_1()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new("Group these files by design?")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .child(
                    Button::new("create-project", "Create Project")
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .tooltip(Tooltip::text(
                            "Adds a small .zee file. No file is moved or changed.",
                        ))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.create_project_in(id, cx)),
                        ),
                )
                .child(
                    div().debug_selector(|| "refuse-offer".into()).child(
                        IconButton::new("refuse-offer", IconName::Close)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("Don't Ask Again for This Folder"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.refused_offers.insert(key.clone());
                                let store = KeyValueStore::global(cx);
                                let key = key.clone();
                                cx.background_spawn(async move {
                                    store.write_kvp(key, "refused".into()).await
                                })
                                .detach_and_log_err(cx);
                                this.update_offer(cx);
                                cx.notify();
                            })),
                    ),
                ),
        )
    }

    /// Reads the project files again, and sorts the files anew.
    pub(super) fn update_designs(&mut self, cx: &mut Context<Self>) {
        self.read_projects(cx);
        self.update_offer(cx);
    }

    fn read_projects(&mut self, cx: &mut Context<Self>) {
        let worktrees: Vec<_> = self.project.read(cx).visible_worktrees(cx).collect();
        let mut projects = std::mem::take(&mut self.zee_projects);
        for worktree in worktrees {
            let id = worktree.read(cx).id();
            let found = {
                let worktree = worktree.read(cx);
                let mut files = worktree.child_entries(RelPath::empty());
                files
                    .find(|entry| {
                        entry.is_file() && has_extension(&entry.path, &[PROJECT_EXTENSION])
                    })
                    .map(|entry| entry.path.clone())
            };
            let Some(path) = found else {
                continue;
            };
            let known = projects.remove(&id).filter(|known| known.path.path == path);
            let mut project = known.unwrap_or_else(|| ZeeProject {
                path: ProjectPath {
                    worktree_id: id,
                    path: path.clone(),
                },
                listed: Ok(Listed::default()),
                designs: Vec::new(),
                is_closed: false,
                closed_designs: HashSet::default(),
                shows_files: false,
                _load: Task::ready(()),
            });
            let content = worktree.update(cx, |worktree, cx| worktree.load_file(&path, cx));
            project._load = cx.spawn(async move |this, cx| {
                let listed = content
                    .await
                    .and_then(|content| read_project(&content.text.to_string()));
                let shown = this.update(cx, |this, cx| {
                    if let Some(project) = this.zee_projects.get_mut(&id) {
                        project.listed = listed.map_err(|error| format!("{error:#}").into());
                        this.sort_designs(id, cx);
                    }
                });
                if let Err(error) = shown {
                    log::debug!("the file list closed before the project was read: {error}");
                }
            });
            self.zee_projects.insert(id, project);
        }
    }

    fn sort_designs(&mut self, id: WorktreeId, cx: &mut Context<Self>) {
        let Some(worktree) = self.project.read(cx).worktree_for_id(id, cx) else {
            return;
        };
        let files = project_files(worktree.read(cx));
        let Some(project) = self.zee_projects.get_mut(&id) else {
            return;
        };
        // With a mistake in the file, the designs stay as they were.
        if let Ok(listed) = &project.listed {
            project.designs = group(&listed.designs, &files, |file| {
                design_workbench(file, cx).is_some()
            });
        }
        cx.notify();
    }

    /// Changes a project file through its buffer, so that an open tab follows.
    fn change_project_file(
        &mut self,
        id: WorktreeId,
        change: impl FnOnce(&str) -> Result<Option<String>> + 'static,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(path) = self.zee_project(id).map(|project| project.path.clone()) else {
            return Task::ready(Ok(()));
        };
        let project = self.project.clone();
        let buffer = project.update(cx, |project, cx| project.open_buffer(path, cx));
        cx.spawn(async move |_, cx| {
            let buffer = buffer.await?;
            let has_changed = buffer.update(cx, |buffer, cx| {
                anyhow::ensure!(
                    !buffer.is_dirty(),
                    "Save your changes to the project file first."
                );
                let text = change(&buffer.text())?;
                let has_changed = text.is_some();
                if let Some(text) = text {
                    buffer.set_text(text, cx);
                }
                Ok(has_changed)
            })?;
            if has_changed {
                let saved = project.update(cx, |project, cx| project.save_buffer(buffer, cx));
                saved.await?;
            }
            Ok(())
        })
    }

    fn report_project_error(&self, work: Task<Result<()>>, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        cx.spawn(async move |_, cx| {
            if let Err(error) = work.await {
                let shown = workspace.update(cx, |workspace, cx| workspace.show_error(error, cx));
                if let Err(closed) = shown {
                    log::debug!("the window closed before an error was shown: {closed}");
                }
            }
        })
        .detach();
    }

    pub(super) fn follow_rename(&mut self, old: &Path, new: &ProjectPath, cx: &mut Context<Self>) {
        let project = self.project.read(cx);
        let Some(old) = project.project_path_for_absolute_path(old, cx) else {
            return;
        };
        if old.worktree_id != new.worktree_id {
            return;
        }
        let is_listed = self
            .zee_project(old.worktree_id)
            .and_then(|project| project.listed.as_ref().ok())
            .is_some_and(|listed| {
                let mut files = listed.designs.iter().flat_map(|design| &design.files);
                files.any(|file| file.starts_with(&old.path))
            });
        if is_listed {
            let new = new.path.clone();
            let changed = self.change_project_file(
                old.worktree_id,
                move |text| with_renamed(text, &old.path, &new),
                cx,
            );
            self.report_project_error(changed, cx);
        }
    }

    pub(super) fn create_zee_project(
        &mut self,
        _: &NewZeeProject,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.selection.map(|selection| selection.worktree_id);
        let project = self.project.read(cx);
        let worktree = match selected {
            Some(id) => project.worktree_for_id(id, cx),
            None => project.visible_worktrees(cx).next(),
        };
        let Some(worktree) = worktree.filter(|it| it.read(cx).root_dir().is_some()) else {
            return;
        };
        let id = worktree.read(cx).id();
        self.create_project_in(id, cx);
    }

    fn create_project_in(&mut self, id: WorktreeId, cx: &mut Context<Self>) {
        let worktree = self.project.read(cx).worktree_for_id(id, cx);
        let Some(worktree) = worktree.filter(|_| self.zee_project(id).is_none()) else {
            return;
        };
        let name = worktree.read(cx).root_name_str().to_owned();
        let mut document = DocumentMut::new();
        document.insert("name", value(name.as_str()));
        let content = format!("{PROJECT_HEADER}\n{document}");
        let path = format!("{name}.{PROJECT_EXTENSION}");
        let created = cx.spawn(async move |_, cx| {
            let path = RelPath::from_unix_str(&path)?.into_arc();
            let created = worktree.update(cx, |worktree, cx| {
                worktree.create_entry(path, false, Some(content.into_bytes()), cx)
            });
            created.await?;
            Ok(())
        });
        self.report_project_error(created, cx);
    }

    /// The designs of a project with where their files are on disk.
    fn built_designs(&self, id: WorktreeId, cx: &App) -> Vec<BuiltDesign> {
        let worktree = self.project.read(cx).worktree_for_id(id, cx);
        let (Some(project), Some(worktree)) = (self.zee_project(id), worktree) else {
            return Vec::new();
        };
        let worktree = worktree.read(cx);
        let listed = project.listed.as_ref().ok();
        let quantity = |name: &str| listed?.quantities.get(name).copied();
        let designs = project.designs.iter().map(|design| {
            let files = design.files.iter().map(|file| worktree.absolutize(file));
            BuiltDesign {
                name: design.name.clone(),
                quantity: quantity(&design.name).unwrap_or(1),
                files: files.collect(),
            }
        });
        designs.collect()
    }

    pub(super) fn list_project_parts(
        &mut self,
        _: &ListProjectParts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.selection.map(|selection| selection.worktree_id);
        let selected = selected.filter(|id| self.zee_projects.contains_key(id));
        if let Some(id) = selected.or_else(|| self.zee_projects.keys().min().copied()) {
            self.open_bill(id, window, cx);
        }
    }

    fn open_bill(&mut self, id: WorktreeId, window: &mut Window, cx: &mut Context<Self>) {
        let worktree = self.project.read(cx).worktree_for_id(id, cx);
        let (Some(project), Some(worktree)) = (self.zee_project(id), worktree) else {
            return;
        };
        let (this, setter) = (cx.weak_entity(), cx.weak_entity());
        let source = BillSource {
            name: project.name().into(),
            worktree: id,
            folder: worktree.read(cx).abs_path().to_path_buf(),
            designs: Box::new(move |cx| {
                let designs = this.read_with(cx, |this, cx| this.built_designs(id, cx));
                designs.unwrap_or_default()
            }),
            set_quantity: Box::new(move |design, quantity, cx| {
                let change = move |text: &str| with_quantity(text, &design, quantity).map(Some);
                let changed =
                    setter.update(cx, |this, cx| this.change_project_file(id, change, cx));
                changed.unwrap_or_else(|error| Task::ready(Err(error)))
            }),
        };
        let opened = self.workspace.update(cx, |workspace, cx| {
            open_project_bill(source, workspace, window, cx);
        });
        if let Err(error) = opened {
            log::debug!("the window closed before the parts were listed: {error}");
        }
    }

    pub(super) fn can_move_to_design(&self, path: &ProjectPath) -> bool {
        let project = self.zee_project(path.worktree_id);
        project.is_some_and(|project| project.listed.is_ok() && project.path != *path)
    }

    /// Lets a person correct the design of a file.
    pub(super) fn add_design_menu(
        &self,
        menu: ContextMenu,
        path: &ProjectPath,
        this: WeakEntity<Self>,
    ) -> ContextMenu {
        let Some(project) = self.zee_project(path.worktree_id) else {
            return menu;
        };
        let Ok(listed) = &project.listed else {
            return menu;
        };
        let holds = |design: &&DesignFiles| design.files.contains(&path.path);
        let is_listed = listed.designs.iter().any(|design| holds(&design));
        let current = project.designs.iter().find(holds);
        let current = current.map(|design| design.name.clone());
        let names = project.designs.iter().map(|design| design.name.clone());
        let names: Vec<_> = names
            .filter(|name| Some(name) != current.as_ref())
            .collect();
        let own = path.path.file_stem().unwrap_or_default().to_owned();
        let own = Some(own).filter(|own| !names.contains(own) && Some(own) != current.as_ref());
        let path = path.clone();
        menu.submenu("Move to Design", move |menu, _, _| {
            let move_to = |design: Option<String>| {
                let (this, path) = (this.clone(), path.clone());
                move |_: &mut Window, cx: &mut App| {
                    let (path, design) = (path.clone(), design.clone());
                    let moved = this.update(cx, |this, cx| {
                        let change = move |text: &str| {
                            with_file_in(text, &path.path, design.as_deref()).map(Some)
                        };
                        let changed = this.change_project_file(path.worktree_id, change, cx);
                        this.report_project_error(changed, cx);
                    });
                    if let Err(error) = moved {
                        log::debug!("the file list closed before the choice: {error}");
                    }
                }
            };
            let menu = names.iter().fold(menu, |menu, name| {
                menu.entry(name.clone(), None, move_to(Some(name.clone())))
            });
            let menu = match &own {
                Some(own) => menu.separator().entry(
                    format!("New Design “{own}”"),
                    None,
                    move_to(Some(own.clone())),
                ),
                None => menu,
            };
            if is_listed {
                menu.entry("Group by Name", None, move_to(None))
            } else {
                menu
            }
        })
    }

    fn open_design_file(&mut self, path: ProjectPath, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = design_workbench(&path.path, cx) else {
            // An export is for other programs. Finder unpacks an archive that is
            // opened, which would leave a copy of the files beside it.
            let is_archive = has_extension(&path.path, &["zip"]);
            if let Some(path) = self.project.read(cx).absolute_path(&path, cx) {
                if is_archive {
                    cx.reveal_path(&path);
                } else {
                    cx.open_with_system(&path);
                }
            }
            return;
        };
        let opened = self.workspace.update(cx, |workspace, cx| {
            workspace
                .open_path_in_workbench(kind, path, window, cx)
                .detach_and_prompt_err("Failed to open file", window, cx, |_, _, _| None);
        });
        if let Err(error) = opened {
            log::debug!("the window closed before the file was opened: {error}");
        }
    }

    pub(super) fn render_designs(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.zee_projects.is_empty() {
            return None;
        }
        let mut projects: Vec<_> = self.zee_projects.iter().collect();
        projects.sort_by_key(|(id, _)| **id);
        let mut rows = Vec::new();
        for (id, project) in projects {
            self.render_zee_project(*id, project, &mut rows, cx);
        }
        Some(
            v_flex()
                .id("designs")
                .debug_selector(|| "designs".into())
                .w_full()
                .overflow_y_scroll()
                .pb_1()
                .map(|designs| {
                    if self.shows_file_list(cx) {
                        designs
                            .flex_none()
                            .max_h(relative(0.5))
                            .border_b_1()
                            .border_color(cx.theme().colors().border_variant)
                    } else {
                        designs.max_h_full()
                    }
                })
                .children(rows),
        )
    }

    fn render_zee_project(
        &self,
        id: WorktreeId,
        project: &ZeeProject,
        rows: &mut Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) {
        let row = |name: String, depth: f32| {
            let selector = name.clone();
            h_flex()
                .id(SharedString::from(name))
                .debug_selector(move || selector)
                .w_full()
                .h_6()
                .pl(rems(0.25 + depth * 0.75))
                .pr_1()
                .gap_1()
                .cursor_pointer()
                .hover(|row| row.bg(cx.theme().colors().ghost_element_hover))
        };
        let name = project.name();
        let key = format!("zee-project-{id}");
        rows.push(
            row(key.clone(), 0.)
                .child(Disclosure::new(key, !project.is_closed))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Label::new(name).single_line()),
                )
                .child(
                    div().debug_selector(|| "project-parts".into()).child(
                        IconButton::new("project-parts", IconName::ListTree)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("Bill of Materials"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_bill(id, window, cx);
                            })),
                    ),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(project) = this.zee_projects.get_mut(&id) {
                        project.is_closed = !project.is_closed;
                        cx.notify();
                    }
                }))
                .into_any_element(),
        );
        if project.is_closed {
            return;
        }
        if let Err(error) = &project.listed {
            let text = format!("The project file has a mistake. {error}");
            let text = Label::new(text).size(LabelSize::Small).color(Color::Error);
            rows.push(div().px_2().child(text).into_any_element());
        }
        if project.designs.is_empty() && project.listed.is_ok() {
            let text = Label::new("No designs yet")
                .size(LabelSize::Small)
                .color(Color::Muted);
            rows.push(div().px_2().child(text).into_any_element());
        }
        for (index, design) in project.designs.iter().enumerate() {
            let is_open = !project.closed_designs.contains(&design.name);
            let name = design.name.clone();
            let key = format!("design-{id}-{index}");
            rows.push(
                row(key.clone(), 1.)
                    .child(Disclosure::new(key, is_open))
                    .child(Label::new(name.clone()).single_line())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(project) = this.zee_projects.get_mut(&id) {
                            if !project.closed_designs.remove(&name) {
                                project.closed_designs.insert(name.clone());
                            }
                            cx.notify();
                        }
                    }))
                    .into_any_element(),
            );
            if !is_open {
                continue;
            }
            for file in &design.files {
                let path = ProjectPath {
                    worktree_id: id,
                    path: file.clone(),
                };
                let is_export = design_workbench(file, cx).is_none();
                let name = file.file_name().unwrap_or_default().to_owned();
                let icon = FileIcons::get_icon(file.as_std_path(), cx);
                let full_path = SharedString::from(file.as_unix_str().to_owned());
                let opened = path.clone();
                rows.push(
                    row(format!("design-file-{}", file.as_unix_str()), 3.)
                        .children(icon.map(|icon| {
                            Icon::from_path(icon)
                                .size(IconSize::Small)
                                .color(Color::Muted)
                        }))
                        .child(
                            Label::new(name)
                                .size(LabelSize::Small)
                                .single_line()
                                .when(is_export, |label| label.color(Color::Muted)),
                        )
                        .tooltip(Tooltip::text(full_path))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_design_file(opened.clone(), window, cx);
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                let entry = this.project.read(cx).entry_for_path(&path, cx);
                                if let Some(entry) = entry.map(|entry| entry.id) {
                                    this.marked_entries.clear();
                                    this.deploy_context_menu(
                                        ContextMenuPlacement::AtMouse(event.position),
                                        entry,
                                        window,
                                        cx,
                                    );
                                }
                            }),
                        )
                        .into_any_element(),
                );
            }
        }
        let key = format!("all-files-{id}");
        rows.push(
            row(key.clone(), 0.)
                .mt_1()
                .child(Disclosure::new(key, project.shows_files))
                .child(Label::new("All Files").color(Color::Muted).single_line())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(project) = this.zee_projects.get_mut(&id) {
                        project.shows_files = !project.shows_files;
                        cx.notify();
                    }
                }))
                .into_any_element(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(files: &[&str]) -> Vec<Arc<RelPath>> {
        let paths = files
            .iter()
            .map(|file| RelPath::from_unix_str(*file).unwrap());
        paths.map(RelPath::into_arc).collect()
    }

    fn grouped(listed: &[DesignFiles], files: &[&str]) -> Vec<(String, Vec<String>)> {
        let is_design = |file: &RelPath| {
            has_extension(
                file,
                &["kicad_sch", "kicad_pcb", "sc", "circuit", "propeller"],
            )
        };
        let designs = group(listed, &paths(files), is_design).into_iter();
        let names = |files: Vec<Arc<RelPath>>| {
            let names = files.iter().map(|file| file.as_unix_str().to_owned());
            names.collect()
        };
        designs
            .map(|design| (design.name, names(design.files)))
            .collect()
    }

    fn design(name: &str, files: &[&str]) -> (String, Vec<String>) {
        let files = files.iter().map(|file| file.to_string());
        (name.into(), files.collect())
    }

    #[test]
    fn test_files_are_grouped_by_design() {
        let files = [
            "driver.circuit",
            "driver/driver.kicad_pro",
            "driver/driver.kicad_sch",
            "driver/power.kicad_sch",
            "driver/driver.kicad_pcb",
            "driver/driver-3d.sc",
            "driver/fab/jlcpcb/driver-jlcpcb-gerbers.zip",
            "driver/bom/jlcpcb/driver-jlcpcb-top.png",
            "driver/bom/driver-electrical-bom.csv",
            "bom/ship-mechanical-bom.csv",
            "ship.propeller",
            "ship.sc",
            "ship.stl",
            "old/ship.stl",
            "other/a/arm.sc",
            "other/b/arm.sc",
            "notes.pdf",
        ];
        assert_eq!(
            grouped(&[], &files),
            [
                design(
                    "driver",
                    &[
                        "driver.circuit",
                        "driver/driver-3d.sc",
                        "driver/driver.kicad_pcb",
                        "driver/driver.kicad_sch",
                        "driver/power.kicad_sch",
                        "driver/bom/driver-electrical-bom.csv",
                        "driver/fab/jlcpcb/driver-jlcpcb-gerbers.zip",
                    ]
                ),
                design(
                    "ship",
                    &[
                        "ship.propeller",
                        "ship.sc",
                        "ship.stl",
                        "bom/ship-mechanical-bom.csv",
                    ]
                ),
                design("arm", &["other/a/arm.sc"]),
                design("arm", &["other/b/arm.sc"]),
            ]
        );
    }

    #[test]
    fn test_the_project_file_goes_before_names() {
        let listed = read_project(
            "name = \"Boat\"\n[[design]]\nname = \"Drive\"\n\
             files = [\"ship.propeller\", \"gone.sc\", \"notes.pdf\"]\n",
        )
        .unwrap();
        assert_eq!(listed.name.as_deref(), Some("Boat"));
        assert_eq!(
            grouped(&listed.designs, &["notes.pdf", "ship.propeller", "ship.sc"]),
            [
                design("Drive", &["ship.propeller", "notes.pdf"]),
                design("ship", &["ship.sc"]),
            ]
        );
        assert!(read_project("[[design]]\nfiles = []").is_err());
        let mistake = read_project("name = \"Boat\"\n[[design]\n").err().unwrap();
        let mistake = mistake.to_string();
        assert!(mistake.starts_with("Line 2 can't be read: "), "{mistake}");
        assert!(!mistake.contains('|'), "{mistake}");
    }

    #[test]
    fn test_changes_keep_what_a_person_wrote() {
        let text = "# Mine\nname = \"Boat\"\n\n[[design]]\nname = \"Drive\" # fast\n\
                    files = [\n  \"parts/ship.sc\",\n]\n";
        let hull = RelPath::from_unix_str("hull.sc").unwrap();
        let moved = with_file_in(text, hull, Some("Hull")).unwrap();
        let moved = with_file_in(&moved, hull, Some("Drive")).unwrap();
        assert!(moved.starts_with("# Mine\nname = \"Boat\"\n"), "{moved}");
        assert!(moved.contains("name = \"Drive\" # fast"), "{moved}");
        let listed = read_project(&moved).unwrap();
        assert_eq!(
            listed.designs[0].files,
            paths(&["parts/ship.sc", "hull.sc"])
        );
        assert_eq!(listed.designs[1].files, paths(&[]));

        let [old, new] = ["parts", "ship"].map(|path| RelPath::from_unix_str(path).unwrap());
        let renamed = with_renamed(&moved, old, new).unwrap().unwrap();
        assert!(renamed.contains("\n  \"ship/ship.sc\""), "{renamed}");
        assert_eq!(with_renamed(&renamed, old, new).unwrap(), None);
        let four = with_quantity(&renamed, "Hull", 4).unwrap();
        let four = with_quantity(&four, "Mast", 2).unwrap();
        let quantities = read_project(&four).unwrap().quantities;
        assert_eq!(quantities, [("Hull".into(), 4), ("Mast".into(), 2)].into());
        let one = with_quantity(&four.replace("= 4", "= 4 # legs"), "Hull", 0).unwrap();
        assert!(one.contains("quantity = 0 # legs"), "{one}");
        let one = with_quantity(&one, "Hull", 1).unwrap();
        assert!(!one.contains("# legs"), "{one}");
        assert!(read_project("[[design]]\nname = \"a\"\nquantity = -1").is_err());
        let freed = with_file_in(&renamed, hull, None).unwrap();
        assert!(!freed.contains("hull.sc"), "{freed}");
    }
}
