//! One list of all parts of a project, over its solid models and its boards.
//! The same part counts once, wherever it is used.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
};

use anyhow::{Context as _, Result};
use engineering_engine::{
    kelvin::{Kelvin, ListedPart},
    solidcraft::{DesignParts, PartReader},
};
use gpui::{
    App, BackgroundExecutor, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, Task,
    WeakEntity, Window,
};
use project::{Project, WorktreeId};
use ui::{Tooltip, prelude::*};
use workspace::{Item, WorkbenchKind, Workspace, item::ItemEvent};

use crate::{BillLine, BillOfMaterials, require_trust};

const MODEL_EXTENSION: &str = "sc";
const BOARD_EXTENSIONS: [&str; 2] = ["kicad_sch", "kicad_pcb"];
/// Start the numbers of parts that any supplier has.
const STANDARDS: [&str; 9] = ["ISO", "DIN", "EN", "ANSI", "ASME", "BS", "JIS", "GB", "NF"];
const COLUMNS: [&str; 9] = [
    "Quantity",
    "Kind",
    "Name",
    "Part Number",
    "Description",
    "Material",
    "Finish",
    "Package",
    "Used In",
];
const MOST_OF_A_DESIGN: usize = 9999;

/// A design of the project, and how many of it one product has.
#[derive(Clone, Debug, PartialEq)]
pub struct BuiltDesign {
    pub name: String,
    pub quantity: usize,
    pub files: Vec<PathBuf>,
}

/// Where the list gets the designs from, and where it keeps their quantities.
pub struct BillSource {
    pub name: SharedString,
    pub worktree: WorktreeId,
    pub folder: PathBuf,
    pub designs: Box<dyn Fn(&App) -> Vec<BuiltDesign>>,
    pub set_quantity: Box<dyn Fn(String, usize, &mut App) -> Task<Result<()>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum PartKind {
    Standard,
    Electronic,
    Other,
}

impl PartKind {
    const ALL: [Self; 3] = [Self::Standard, Self::Electronic, Self::Other];

    fn title(self) -> &'static str {
        match self {
            Self::Standard => "Standard Parts",
            Self::Electronic => "Electronic Components",
            Self::Other => "Made and Other Parts",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Electronic => "Electronic",
            Self::Other => "Other",
        }
    }
}

/// Two parts are the same if all of this is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PartIdentity {
    kind: PartKind,
    name: String,
    part_number: String,
    material: String,
    finish: String,
    package: String,
    /// Two designs can use the same name for a part that they make.
    made_in: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Usage {
    count: usize,
    description: String,
    used_in: BTreeSet<String>,
}

/// What the files say, by where they are.
#[derive(Default)]
struct Contents {
    models: HashMap<PathBuf, DesignParts>,
    boards: HashMap<PathBuf, BoardParts>,
    notes: Vec<String>,
}

#[derive(Default)]
struct BoardParts {
    parts: Vec<ListedPart>,
    has_board: bool,
}

/// A file that has parts: a solid model, or the project file of a board.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum PartSource {
    Model(PathBuf),
    Board(PathBuf),
}

impl PartSource {
    fn of(file: &Path) -> Option<Self> {
        let extension = file.extension()?.to_str()?;
        if extension.eq_ignore_ascii_case(MODEL_EXTENSION) {
            return Some(Self::Model(whole_path(file)));
        }
        let is_board = BOARD_EXTENSIONS
            .iter()
            .any(|board| extension.eq_ignore_ascii_case(board));
        let project = is_board.then(|| Kelvin::project_file(file).ok()).flatten();
        project.map(|project| Self::Board(whole_path(&project)))
    }

    fn path(&self) -> &Path {
        match self {
            Self::Model(path) | Self::Board(path) => path,
        }
    }

    fn name(&self) -> String {
        file_stem(self.path())
    }
}

/// The engines and the project can name one file in two ways.
fn whole_path(file: &Path) -> PathBuf {
    file.canonicalize().unwrap_or_else(|_| file.to_owned())
}

fn file_stem(file: &Path) -> String {
    let stem = file.file_stem().unwrap_or_default();
    stem.to_string_lossy().into_owned()
}

fn is_standard(part_number: &str) -> bool {
    STANDARDS.iter().any(|standard| {
        let rest = part_number.strip_prefix(standard);
        rest.is_some_and(|rest| rest.starts_with(|next: char| !next.is_ascii_alphabetic()))
    })
}

/// Writes the value of a resistor, capacitor, or inductor in SI units, so that
/// 4k7, 4.7K, and 4700 are the same part. `None` if it says more than that.
fn si_value(references: &str, value: &str) -> Option<String> {
    let letters = references.trim_start();
    let end = letters.find(|next: char| !next.is_ascii_alphabetic())?;
    let (unit, spellings): (_, &[&str]) = match &letters[..end] {
        "R" => ("Ω", &["ohms", "ohm", "Ohms", "Ohm", "Ω", "Ω"]),
        "C" => ("F", &["F"]),
        "L" => ("H", &["H"]),
        _ => return None,
    };
    let value = value.trim();
    let bare = spellings
        .iter()
        .find_map(|spelling| value.strip_suffix(spelling));
    let has_unit = bare.is_some();
    let bare = bare.unwrap_or(value).trim_end();
    let split = bare.find(|next: char| !next.is_ascii_digit() && next != '.');
    let (digits, rest) = bare.split_at(split.unwrap_or(bare.len()));
    let mut rest = rest.trim_start().chars();
    let prefix = rest.next();
    let decimals = rest.as_str();
    let power = match (prefix, unit) {
        // Without a unit, a plain number of a capacitor can mean picofarads.
        (None, _) if has_unit || unit == "Ω" => 0,
        (Some('R'), "Ω") => 0,
        (Some('m'), _) => -3,
        (Some('k' | 'K'), "Ω") => 3,
        (Some('M'), "Ω") => 6,
        (Some('G'), "Ω") => 9,
        (Some('p'), "F" | "H") => -12,
        (Some('n'), "F" | "H") => -9,
        (Some('u' | 'µ' | 'μ'), _) => -6,
        _ => return None,
    };
    let number: f64 = if decimals.is_empty() {
        digits.parse().ok()?
    } else if !digits.contains('.') && decimals.chars().all(|digit| digit.is_ascii_digit()) {
        format!("{digits}.{decimals}").parse().ok()?
    } else {
        return None;
    };
    let base = number * 10f64.powi(power);
    const PREFIXES: [(i32, &str); 8] = [
        (9, "G"),
        (6, "M"),
        (3, "k"),
        (0, ""),
        (-3, "m"),
        (-6, "µ"),
        (-9, "n"),
        (-12, "p"),
    ];
    if base == 0. {
        return Some(format!("0 {unit}"));
    }
    // Rounding hides that 0.1 µF and 100 nF differ in their last binary digit.
    let shown = |power: i32| (base / 10f64.powi(power) * 1e6).round() / 1e6;
    let (power, prefix) = PREFIXES
        .into_iter()
        .find(|(power, _)| shown(*power) >= 1.)?;
    Some(format!("{} {prefix}{unit}", shown(power)))
}

/// Compares numbers inside of names by their value, so that M8 is before M10.
fn compare_names(one: &str, other: &str) -> Ordering {
    let (mut one, mut other) = (one, other);
    loop {
        let (Some(first), Some(second)) = (one.chars().next(), other.chars().next()) else {
            return one.len().cmp(&other.len());
        };
        if first.is_ascii_digit() && second.is_ascii_digit() {
            let number = |text: &str| {
                let end = text.find(|next: char| !next.is_ascii_digit());
                let end = end.unwrap_or(text.len());
                (text[..end].parse::<u64>().unwrap_or(u64::MAX), end)
            };
            let ((left, left_end), (right, right_end)) = (number(one), number(other));
            if left != right {
                return left.cmp(&right);
            }
            (one, other) = (&one[left_end..], &other[right_end..]);
        } else if first != second {
            return first.cmp(&second);
        } else {
            (one, other) = (&one[first.len_utf8()..], &other[second.len_utf8()..]);
        }
    }
}

async fn read_contents(
    folder: PathBuf,
    designs: Vec<BuiltDesign>,
    executor: BackgroundExecutor,
) -> Contents {
    let mut contents = Contents::default();
    let files = designs.iter().flat_map(|design| &design.files);
    let mut open: Vec<_> = files.filter_map(|file| PartSource::of(file)).collect();
    let mut seen = HashSet::new();
    let mut reader = None;
    let kelvin = Kelvin::locate();
    while let Some(source) = open.pop() {
        if !seen.insert(source.clone()) {
            continue;
        }
        let read = async {
            match &source {
                PartSource::Model(file) => {
                    if reader.is_none() {
                        reader = Some(PartReader::start(&whole_path(&folder), &executor).await?);
                    }
                    let reader = reader.as_ref().context("SolidCraft did not start")?;
                    let parts = reader.read(file).await?;
                    open.extend(
                        parts
                            .links
                            .iter()
                            .filter_map(|(link, _)| PartSource::of(link)),
                    );
                    contents.models.insert(file.clone(), parts);
                }
                PartSource::Board(project) => {
                    let schematic = project.with_extension("kicad_sch");
                    let board = BoardParts {
                        parts: kelvin.list_parts(&schematic).await?,
                        has_board: project.with_extension("kicad_pcb").is_file(),
                    };
                    contents.boards.insert(project.clone(), board);
                }
            }
            anyhow::Ok(())
        };
        if let Err(error) = read.await {
            let name = source.path().file_name().unwrap_or_default();
            let note = format!("{} is not counted. {error:#}", name.to_string_lossy());
            contents.notes.push(note);
        }
    }
    contents
}

/// The parts of one product, and what a person should know about the count.
#[derive(Default)]
struct ProjectList {
    parts: Vec<(PartIdentity, Usage)>,
    /// The designs that are not inside of another one, and those that are, with
    /// the names of what they are in.
    placed_in: Vec<(BuiltDesign, Vec<String>)>,
    notes: Vec<String>,
}

struct Counter<'a> {
    contents: &'a Contents,
    parts: HashMap<PartIdentity, Usage>,
    notes: BTreeSet<String>,
}

impl Counter<'_> {
    fn add(&mut self, identity: PartIdentity, count: usize, description: &str, used_in: &str) {
        let usage = self.parts.entry(identity).or_default();
        usage.count += count;
        if usage.description.is_empty() {
            usage.description = description.to_owned();
        }
        usage.used_in.insert(used_in.to_owned());
    }

    /// Adds what a source has, as often as it is used. `path` has the sources
    /// on the way there.
    fn count(&mut self, source: &PartSource, times: usize, path: &mut Vec<PartSource>) {
        if path.contains(source) {
            let note = format!("{} is inside of itself.", source.name());
            self.notes.insert(note);
            return;
        }
        let contents = self.contents;
        let name = source.name();
        match source {
            PartSource::Model(file) => {
                let Some(design) = contents.models.get(file) else {
                    return;
                };
                for part in &design.parts {
                    let is_standard = is_standard(&part.part_number);
                    let identity = PartIdentity {
                        kind: if is_standard {
                            PartKind::Standard
                        } else {
                            PartKind::Other
                        },
                        name: part.name.clone(),
                        part_number: part.part_number.clone(),
                        material: part.material.clone(),
                        finish: part.finish.clone(),
                        package: String::new(),
                        made_in: part.part_number.is_empty().then(|| file.clone()),
                    };
                    self.add(identity, part.count * times, &part.description, &name);
                }
                for missing in &design.missing {
                    let note = format!("{name} links to {missing}, which is missing.");
                    self.notes.insert(note);
                }
                path.push(source.clone());
                for (link, count) in &design.links {
                    if let Some(link) = PartSource::of(link) {
                        self.count(&link, count * times, path);
                    }
                }
                path.pop();
            }
            PartSource::Board(project) => {
                let Some(board) = contents.boards.get(project) else {
                    return;
                };
                if board.has_board {
                    let identity = PartIdentity {
                        kind: PartKind::Other,
                        name: format!("{name} circuit board"),
                        part_number: String::new(),
                        material: String::new(),
                        finish: String::new(),
                        package: String::new(),
                        made_in: Some(project.clone()),
                    };
                    self.add(identity, times, "Bare board, without its parts", &name);
                }
                for part in board.parts.iter().filter(|part| !part.is_left_out) {
                    // The name of the library says little about the part.
                    let package = part.footprint.rsplit(':').next().unwrap_or_default();
                    let value = si_value(&part.references, &part.value);
                    let value = value.unwrap_or_else(|| part.value.clone());
                    let number = format!("{} {}", part.manufacturer, part.part_number);
                    let identity = PartIdentity {
                        kind: PartKind::Electronic,
                        name: if value.is_empty() {
                            part.references.clone()
                        } else {
                            value
                        },
                        part_number: number.trim().to_owned(),
                        material: String::new(),
                        finish: String::new(),
                        package: package.to_owned(),
                        made_in: None,
                    };
                    self.add(identity, part.count * times, &part.description, &name);
                }
            }
        }
    }
}

fn count_parts(designs: &[BuiltDesign], contents: &Contents) -> ProjectList {
    let mut users: BTreeMap<PartSource, BTreeSet<String>> = BTreeMap::new();
    for (file, design) in &contents.models {
        for (link, _) in &design.links {
            if let Some(link) = PartSource::of(link).filter(|link| link.path() != file) {
                users.entry(link).or_default().insert(file_stem(file));
            }
        }
    }
    let mut counter = Counter {
        contents,
        parts: HashMap::new(),
        notes: contents.notes.iter().cloned().collect(),
    };
    let mut list = ProjectList::default();
    for design in designs {
        let sources: BTreeSet<_> = design
            .files
            .iter()
            .filter_map(|file| PartSource::of(file))
            .collect();
        if sources.is_empty() {
            continue;
        }
        let (inside, own): (Vec<_>, Vec<_>) = sources
            .iter()
            .partition(|source| users.contains_key(source));
        for source in &own {
            counter.count(source, design.quantity, &mut Vec::new());
        }
        let users = inside
            .into_iter()
            .filter(|_| own.is_empty())
            .filter_map(|source| users.get(source))
            .flatten();
        let users: BTreeSet<_> = users.cloned().collect();
        list.placed_in
            .push((design.clone(), users.into_iter().collect()));
    }
    if counter.parts.keys().any(|part| {
        part.kind == PartKind::Electronic && part.package.is_empty() && part.part_number.is_empty()
    }) {
        let note = "Some electronic components have no footprint yet, so the same value can \
                    stand on more than one line.";
        counter.notes.insert(note.into());
    }
    list.notes = counter.notes.into_iter().collect();
    list.parts = counter
        .parts
        .into_iter()
        .filter(|(_, usage)| usage.count > 0)
        .collect();
    list.parts.sort_by(|(one, _), (other, _)| {
        let key = |part: &PartIdentity| (part.kind, part.package.clone(), part.made_in.clone());
        one.kind
            .cmp(&other.kind)
            .then_with(|| compare_names(&one.name, &other.name))
            .then_with(|| compare_names(&one.part_number, &other.part_number))
            .then_with(|| one.material.cmp(&other.material))
            .then_with(|| key(one).cmp(&key(other)))
    });
    list
}

fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

impl ProjectList {
    fn count(&self, kind: PartKind) -> usize {
        let parts = self.parts.iter().filter(|(part, _)| part.kind == kind);
        parts.map(|(_, usage)| usage.count).sum()
    }

    fn summary(&self) -> String {
        let total: usize = PartKind::ALL.iter().map(|kind| self.count(*kind)).sum();
        format!(
            "{} of {}",
            counted(total, "part", "parts"),
            counted(self.parts.len(), "kind", "kinds")
        )
    }

    fn bill(&self) -> BillOfMaterials {
        let lines = self.parts.iter().map(|(part, usage)| {
            let used_in: Vec<_> = usage.used_in.iter().map(String::as_str).collect();
            BillLine {
                count: usage.count,
                name: part.name.clone().into(),
                details: Vec::new(),
                values: vec![
                    usage.count.to_string(),
                    part.kind.name().into(),
                    part.name.clone(),
                    part.part_number.clone(),
                    usage.description.clone(),
                    part.material.clone(),
                    part.finish.clone(),
                    part.package.clone(),
                    used_in.join(", "),
                ],
            }
        });
        BillOfMaterials {
            kind: "project",
            columns: COLUMNS.to_vec(),
            lines: lines.collect(),
            summary: self.summary().into(),
            notes: self.notes.iter().map(|note| note.clone().into()).collect(),
        }
    }
}

/// The tab with the parts of a project.
pub struct ProjectBill {
    source: Rc<BillSource>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    designs: Vec<BuiltDesign>,
    contents: Contents,
    list: ProjectList,
    error: Option<SharedString>,
    exported: Option<PathBuf>,
    is_reading: bool,
    /// Quantities that are not in the project file yet.
    unsaved: BTreeMap<String, usize>,
    is_saving: bool,
    _read: Task<()>,
}

/// Shows the parts of a project in a tab, or reads them again if there is one.
pub fn open_project_bill(
    source: BillSource,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<ProjectBill> {
    let open = workspace
        .items_of_type::<ProjectBill>(cx)
        .find(|bill| bill.read(cx).source.worktree == source.worktree);
    if let Some(bill) = open {
        workspace.activate_item(&bill, true, true, window, cx);
        bill.update(cx, |bill, cx| bill.read_again(cx));
        return bill;
    }
    let project = workspace.project().clone();
    let bill = cx.new(|cx| ProjectBill::new(source, project, cx));
    workspace.add_item_to_active_pane(Box::new(bill.clone()), None, true, window, cx);
    bill
}

impl ProjectBill {
    fn new(source: BillSource, project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            source: Rc::new(source),
            project,
            focus_handle: cx.focus_handle(),
            designs: Vec::new(),
            contents: Contents::default(),
            list: ProjectList::default(),
            error: None,
            exported: None,
            is_reading: false,
            unsaved: BTreeMap::new(),
            is_saving: false,
            _read: Task::ready(()),
        };
        // The project panel opens the tab while it is being changed itself.
        this._read = cx.spawn(async move |this, cx| {
            if let Err(error) = this.update(cx, |this, cx| this.read_again(cx)) {
                log::debug!("the list closed before it was read: {error}");
            }
        });
        this
    }

    fn read_again(&mut self, cx: &mut Context<Self>) {
        let worktree = self.source.worktree;
        let trusted = require_trust(&self.project, worktree, WorkbenchKind::MechanicalCad, cx);
        if let Err(error) = trusted {
            self.error = Some(error.to_string().into());
            cx.notify();
            return;
        }
        self.error = None;
        self.exported = None;
        self.is_reading = true;
        cx.notify();
        let source = self.source.clone();
        let executor = cx.background_executor().clone();
        self._read = cx.spawn(async move |this, cx| {
            let designs = cx.update(|cx| (source.designs)(cx));
            let reading = read_contents(source.folder.clone(), designs.clone(), executor);
            let contents = cx.background_spawn(reading).await;
            let shown = this.update(cx, |this, cx| {
                this.is_reading = false;
                this.designs = designs;
                for design in &mut this.designs {
                    if let Some(quantity) = this.unsaved.get(&design.name) {
                        design.quantity = *quantity;
                    }
                }
                this.contents = contents;
                this.list = count_parts(&this.designs, &this.contents);
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the list closed before it was read: {error}");
            }
        });
    }

    fn set_quantity(&mut self, name: &str, quantity: usize, cx: &mut Context<Self>) {
        for design in self.designs.iter_mut().filter(|it| it.name == name) {
            design.quantity = quantity;
        }
        self.list = count_parts(&self.designs, &self.contents);
        self.exported = None;
        self.unsaved.insert(name.to_owned(), quantity);
        self.save_quantities(cx);
        cx.notify();
    }

    /// Writes one quantity after another, as each changes the same file.
    fn save_quantities(&mut self, cx: &mut Context<Self>) {
        if self.is_saving {
            return;
        }
        self.is_saving = true;
        let source = self.source.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            loop {
                let next = this.update(cx, |this, _| {
                    let next = this.unsaved.pop_first();
                    this.is_saving = next.is_some();
                    next
                });
                let Ok(Some((name, quantity))) = next else {
                    return;
                };
                let saved = cx.update(|cx| (source.set_quantity)(name, quantity, cx));
                if let Err(error) = saved.await {
                    let shown = this.update(cx, |this, cx| {
                        this.error = Some(format!("{error:#}").into());
                        cx.notify();
                    });
                    if shown.is_err() {
                        log::warn!("a quantity was not saved: {error:#}");
                    }
                }
            }
        })
        .detach();
    }

    fn export(&mut self, cx: &mut Context<Self>) {
        let name = self.source.name.replace(['/', ':'], "-");
        let written = self
            .list
            .bill()
            .write_beside(&self.source.folder.join(format!("{name}.zee")));
        match written {
            Ok(path) => self.exported = Some(path),
            Err(error) => self.error = Some(format!("{error:#}").into()),
        }
        cx.notify();
    }

    fn render_designs(&self, cx: &Context<Self>) -> impl IntoElement {
        let rows = self
            .list
            .placed_in
            .iter()
            .enumerate()
            .map(|(index, (design, users))| {
                let step = |id: &'static str, icon, tip, quantity: Option<usize>| {
                    let name = design.name.clone();
                    let selector = format!("{id}-{name}");
                    let button = IconButton::new((id, index), icon)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(tip))
                        .disabled(quantity.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(quantity) = quantity {
                                this.set_quantity(&name, quantity, cx);
                            }
                        }));
                    div().debug_selector(move || selector).child(button)
                };
                let count = design.quantity;
                let more = Some(count + 1).filter(|count| *count <= MOST_OF_A_DESIGN);
                h_flex()
                    .h_7()
                    .gap_2()
                    .child(
                        div()
                            .w_48()
                            .child(Label::new(design.name.clone()).truncate()),
                    )
                    .map(|row| {
                        if users.is_empty() {
                            row.child(step(
                                "fewer",
                                IconName::Dash,
                                "One Less",
                                count.checked_sub(1),
                            ))
                            .child(
                                h_flex()
                                    .w_10()
                                    .justify_center()
                                    .child(Label::new(count.to_string())),
                            )
                            .child(step(
                                "more",
                                IconName::Plus,
                                "One More",
                                more,
                            ))
                        } else {
                            let users = format!("Counted in {}", users.join(", "));
                            row.child(Label::new(users).color(Color::Muted))
                        }
                    })
            });
        v_flex()
            .child(Label::new("Designs in One Product").color(Color::Muted))
            .children(rows)
    }

    fn render_parts(&self, kind: PartKind, cx: &App) -> Option<impl IntoElement> {
        let parts = self.list.parts.iter().filter(|(part, _)| part.kind == kind);
        let border = cx.theme().colors().border_variant;
        let rows: Vec<_> = parts
            .map(|(part, usage)| {
                let details = [
                    part.part_number.as_str(),
                    part.package.as_str(),
                    part.material.as_str(),
                    part.finish.as_str(),
                ];
                let mut details: Vec<_> = details
                    .into_iter()
                    .filter(|text| !text.is_empty())
                    .collect();
                if details.is_empty() && !usage.description.is_empty() {
                    details.push(&usage.description);
                }
                let used_in: Vec<_> = usage.used_in.iter().map(String::as_str).collect();
                let used_in = used_in.join(", ");
                h_flex()
                    .py_1()
                    .gap_3()
                    .items_start()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .w_16()
                            .flex_none()
                            .justify_end()
                            .child(Label::new(format!("{} ×", usage.count))),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(part.name.clone()))
                            .when(!details.is_empty(), |row| {
                                row.child(
                                    Label::new(details.join(" · "))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            }),
                    )
                    .child(
                        div().w_1_3().flex_none().child(
                            Label::new(used_in)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    )
            })
            .collect();
        (!rows.is_empty()).then(|| {
            let title = format!("{} ({})", kind.title(), self.list.count(kind));
            v_flex()
                .child(Label::new(title).color(Color::Muted))
                .children(rows)
        })
    }
}

impl EventEmitter<ItemEvent> for ProjectBill {}

impl Focusable for ProjectBill {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ProjectBill {
    type Event = ItemEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::ListTree))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!("Parts of {}", self.source.name).into()
    }

    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        emit(*event)
    }
}

impl Render for ProjectBill {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let warning = |text: SharedString| {
            h_flex()
                .items_start()
                .gap_1()
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Warning),
                )
                .child(div().min_w_0().child(Label::new(text)))
        };
        let summary = if self.is_reading {
            "Reading the designs…".into()
        } else {
            format!("{}, from the saved files", self.list.summary())
        };
        let has_no_parts = self.list.parts.is_empty() && !self.is_reading && self.error.is_none();
        let exported = self.exported.clone().map(|path| {
            let text = format!("The list is in {}.", path.display());
            h_flex().gap_2().child(Label::new(text)).child(
                Button::new("show-list", "Show in Finder")
                    .on_click(move |_, _, cx| cx.reveal_path(&path)),
            )
        });
        let notes = self.list.notes.iter().cloned().map(SharedString::from);
        let content = v_flex()
            .debug_selector(|| "project-bill".into())
            .w_full()
            .max_w(rems(56.))
            .p_6()
            .gap_4()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        v_flex()
                            .child(Headline::new(format!("Parts of {}", self.source.name)))
                            .child(Label::new(summary).color(Color::Muted)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("read-again", "Refresh")
                                    .disabled(self.is_reading)
                                    .on_click(cx.listener(|this, _, _, cx| this.read_again(cx))),
                            )
                            .child(
                                div().debug_selector(|| "export-project-bill".into()).child(
                                    Button::new("export-project-bill", "Export as CSV")
                                        .style(ButtonStyle::Filled)
                                        .disabled(self.list.parts.is_empty())
                                        .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
                                ),
                            ),
                    ),
            )
            .children(exported)
            .children(self.error.clone().map(warning))
            .children(notes.map(warning))
            .when(!self.list.placed_in.is_empty(), |content| {
                content.child(self.render_designs(cx))
            })
            .children(
                PartKind::ALL
                    .into_iter()
                    .filter_map(|kind| self.render_parts(kind, cx)),
            )
            .when(has_no_parts, |content| {
                content.child(Label::new(
                    "No parts yet. The list counts the solid models and circuit boards of the \
                     project.",
                ))
            });
        div()
            .id("project-bill")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_y_scroll()
            .bg(cx.theme().colors().editor_background)
            .child(h_flex().w_full().justify_center().child(content))
    }
}

#[cfg(test)]
mod tests {
    use engineering_engine::solidcraft::{UsedPart, create_assembly, create_part};
    use gpui::TestAppContext;
    use serde_json::json;

    use super::*;

    fn bolt(count: usize) -> UsedPart {
        UsedPart {
            name: "Hex Bolt M8x30".into(),
            part_number: "ISO 4017 M8x30".into(),
            material: "Steel".into(),
            count,
            ..UsedPart::default()
        }
    }

    fn made(name: &str) -> UsedPart {
        UsedPart {
            name: name.into(),
            count: 1,
            ..UsedPart::default()
        }
    }

    fn design(name: &str, quantity: usize, files: &[&str]) -> BuiltDesign {
        BuiltDesign {
            name: name.into(),
            quantity,
            files: files.iter().map(PathBuf::from).collect(),
        }
    }

    fn lines(list: &ProjectList) -> Vec<(usize, &str, Vec<&str>)> {
        let parts = list.parts.iter();
        let line =
            |(part, usage): &'_ (PartIdentity, Usage)| usage.count > 0 && !part.name.is_empty();
        assert!(parts.clone().all(line));
        parts
            .map(|(part, usage)| {
                let used_in = usage.used_in.iter().map(String::as_str).collect();
                (usage.count, part.name.as_str(), used_in)
            })
            .collect()
    }

    #[test]
    fn test_the_same_part_counts_once_through_links() {
        let mut contents = Contents::default();
        let model = |parts: Vec<UsedPart>, links: &[(&str, usize)]| DesignParts {
            parts,
            links: links
                .iter()
                .map(|(link, count)| (link.into(), *count))
                .collect(),
            missing: Vec::new(),
        };
        let wheel = model(vec![made("wheel"), bolt(5)], &[]);
        contents.models.insert("/x/wheel.sc".into(), wheel);
        let cart = model(vec![made("plate"), bolt(2)], &[("/x/wheel.sc", 4)]);
        contents.models.insert("/x/cart.sc".into(), cart);
        // Another design makes a part of the same name.
        let stand = model(vec![made("plate"), bolt(1)], &[]);
        contents.models.insert("/x/stand.sc".into(), stand);

        let designs = [
            design("cart", 2, &["/x/cart.sc"]),
            design("wheel", 3, &["/x/wheel.sc"]),
            design("stand", 1, &["/x/stand.sc", "/x/stand.stl"]),
            design("notes", 1, &["/x/notes.md"]),
        ];
        let list = count_parts(&designs, &contents);
        assert_eq!(
            lines(&list),
            [
                (
                    2 * (2 + 4 * 5) + 1,
                    "Hex Bolt M8x30",
                    vec!["cart", "stand", "wheel"]
                ),
                (2, "plate", vec!["cart"]),
                (1, "plate", vec!["stand"]),
                (8, "wheel", vec!["wheel"]),
            ]
        );
        let placed: Vec<_> = list
            .placed_in
            .iter()
            .map(|(design, users)| (design.name.as_str(), users.join(" ")))
            .collect();
        let expected = [("cart", ""), ("wheel", "cart"), ("stand", "")];
        assert_eq!(
            placed,
            expected.map(|(name, users)| (name, users.to_owned()))
        );
        assert_eq!(list.summary(), "56 parts of 4 kinds");
        let table = list.bill().to_csv();
        let first = table.lines().nth(1).unwrap();
        let expected = "45,Standard,Hex Bolt M8x30,ISO 4017 M8x30,,Steel,,,\"cart, stand, wheel\"";
        assert_eq!(first, expected);
    }

    #[test]
    fn test_a_design_inside_of_itself_ends() {
        let mut contents = Contents::default();
        for (one, other) in [("/x/a.sc", "/x/b.sc"), ("/x/b.sc", "/x/a.sc")] {
            let parts = DesignParts {
                parts: vec![made(one)],
                links: vec![(other.into(), 1)],
                missing: Vec::new(),
            };
            contents.models.insert(one.into(), parts);
        }
        contents.models.insert(
            "/x/c.sc".into(),
            DesignParts {
                links: vec![("/x/a.sc".into(), 1)],
                ..DesignParts::default()
            },
        );
        let designs = [design("c", 1, &["/x/c.sc"])];
        let list = count_parts(&designs, &contents);
        assert_eq!(list.parts.len(), 2);
        assert_eq!(list.notes, ["a is inside of itself."]);
    }

    #[test]
    fn test_values_are_written_in_si_units() {
        let same = [
            (
                "R1",
                "4.7 kΩ",
                &["4k7", "4.7k", "4.7K", "4700", "4.7 kOhm", "4.7kΩ"][..],
            ),
            ("R1, R2", "10 Ω", &["10", "10R", "10 ohm"]),
            ("R1", "1 MΩ", &["1M", "1000k"]),
            (
                "C3",
                "100 nF",
                &["100n", "100nF", "0.1uF", "0.1µF", "0.1 uF"],
            ),
            ("C3", "2.2 pF", &["2p2", "2.2pF"]),
            ("L1", "10 µH", &["10u", "10uH", "0.01mH"]),
            ("R9", "0 Ω", &["0", "0R"]),
        ];
        for (references, expected, spellings) in same {
            for spelling in spellings {
                let shown = si_value(references, spelling);
                assert_eq!(shown.as_deref(), Some(expected), "{spelling}");
            }
        }
        let others = [
            ("C1", "100"),
            ("C1", "10uF/16V"),
            ("R1", "10k 1%"),
            ("R1", "DNP"),
            ("RV1", "10k"),
            ("U1", "4017"),
            ("R1", ""),
        ];
        for (references, value) in others {
            assert_eq!(si_value(references, value), None, "{value}");
        }
    }

    #[test]
    fn test_names_are_sorted_by_their_numbers() {
        let mut names = ["Bolt M10x20", "Bolt M8x100", "Bolt M8x30", "Bolt"];
        names.sort_by(|one, other| compare_names(one, other));
        assert_eq!(names, ["Bolt", "Bolt M8x30", "Bolt M8x100", "Bolt M10x20"]);
        assert!(is_standard("ISO 4017 M8") && is_standard("DIN125") && !is_standard("ENC-1"));
    }

    fn schematic(symbols: &str) -> String {
        format!(
            r#"(kicad_sch (version 20231120) (generator "zee")
  (uuid "00000000-0000-4000-8000-000000000001") (paper "A4")
  (lib_symbols (symbol "Device:R" (in_bom yes) (on_board yes)
    (property "Reference" "R" (at 0 0 0)) (property "Value" "R" (at 0 0 0))
    (property "Footprint" "" (at 0 0 0))
    (symbol "R_1_1" (pin passive line (at 0 3.81 270) (length 1.27) (name "~") (number "1"))
      (pin passive line (at 0 -3.81 90) (length 1.27) (name "~") (number "2")))))
{symbols}  (sheet_instances (path "/" (page "1"))))"#
        )
    }

    fn resistor(index: usize, value: &str) -> String {
        format!(
            r#"  (symbol (lib_id "Device:R") (at {x} 50 0) (unit 1) (in_bom yes) (on_board yes) (dnp no)
    (uuid "00000000-0000-4000-8000-0000000001{index:02}")
    (property "Reference" "R{index}" (at {x} 50 0)) (property "Value" "{value}" (at {x} 50 0))
    (property "Footprint" "Resistor_SMD:R_0805" (at {x} 50 0))
    (instances (project "lamp" (path "/00000000-0000-4000-8000-000000000001"
      (reference "R{index}") (unit 1)))))
"#,
            x = 50 + index * 10
        )
    }

    #[gpui::test]
    async fn test_lists_the_parts_of_real_files(cx: &mut TestAppContext) {
        let is_set = |name| std::env::var_os(name).is_some();
        if !is_set("ZEE_SOLIDCRAFT") || !is_set("ZEE_KELVIN") {
            eprintln!("skipped: needs ZEE_SOLIDCRAFT and ZEE_KELVIN");
            return;
        }
        cx.executor().allow_parking();
        let executor = cx.executor();
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let file = |name: &str| root.join(name);
        let fastener = |x: usize| {
            json!({ "command": "parts.fastener", "params": {
                "family": "hex_bolt", "size": "M8", "length": 30,
                "point": [x, 0, 0], "direction": [0, 0, 1],
            }})
        };
        let block = json!({ "command": "solid.box", "params": {
            "length": 20, "width": 20, "height": 5, "corner": [0, 40, 0],
        }});
        let leg = vec![block.clone(), fastener(0), fastener(40)];
        create_part(leg, false, &file("leg.sc"), &executor)
            .await
            .unwrap();
        let top = vec![block, fastener(0)];
        create_part(top, false, &file("top.sc"), &executor)
            .await
            .unwrap();
        let parts = [&*file("leg.sc"), &*file("top.sc")];
        create_assembly(parts, &file("table.sc"), &root, &executor)
            .await
            .unwrap();
        let symbols = [(1, "4k7"), (2, "4.7k"), (3, "10k")];
        let symbols = symbols.map(|(index, value)| resistor(index, value));
        std::fs::write(file("lamp.kicad_pro"), "{}").unwrap();
        std::fs::write(file("lamp.kicad_sch"), schematic(&symbols.concat())).unwrap();

        let paths = |names: &[&str]| names.iter().map(|name| file(name)).collect();
        let designs = vec![
            BuiltDesign {
                name: "table".into(),
                quantity: 2,
                files: paths(&["table.sc"]),
            },
            BuiltDesign {
                name: "leg".into(),
                quantity: 1,
                files: paths(&["leg.sc"]),
            },
            BuiltDesign {
                name: "lamp".into(),
                quantity: 1,
                files: paths(&["lamp.kicad_sch"]),
            },
        ];
        let contents = read_contents(root.clone(), designs.clone(), executor).await;
        let list = count_parts(&designs, &contents);
        assert_eq!(list.notes, [] as [String; 0]);
        assert_eq!(
            lines(&list),
            [
                (6, "Hex Bolt M8x30", vec!["leg", "top"]),
                (2, "4.7 kΩ", vec!["lamp"]),
                (1, "10 kΩ", vec!["lamp"]),
                (2, "leg", vec!["leg"]),
                (2, "top", vec!["top"]),
            ]
        );
    }
}
