//! Shows the drawings of a part in place of the part, and edits them.

use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use engineering_engine::EngineSession;
use engineering_workbench::{
    FieldEditor, MenuChoice, PlacedMenu, Tool, ToolButton, Viewport, ZoomToFit, editable_value,
};
use gpui::{
    Action, AsyncApp, Bounds, Entity, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathBuilder, PinchEvent, Pixels, Point, ScrollDelta, ScrollEvent, SharedString,
    Task, Window, canvas, fill, outline, point, size,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ui::prelude::*;

use crate::{
    PartCanvas,
    drawing::{Position, rounded},
    sheet::{Form, Ink, Object, Place, Shape, Sheet, SheetReply},
    step_inspector::row,
};

/// How near a click has to be to a line, in points.
const REACH: f32 = 6.;
/// How far the mouse moves before a press becomes a drag, in points.
const DRAG_THRESHOLD: f32 = 3.;
const WHEEL_LINE: Pixels = px(20.);
/// How far a scroll has to go to zoom by a factor of e.
const SCROLL_PER_ZOOM: f32 = 300.;
/// What stays between the two sides of a break on the paper, in millimetres.
const BREAK_GAP: f64 = 5.;
/// How far a center mark reaches past the round edge, in millimetres.
const OVERSHOOT: f32 = 3.;
/// A cut that is this near to upright or level becomes so.
const STRAIGHT_ENOUGH: f32 = 0.06;
/// What a new geometric tolerance allows, in millimetres.
const FIRST_TOLERANCE: f64 = 0.1;
const PROJECTED: &str = "drawing.view.projected";
const VIEWS: [(&str, &str); 7] = [
    ("Front", "front"),
    ("Back", "back"),
    ("Left", "left"),
    ("Right", "right"),
    ("Top", "top"),
    ("Bottom", "bottom"),
    ("Isometric", "iso"),
];
const PAPERS: [(&str, &str); 6] = [
    ("A0", "a0"),
    ("A1", "a1"),
    ("A2", "a2"),
    ("A3", "a3"),
    ("A4", "a4"),
    ("Letter", "letter"),
];
const EXPORTS: [(&str, &str); 4] = [
    ("PDF, All Sheets", "pdf"),
    ("DXF", "dxf"),
    ("SVG", "svg"),
    ("PNG", "png"),
];
/// Cells of the title block that a person fills in on the sheet.
const CELLS: [(&str, &str); 4] = [
    ("Title", "title"),
    ("Created By", "created_by"),
    ("Approved By", "approved_by"),
    ("Date of Issue", "date_of_issue"),
];
/// Properties of the part that its drawings show.
const PROPERTIES: [(&str, &str); 4] = [
    ("Part Number", "part_number"),
    ("Material", "material"),
    ("Finish", "finish"),
    ("Owner", "organization"),
];

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SheetTool {
    ProjectedView,
    SectionView,
    DetailView,
    /// Leaves out the middle of something long.
    BreakView,
    Dimension,
    CenterMark,
    CenterLine,
    Note,
    /// A note with an arrow to an edge.
    Leader,
    Balloon,
    Datum,
    Tolerance(Characteristic),
}

/// What a geometric tolerance limits, under the engine's names.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Characteristic {
    Straightness,
    Flatness,
    Roundness,
    Cylindricity,
    LineProfile,
    SurfaceProfile,
    Parallelism,
    Perpendicularity,
    Angularity,
    Position,
    Concentricity,
    Symmetry,
    CircularRunout,
    TotalRunout,
}

impl Characteristic {
    const ALL: [(Self, &str); 14] = [
        (Self::Straightness, "Straightness"),
        (Self::Flatness, "Flatness"),
        (Self::Roundness, "Roundness"),
        (Self::Cylindricity, "Cylindricity"),
        (Self::LineProfile, "Profile of a Line"),
        (Self::SurfaceProfile, "Profile of a Surface"),
        (Self::Parallelism, "Parallelism"),
        (Self::Perpendicularity, "Perpendicularity"),
        (Self::Angularity, "Angularity"),
        (Self::Position, "Position"),
        (Self::Concentricity, "Concentricity"),
        (Self::Symmetry, "Symmetry"),
        (Self::CircularRunout, "Circular Runout"),
        (Self::TotalRunout, "Total Runout"),
    ];

    /// Whether it says how one thing lies to another, which a datum marks.
    fn needs_datum(self) -> bool {
        !matches!(
            self,
            Self::Straightness
                | Self::Flatness
                | Self::Roundness
                | Self::Cylindricity
                | Self::LineProfile
                | Self::SurfaceProfile
        )
    }
}

/// Turns a tool for the open drawing on or off.
#[derive(Clone, Debug, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = mechanical_workbench)]
#[serde(deny_unknown_fields)]
pub struct UseSheetTool {
    pub tool: SheetTool,
}

#[derive(Default)]
pub struct Sheets {
    drawings: Vec<DrawingEntry>,
    open: Option<OpenDrawing>,
    /// The version of the design that was read last.
    version: Option<u64>,
    _load: Option<Task<()>>,
}

struct OpenDrawing {
    id: SharedString,
    sheet: Option<SharedString>,
    sheets: Vec<SheetRecord>,
    /// The properties of the part, for the title block.
    properties: Value,
    contents: Option<Arc<Sheet>>,
    viewport: Option<Viewport>,
    bounds: Bounds<Pixels>,
    selection: Vec<SharedString>,
    /// What the engine says about the one selected thing.
    details: Option<(SharedString, Value)>,
    in_use: Option<InUse>,
    pointer: Place,
    press: Option<Press>,
    editing: Option<(Field, FieldEditor)>,
    /// Where a new note goes, while it is typed.
    note: Option<(Place, FieldEditor)>,
    _details: Option<Task<()>>,
    _ask: Option<Task<()>>,
}

struct InUse {
    tool: SheetTool,
    lines: Vec<Line>,
    points: Vec<Place>,
    view: Option<SharedString>,
}

struct Press {
    button: MouseButton,
    start: Point<Pixels>,
    last: Point<Pixels>,
    has_moved: bool,
    /// Whether it moves the selection and not the sheet.
    holds_selection: bool,
}

#[derive(Clone, Deserialize)]
struct DrawingEntry {
    id: SharedString,
    name: SharedString,
    open: bool,
}

#[derive(Deserialize)]
struct DrawingList {
    drawings: Vec<DrawingEntry>,
}

/// The reply to SolidCraft's `drawing.inspect` command.
#[derive(Deserialize)]
struct DrawingRecord {
    sheets: Vec<SheetRecord>,
}

#[derive(Clone, Deserialize)]
struct SheetRecord {
    id: SharedString,
    name: SharedString,
    orientation: SharedString,
    #[serde(default)]
    title_block_overrides: Value,
}

struct ReadSheets {
    drawings: Vec<DrawingEntry>,
    open: Option<ReadDrawing>,
}

struct ReadDrawing {
    sheet: SharedString,
    sheets: Vec<SheetRecord>,
    properties: Value,
    contents: Sheet,
}

/// The reply to SolidCraft's `drawing.scene.line` command.
#[derive(Deserialize)]
struct LineReply {
    line: Option<LineHit>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct LineHit {
    view: SharedString,
    body: SharedString,
    #[serde(default)]
    occurrence: Vec<u64>,
    source: LineSource,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LineSource {
    Edge { edge: u64 },
    Silhouette { face: u64 },
}

/// A line of a view that a person clicked.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    hit: LineHit,
    form: Form,
    at: Place,
}

/// The reply to SolidCraft's `drawing.view.projection_for` command.
#[derive(Deserialize)]
struct Projection {
    side: Option<String>,
    #[serde(default)]
    lined_up: bool,
    why: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Field {
    label: &'static str,
    value: String,
    kind: FieldKind,
}

#[derive(Clone, Debug, PartialEq)]
enum FieldKind {
    Cell(&'static str),
    Property(&'static str),
    View(SharedString, &'static str),
    Text(SharedString),
    Tolerance(SharedString),
    Decimals(SharedString),
    Note(SharedString),
    /// How far a geometric tolerance lets the part stray.
    Zone(SharedString),
    /// The datums that a geometric tolerance refers to.
    Datums(SharedString),
    Letters(SharedString),
    /// The description of a revision to add.
    Revision,
}

impl Line {
    fn reference(&self) -> Value {
        let index = match self.hit.source {
            LineSource::Edge { edge } => edge,
            LineSource::Silhouette { face } => face,
        };
        let mut reference = json!({ "body": self.hit.body.as_ref(), "index": index });
        if !self.hit.occurrence.is_empty() {
            reference["path"] = json!(self.hit.occurrence);
        }
        reference
    }

    fn is_edge(&self) -> bool {
        matches!(self.hit.source, LineSource::Edge { .. })
    }
}

/// A place on the sheet as the engine wants it for what belongs to a view.
fn from_middle(view: &Object, at: Place) -> Place {
    let middle = view.extent.middle();
    [at[0] - middle[0], middle[1] - at[1]]
}

/// What the engine should measure for one or two lines, if it can.
fn measured(lines: &[Line]) -> Option<Value> {
    match lines {
        [line] if !line.is_edge() => Some(json!({ "cylinder": { "face": line.reference() } })),
        [line] if line.form == Form::Round => {
            Some(json!({ "radial": { "edge": line.reference() } }))
        }
        [line] => Some(json!({ "length": { "edge": line.reference() } })),
        [one, other] if one.is_edge() && other.is_edge() => {
            let (a, b) = (one.reference(), other.reference());
            let linear = |a: Value, b: Value, direction: Value| {
                Some(json!({ "linear": { "a": a, "b": b, "direction": direction } }))
            };
            let across = |[x, y]: Place| json!({ "along": [-y, x] });
            match (one.form, other.form) {
                (Form::Straight(first), Form::Straight(second)) => {
                    let turn = first[0] * second[1] - first[1] * second[0];
                    Some(if turn.abs() < 1e-3 {
                        json!({ "centres": { "a": { "edge": a }, "b": { "edge": b } } })
                    } else {
                        json!({ "angle": { "a": a, "b": b } })
                    })
                }
                (Form::Round, Form::Round) => linear(
                    json!({ "centre": a }),
                    json!({ "centre": b }),
                    json!("aligned"),
                ),
                (Form::Round, Form::Straight(along)) => linear(
                    json!({ "centre": a }),
                    json!({ "midpoint": b }),
                    across(along),
                ),
                (Form::Straight(along), Form::Round) => linear(
                    json!({ "midpoint": a }),
                    json!({ "centre": b }),
                    across(along),
                ),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Reads "0.1", "+0.2 -0.1", or a fit such as "H7". No text means none.
fn tolerance(text: &str) -> Option<Value> {
    let text = text.trim().replace('−', "-").replace(['±', ','], " ");
    let text = text.trim();
    if text.is_empty() {
        return Some(Value::Null);
    }
    if text.starts_with(|first: char| first.is_ascii_alphabetic()) {
        return Some(json!({ "fit": text }));
    }
    let numbers = text.split(|it: char| it.is_whitespace() || it == '/');
    let numbers = numbers
        .filter(|number| !number.is_empty())
        .map(|number| number.parse::<f64>().ok().map(f64::abs));
    let numbers = numbers.collect::<Option<Vec<_>>>()?;
    match numbers.as_slice() {
        [both] => Some(json!({ "plus": both, "minus": both })),
        [plus, minus] => Some(json!({ "plus": plus, "minus": minus })),
        _ => None,
    }
}

fn tolerance_text(tolerance: &Value) -> String {
    if let Some(fit) = tolerance["fit"].as_str() {
        return fit.to_owned();
    }
    match (tolerance["plus"].as_f64(), tolerance["minus"].as_f64()) {
        (Some(plus), Some(minus)) if plus == minus => format!("±{plus}"),
        (Some(plus), Some(minus)) => format!("+{plus} -{minus}"),
        _ => String::new(),
    }
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// The end of a line that goes straight across or up if it nearly does.
fn straightened(start: Place, [x, y]: Place) -> Place {
    let (across, down) = ((x - start[0]).abs(), (y - start[1]).abs());
    if down < across * STRAIGHT_ENOUGH {
        [x, start[1]]
    } else if across < down * STRAIGHT_ENOUGH {
        [start[0], y]
    } else {
        [x, y]
    }
}

/// The part of SolidCraft's `drawing.view.inspect` that tells where on the part
/// a point of the sheet is. It counts from the bottom of the sheet up.
#[derive(Deserialize)]
struct BreakableView {
    kind: SharedString,
    #[serde(default)]
    rotation: f64,
    boundary_mm: Corners,
    extents: Corners,
    breaks: Option<Breaks>,
    settings: BreakableSettings,
}

#[derive(Deserialize)]
struct BreakableSettings {
    scale: ScaleSetting,
}

#[derive(Deserialize)]
struct ScaleSetting {
    value: String,
}

#[derive(Deserialize)]
struct Corners {
    min: Position,
    max: Position,
}

#[derive(Deserialize)]
struct Breaks {
    shortening_axis: Position,
    breaks: Vec<Break>,
}

/// Along the view in millimetres of the part, with the gap on the paper.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
struct Break {
    start: f64,
    end: f64,
    gap_mm: f64,
}

impl BreakableView {
    /// The breaks of the view with one more between two points of the sheet.
    fn with_break(&self, [from, to]: [Position; 2]) -> Result<Value> {
        ensure!(
            self.kind == "base" && self.rotation == 0.,
            "Only a view that was not made from another view, such as the front view, can be broken."
        );
        let scale = self.settings.scale.value.split_once(':');
        let scale = scale.and_then(|(paper, part)| {
            Some(paper.trim().parse::<f64>().ok()? / part.trim().parse::<f64>().ok()?)
        });
        let scale = scale.context("The scale of this view is not known.")?;
        let along = usize::from((to[1] - from[1]).abs() > (to[0] - from[0]).abs());
        let axis = [[1., 0.], [0., 1.]][along];
        let mut breaks = match &self.breaks {
            Some(known) if !known.breaks.is_empty() => {
                ensure!(
                    (known.shortening_axis[along].abs() - 1.).abs() < 1e-6,
                    "A view can be broken in one direction only."
                );
                known.breaks.clone()
            }
            _ => Vec::new(),
        };
        breaks.sort_by(|one, other| one.start.total_cmp(&other.start));
        let place = |at: Position| {
            let mut place =
                self.extents.min[along] + (at[along] - self.boundary_mm.min[along]) / scale;
            for known in &breaks {
                if place <= known.start {
                    break;
                }
                place = (place + known.end - known.start - known.gap_mm / scale).max(known.end);
            }
            place.min(self.extents.max[along])
        };
        let (one, other) = (place(from), place(to));
        breaks.push(Break {
            start: rounded(one.min(other)),
            end: rounded(one.max(other)),
            gap_mm: BREAK_GAP,
        });
        // The angle is that of the lines where the view is broken.
        let angle = [-std::f64::consts::FRAC_PI_2, 0.][along];
        Ok(json!({ "angle_rad": angle, "shortening_axis": axis, "breaks": breaks }))
    }
}

async fn read_sheets(
    session: &Entity<EngineSession>,
    open: Option<(SharedString, Option<SharedString>)>,
    cx: &mut AsyncApp,
) -> Result<ReadSheets> {
    let list = session.update(cx, |session, cx| {
        session.query_as::<DrawingList>("drawing.list", json!({}), cx)
    });
    let drawings = list.await?.drawings;
    // An undo can take the drawing away.
    let entry = open.and_then(|(id, sheet)| {
        let entry = drawings.iter().find(|entry| entry.id == id)?;
        Some((entry.clone(), sheet))
    });
    let Some((entry, sheet)) = entry else {
        return Ok(ReadSheets {
            drawings,
            open: None,
        });
    };
    if !entry.open {
        let arguments = json!({ "drawing": entry.id.as_ref(), "reply": "short" });
        let opened = session.update(cx, |session, cx| {
            session.query("drawing.open", arguments, cx)
        });
        opened.await?;
    }
    let record = session.update(cx, |session, cx| {
        session.query_as::<DrawingRecord>("drawing.inspect", json!({}), cx)
    });
    let sheets = record.await?.sheets;
    let sheet = sheet
        .filter(|id| sheets.iter().any(|sheet| sheet.id == *id))
        .or_else(|| sheets.first().map(|sheet| sheet.id.clone()));
    let sheet = anyhow::Context::context(sheet, "the drawing has no sheet")?;
    let properties = session.update(cx, |session, cx| {
        session.query("document.metadata", json!({}), cx)
    });
    let mut properties = properties.await?;
    let contents = session.update(cx, |session, cx| {
        let arguments = json!({ "sheet": sheet.as_ref() });
        session.query_as::<SheetReply>("drawing.scene", arguments, cx)
    });
    Ok(ReadSheets {
        drawings,
        open: Some(ReadDrawing {
            sheet,
            sheets,
            properties: properties["metadata"].take(),
            contents: Sheet::new(contents.await?),
        }),
    })
}

impl OpenDrawing {
    fn new(id: SharedString) -> Self {
        Self {
            id,
            sheet: None,
            sheets: Vec::new(),
            properties: Value::Null,
            contents: None,
            viewport: None,
            bounds: Bounds::default(),
            selection: Vec::new(),
            details: None,
            in_use: None,
            pointer: [0.; 2],
            press: None,
            editing: None,
            note: None,
            _details: None,
            _ask: None,
        }
    }

    fn record(&self) -> Option<&SheetRecord> {
        let mut sheets = self.sheets.iter();
        sheets.find(|sheet| Some(&sheet.id) == self.sheet.as_ref())
    }

    fn place_at(&self, position: Point<Pixels>) -> Option<Place> {
        let viewport = self.viewport?;
        Some(viewport.position_at(position - self.bounds.origin, self.bounds.size))
    }

    /// How near a click has to be, in millimetres on paper.
    fn reach(&self) -> f32 {
        self.viewport
            .map_or(0., |viewport| REACH / viewport.scale())
    }

    /// The kind of the one selected thing.
    fn selected(&self) -> Option<(&SharedString, &str)> {
        let [id] = self.selection.as_slice() else {
            return None;
        };
        let object = self.contents.as_ref()?.object(id)?;
        Some((id, object.kind.as_ref()))
    }

    fn selected_view(&self) -> Option<SharedString> {
        let (id, kind) = self.selected()?;
        (kind == "view").then(|| id.clone())
    }

    fn drag(&self) -> Option<Place> {
        let press = self.press.as_ref()?;
        let scale = self.viewport?.scale();
        let moved = press.last - press.start;
        (press.holds_selection && press.has_moved)
            .then(|| [moved.x.as_f32() / scale, moved.y.as_f32() / scale])
    }

    fn hint(&self) -> Option<&'static str> {
        let Some(in_use) = &self.in_use else {
            let contents = self.contents.as_ref()?;
            let has_view = contents.objects.iter().any(|object| object.kind == "view");
            return (!has_view).then_some("Choose Views to put the part on this sheet.");
        };
        Some(match in_use.tool {
            SheetTool::Dimension => match in_use.lines.len() {
                0 => "Click an edge to measure.",
                1 => "Click a second edge, or an empty place for the dimension.",
                _ => "Click where the dimension goes.",
            },
            SheetTool::CenterMark => "Click the round edge of a hole.",
            SheetTool::CenterLine => "Click two parallel edges, or two holes.",
            SheetTool::Note => "Click where the note goes.",
            SheetTool::Leader if in_use.lines.is_empty() => "Click the edge the note is about.",
            SheetTool::Leader => "Click where the note goes.",
            SheetTool::Datum if in_use.lines.is_empty() => "Click the edge of the datum.",
            SheetTool::Datum => "Click where the letter goes.",
            SheetTool::Tolerance(_) if in_use.lines.is_empty() => {
                "Click the edge that the tolerance is for."
            }
            SheetTool::Tolerance(_) => "Click where the tolerance goes.",
            SheetTool::Balloon if in_use.lines.is_empty() => "Click an edge of a component.",
            SheetTool::Balloon => "Click where the balloon goes.",
            SheetTool::ProjectedView if in_use.view.is_none() => "Click the view to project.",
            SheetTool::ProjectedView => "Click beside, above or below the view.",
            SheetTool::SectionView => match in_use.points.len() {
                0 => "Click where the cut through a view starts.",
                1 => "Click where the cut ends.",
                _ => "Click the side to look at.",
            },
            SheetTool::DetailView if in_use.points.is_empty() => {
                "Click the middle of the detail in a view."
            }
            SheetTool::DetailView => "Click how far the detail reaches.",
            SheetTool::BreakView if in_use.points.is_empty() => {
                "Click where the part to leave out starts in a view."
            }
            SheetTool::BreakView => "Click where it ends.",
        })
    }

    fn fields(&self) -> Vec<Field> {
        let Some((id, kind)) = self.selected() else {
            let Some(record) = self.record() else {
                return Vec::new();
            };
            let cells = CELLS.map(|(label, cell)| Field {
                label,
                value: text_of(&record.title_block_overrides[cell]),
                kind: FieldKind::Cell(cell),
            });
            let properties = PROPERTIES.map(|(label, key)| Field {
                label,
                value: text_of(&self.properties[key]),
                kind: FieldKind::Property(key),
            });
            let revision = Field {
                label: "Add Revision",
                value: String::new(),
                kind: FieldKind::Revision,
            };
            let fields = cells.into_iter().chain(properties);
            return fields.chain([revision]).collect();
        };
        let details = self.details.as_ref().filter(|(shown, _)| shown == id);
        let Some((_, details)) = details else {
            return Vec::new();
        };
        let field = |label, value, kind| Field { label, value, kind };
        match kind {
            "view" => vec![field(
                "Scale",
                text_of(&details["settings"]["scale"]["value"]),
                FieldKind::View(id.clone(), "scale"),
            )],
            "dimension" => {
                let record = &details["record"];
                let decimals = record["decimals"].as_u64();
                vec![
                    field(
                        "Text",
                        record["override_text"]
                            .as_str()
                            .unwrap_or("{value}")
                            .to_owned(),
                        FieldKind::Text(id.clone()),
                    ),
                    field(
                        "Tolerance",
                        tolerance_text(&record["tolerance"]),
                        FieldKind::Tolerance(id.clone()),
                    ),
                    field(
                        "Decimals",
                        decimals.map_or(String::new(), |decimals| decimals.to_string()),
                        FieldKind::Decimals(id.clone()),
                    ),
                ]
            }
            "note" => vec![field(
                "Text",
                text_of(&details["text"]),
                FieldKind::Note(id.clone()),
            )],
            "feature_frame" => {
                let record = &details["record"];
                let datums = record["datums"].as_array().into_iter().flatten();
                let letters: Vec<_> = datums
                    .filter_map(|datum| datum["identifier"].as_str())
                    .collect();
                vec![
                    field(
                        "Tolerance",
                        record["zone"]["value_mm"].to_string(),
                        FieldKind::Zone(id.clone()),
                    ),
                    field("Datums", letters.join(", "), FieldKind::Datums(id.clone())),
                ]
            }
            "datum_feature" => vec![field(
                "Letter",
                text_of(&details["record"]["letters"]),
                FieldKind::Letters(id.clone()),
            )],
            _ => Vec::new(),
        }
    }
}

impl PartCanvas {
    pub(crate) fn is_on_sheet(&self) -> bool {
        self.sheets.open.is_some()
    }

    pub(crate) fn is_sheet_typing(&self) -> bool {
        let open = self.sheets.open.as_ref();
        open.is_some_and(|open| open.editing.is_some() || open.note.is_some())
    }

    fn show_notice(&self, notice: &'static str, cx: &mut Context<Self>) {
        self.design
            .update(cx, |design, cx| design.show_notice(notice, cx));
    }

    /// Tells a person who uses a tool for parts on a drawing why it does
    /// nothing. Returns whether that is so.
    pub(crate) fn refuses_on_sheet(&self, cx: &mut Context<Self>) -> bool {
        if self.is_on_sheet() {
            self.show_notice("Switch back to the part to use this tool.", cx);
        }
        self.is_on_sheet() || self.refuses_while_sculpting(cx)
    }

    /// Reads the drawings again if the design has changed.
    pub(crate) fn refresh_sheets(&mut self, cx: &mut Context<Self>) {
        let session = self.session(cx);
        let version = session.map(|session| session.read(cx).design_version());
        if self.sheets.version != version {
            self.load_sheets(cx);
        }
    }

    fn load_sheets(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        self.sheets.version = Some(session.read(cx).design_version());
        let open = self.sheets.open.as_ref();
        let open = open.map(|open| (open.id.clone(), open.sheet.clone()));
        self.sheets._load = Some(cx.spawn(async move |this, cx| {
            let read = read_sheets(&session, open, cx).await;
            let shown = this.update(cx, |this, cx| match read {
                Ok(read) => this.show_sheets(read, cx),
                Err(error) => {
                    log::warn!("could not read the drawings: {error:#}");
                    if this.is_on_sheet() {
                        this.design
                            .update(cx, |design, cx| design.show_error(&error, cx));
                    }
                }
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its drawings were read: {error}");
            }
        }));
    }

    fn show_sheets(&mut self, read: ReadSheets, cx: &mut Context<Self>) {
        self.sheets.drawings = read.drawings;
        let Some(read) = read.open else {
            self.sheets.open = None;
            cx.notify();
            return;
        };
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let previous = open.contents.as_ref().map(|contents| contents.size);
        if open.sheet.as_ref() != Some(&read.sheet) || previous != Some(read.contents.size) {
            open.viewport = None;
        }
        open.sheet = Some(read.sheet);
        open.sheets = read.sheets;
        open.properties = read.properties;
        open.selection
            .retain(|id| read.contents.object(id).is_some());
        open.contents = Some(Arc::new(read.contents));
        self.load_details(cx);
        cx.notify();
    }

    fn load_details(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let selected = open.selected();
        let command = match selected.map(|(_, kind)| kind) {
            Some("view") => "drawing.view.inspect",
            Some("dimension") => "drawing.dimension.inspect",
            Some("note") => "drawing.note.inspect",
            Some("feature_frame") => "drawing.gdt.frame.inspect",
            Some("datum_feature") => "drawing.gdt.datum.inspect",
            _ => {
                open.details = None;
                return;
            }
        };
        let Some((id, kind)) = selected.map(|(id, kind)| (id.clone(), kind)) else {
            return;
        };
        let name = match kind {
            "feature_frame" => "frame",
            "datum_feature" => "datum",
            kind => kind,
        };
        let arguments = json!({ name: id.as_ref() });
        let details = session.update(cx, |session, cx| session.query(command, arguments, cx));
        open._details = Some(cx.spawn(async move |this, cx| {
            let details = details.await;
            let shown = this.update(cx, |this, cx| {
                let Some(open) = &mut this.sheets.open else {
                    return;
                };
                match details {
                    Ok(details) => open.details = Some((id, details)),
                    Err(error) => log::warn!("could not read {id}: {error:#}"),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its sheet was read: {error}");
            }
        }));
    }

    fn open_drawing(&mut self, id: SharedString, cx: &mut Context<Self>) {
        self.close_tools();
        self.tools.selection.clear();
        self.sheets.open = Some(OpenDrawing::new(id));
        self.load_sheets(cx);
        cx.notify();
    }

    /// Goes back to the part. The engine undoes steps of an open drawing only.
    pub(crate) fn close_drawing(&mut self, cx: &mut Context<Self>) {
        if self.sheets.open.take().is_none() {
            return;
        }
        self.sheets._load = None;
        cx.notify();
        let Some(session) = self.session(cx) else {
            return;
        };
        let closed = session.update(cx, |session, cx| {
            session.query("drawing.close", json!({}), cx)
        });
        cx.spawn(async move |this, cx| {
            let Err(error) = closed.await else {
                return;
            };
            let shown = this.update(cx, |this, cx| {
                this.design
                    .update(cx, |design, cx| design.show_error(&error, cx))
            });
            if let Err(closed) = shown {
                log::debug!("the design closed before its drawing: {closed}");
            }
        })
        .detach();
    }

    pub(crate) fn create_drawing(&mut self, cx: &mut Context<Self>) {
        let views = json!({ "standard_views": true });
        let created = self
            .design
            .update(cx, |design, cx| design.change("drawing.create", views, cx));
        cx.spawn(async move |this, cx| {
            let Some(reply) = created.await else {
                return;
            };
            let id = SharedString::new(reply["id"].as_str().unwrap_or_default());
            if let Err(error) = this.update(cx, |this, cx| this.open_drawing(id, cx)) {
                log::debug!("the design closed before its drawing opened: {error}");
            }
        })
        .detach();
    }

    fn delete_drawing(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.sheets.open.take() else {
            return;
        };
        let drawing = json!({ "drawing": open.id.as_ref() });
        self.change("drawing.delete", drawing, cx);
        cx.notify();
    }

    fn show_sheet(&mut self, id: SharedString, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.sheets.open {
            open.sheet = Some(id);
            open.viewport = None;
            open.selection.clear();
            open.in_use = None;
            self.load_sheets(cx);
        }
    }

    pub(crate) fn use_sheet_tool(
        &mut self,
        action: &UseSheetTool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = &mut self.sheets.open else {
            self.show_notice("Open a drawing first.", cx);
            return;
        };
        let was_on = open.in_use.take();
        open.note = None;
        if was_on.is_none_or(|in_use| in_use.tool != action.tool) {
            let view = open.selected_view();
            open.selection.clear();
            open.in_use = Some(InUse {
                tool: action.tool,
                lines: Vec::new(),
                points: Vec::new(),
                view: view.filter(|_| action.tool == SheetTool::ProjectedView),
            });
        }
        cx.notify();
    }

    /// Changes the sheet, and starts the tool anew for the next one.
    fn change_with_tool(&mut self, command: &str, arguments: Value, cx: &mut Context<Self>) {
        self.restart_sheet_tool();
        self.change(command, arguments, cx);
    }

    fn restart_sheet_tool(&mut self) {
        let in_use = self
            .sheets
            .open
            .as_mut()
            .and_then(|open| open.in_use.as_mut());
        if let Some(in_use) = in_use {
            in_use.lines.clear();
            in_use.points.clear();
            in_use.view = None;
        }
    }

    fn click_with_tool(&mut self, at: Place, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let (Some(contents), Some(in_use)) = (open.contents.clone(), &mut open.in_use) else {
            return;
        };
        let paper = |at| contents.on_paper(at);
        match in_use.tool {
            SheetTool::Note => {
                let editor = FieldEditor::open(0, String::new(), window, cx, Self::commit_new_note);
                open.note = Some((at, editor));
            }
            SheetTool::ProjectedView => match in_use.view.clone() {
                Some(view) => self.project_view(view, at, cx),
                None => {
                    in_use.view = contents.view_at(at).map(|view| view.id.clone());
                }
            },
            SheetTool::SectionView => match in_use.points.as_slice() {
                [] => in_use.points.push(at),
                [start] => {
                    let end = straightened(*start, at);
                    if end != *start {
                        in_use.points.push(end);
                    }
                }
                [start, end, ..] => {
                    let (start, end) = (*start, *end);
                    let middle = [(start[0] + end[0]) / 2., (start[1] + end[1]) / 2.];
                    let Some(view) = contents.view_at(middle) else {
                        self.restart_sheet_tool();
                        self.show_notice("The cut has to go through a view.", cx);
                        return;
                    };
                    let [from, to, side] = [start, end, at].map(paper);
                    let turn = (to[0] - from[0]) * (side[1] - from[1])
                        - (to[1] - from[1]) * (side[0] - from[0]);
                    let line = json!({
                        "kind": "full",
                        "points": [from, to],
                        "arrows": if turn > 0. { "left" } else { "right" },
                    });
                    let arguments = json!({ "parent": view.id.as_ref(), "line_mm": line });
                    self.change_with_tool("drawing.view.section", arguments, cx);
                }
            },
            SheetTool::DetailView => match in_use.points.as_slice() {
                [] if contents.view_at(at).is_none() => {
                    self.show_notice("Click inside a view.", cx);
                }
                [] => in_use.points.push(at),
                [middle, ..] => {
                    let middle = *middle;
                    let radius = (at[0] - middle[0]).hypot(at[1] - middle[1]);
                    let Some(view) = contents.view_at(middle).filter(|_| radius > 0.) else {
                        return;
                    };
                    let circle = json!({ "centre": paper(middle), "radius": radius });
                    let arguments = json!({
                        "parent": view.id.as_ref(),
                        "boundary_mm": { "circle": circle },
                    });
                    self.change_with_tool("drawing.view.detail", arguments, cx);
                }
            },
            SheetTool::BreakView => match in_use.points.as_slice() {
                [] if contents.view_at(at).is_none() => {
                    self.show_notice("Click inside a view.", cx);
                }
                [] => in_use.points.push(at),
                [start, ..] => {
                    let start = *start;
                    let Some(view) = contents.view_at(start) else {
                        return;
                    };
                    let (view, ends) = (view.id.clone(), [start, at].map(paper));
                    self.restart_sheet_tool();
                    self.break_view(view, ends, cx);
                }
            },
            SheetTool::Dimension if in_use.lines.len() == 2 => self.place_dimension(at, cx),
            SheetTool::Leader if !in_use.lines.is_empty() => {
                let editor = FieldEditor::open(0, String::new(), window, cx, Self::commit_new_note);
                open.note = Some((at, editor));
            }
            SheetTool::Balloon | SheetTool::Datum | SheetTool::Tolerance(_)
                if !in_use.lines.is_empty() =>
            {
                self.place_symbol(at, cx)
            }
            SheetTool::Dimension
            | SheetTool::CenterMark
            | SheetTool::CenterLine
            | SheetTool::Leader
            | SheetTool::Datum
            | SheetTool::Tolerance(_)
            | SheetTool::Balloon => self.ask_for_line(at, cx),
        }
    }

    /// The engine knows which edge of the part a line of a view stands for.
    fn ask_for_line(&mut self, at: Place, cx: &mut Context<Self>) {
        let session = self.session(cx);
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let (Some(session), Some(contents), Some(sheet)) = (session, &open.contents, &open.sheet)
        else {
            return;
        };
        let arguments = json!({
            "sheet": sheet.as_ref(),
            "point_mm": contents.on_paper(at),
            "band_mm": open.reach(),
        });
        let line = session.update(cx, |session, cx| {
            session.query_as::<LineReply>("drawing.scene.line", arguments, cx)
        });
        open._ask = Some(cx.spawn(async move |this, cx| {
            let line = line.await;
            let taken = this.update(cx, |this, cx| match line {
                Ok(reply) => this.take_line(reply.line, at, cx),
                Err(error) => this
                    .design
                    .update(cx, |design, cx| design.show_error(&error, cx)),
            });
            if let Err(error) = taken {
                log::debug!("the design closed before the line was found: {error}");
            }
        }));
    }

    fn take_line(&mut self, hit: Option<LineHit>, at: Place, cx: &mut Context<Self>) {
        cx.notify();
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let (Some(contents), Some(in_use)) = (&open.contents, &mut open.in_use) else {
            return;
        };
        let line = hit.map(|hit| Line {
            form: contents.form_at(&hit.view, at),
            hit,
            at,
        });
        let is_first = in_use.lines.is_empty();
        let fits = line.as_ref().is_some_and(|line| {
            let mut lines = in_use.lines.iter();
            lines.all(|other| other.hit.view == line.hit.view && other.hit != line.hit)
        });
        match (in_use.tool, line) {
            (SheetTool::Dimension, Some(line)) if fits => in_use.lines.push(line),
            (SheetTool::Dimension, _) if !is_first => self.place_dimension(at, cx),
            (SheetTool::CenterMark, Some(line)) if line.is_edge() && line.form == Form::Round => {
                let mark = json!({
                    "view": line.hit.view.as_ref(),
                    "edge": line.reference(),
                    "overshoot_mm": OVERSHOOT,
                });
                self.change_with_tool("drawing.center_mark.add", mark, cx);
            }
            (SheetTool::CenterMark, _) => self.show_notice("Click a round edge.", cx),
            (SheetTool::CenterLine, Some(line)) if fits && line.is_edge() => {
                in_use.lines.push(line);
                if let [one, other] = in_use.lines.as_slice() {
                    let view = one.hit.view.as_ref();
                    let (a, b) = (one.reference(), other.reference());
                    let (command, arguments) =
                        if one.form == Form::Round && other.form == Form::Round {
                            (
                                "drawing.center_marks.from_holes",
                                json!({ "view": view, "holes": [a, b], "overshoot_mm": OVERSHOOT }),
                            )
                        } else {
                            (
                                "drawing.center_line.between",
                                json!({ "view": view, "a": a, "b": b, "overshoot_mm": OVERSHOOT }),
                            )
                        };
                    self.change_with_tool(command, arguments, cx);
                }
            }
            (SheetTool::Balloon, Some(line)) if line.is_edge() => {
                if line.hit.occurrence.is_empty() {
                    self.show_notice("Balloons number the components of an assembly.", cx);
                } else {
                    in_use.lines.push(line);
                }
            }
            (SheetTool::Leader | SheetTool::Datum | SheetTool::Tolerance(_), Some(line))
                if line.is_edge() =>
            {
                in_use.lines.push(line);
            }
            (_, Some(line)) if !line.is_edge() => self.show_notice(
                "This line is the outline of a rounded face. Click a line where two faces meet.",
                cx,
            ),
            _ => self.show_notice("There is no edge here.", cx),
        }
    }

    fn place_dimension(&mut self, at: Place, cx: &mut Context<Self>) {
        let Some(open) = &self.sheets.open else {
            return;
        };
        let (Some(contents), Some(in_use)) = (&open.contents, &open.in_use) else {
            return;
        };
        let view = in_use.lines.first().map(|line| line.hit.view.clone());
        let Some((view, kind)) = view.zip(measured(&in_use.lines)) else {
            self.restart_sheet_tool();
            self.show_notice("Zee can measure straight and round edges only.", cx);
            return;
        };
        let arguments = json!({
            "view": view.as_ref(),
            "kind": kind,
            "line_through_mm": contents.on_paper(at),
        });
        self.change_with_tool("drawing.dimension.add", arguments, cx);
    }

    fn place_symbol(&mut self, at: Place, cx: &mut Context<Self>) {
        let Some(open) = &self.sheets.open else {
            return;
        };
        let (Some(contents), Some(in_use)) = (&open.contents, &open.in_use) else {
            return;
        };
        let line = in_use.lines.first();
        let Some((line, view)) =
            line.and_then(|line| Some((line, contents.object(&line.hit.view)?)))
        else {
            return;
        };
        let mut arguments = json!({
            "view": view.id.as_ref(),
            "at": from_middle(view, at),
        });
        let controls = json!({ "edge": line.reference() });
        let command = match in_use.tool {
            SheetTool::Datum => {
                arguments["controls"] = controls;
                "drawing.gdt.datum.add"
            }
            SheetTool::Tolerance(characteristic) => {
                arguments["controls"] = controls;
                arguments["characteristic"] = json!(characteristic);
                arguments["tolerance_mm"] = json!(FIRST_TOLERANCE);
                if characteristic.needs_datum() {
                    let mut objects = contents.objects.iter();
                    if !objects.any(|object| object.kind == "datum_feature") {
                        self.restart_sheet_tool();
                        self.show_notice("This tolerance needs a datum. Place one first.", cx);
                        return;
                    }
                    arguments["datums"] = json!([{ "letters": "A" }]);
                }
                "drawing.gdt.frame.add"
            }
            _ => {
                arguments["edge"] = line.reference();
                "drawing.balloon.add"
            }
        };
        self.change_with_tool(command, arguments, cx);
    }

    fn project_view(&mut self, parent: SharedString, at: Place, cx: &mut Context<Self>) {
        let (Some(session), Some(open)) = (self.session(cx), &mut self.sheets.open) else {
            return;
        };
        let Some(contents) = open.contents.clone() else {
            return;
        };
        let Some(view) = contents.object(&parent) else {
            return;
        };
        let middle = view.extent.middle();
        let offset = [at[0] - middle[0], middle[1] - at[1]];
        let arguments = json!({ "parent": parent.as_ref(), "offset_mm": offset });
        let projection = session.update(cx, |session, cx| {
            session.query_as::<Projection>("drawing.view.projection_for", arguments, cx)
        });
        open._ask = Some(cx.spawn(async move |this, cx| {
            let projection = projection.await;
            let placed = this.update(cx, |this, cx| {
                let projection = match projection {
                    Ok(projection) => projection,
                    Err(error) => {
                        this.design
                            .update(cx, |design, cx| design.show_error(&error, cx));
                        return;
                    }
                };
                let Some(side) = projection.side else {
                    let why = projection.why.unwrap_or_default();
                    this.design
                        .update(cx, |design, cx| design.show_notice(why, cx));
                    return;
                };
                let [x, y] = contents.on_paper(at);
                let place = match (projection.lined_up, side.as_str()) {
                    (true, "left" | "right") => json!({ "aligned": x }),
                    (true, _) => json!({ "aligned": y }),
                    (false, _) => json!({ "at": [x, y] }),
                };
                let arguments = json!({
                    "parent": parent.as_ref(),
                    "side": side,
                    "place": place,
                });
                this.change_with_tool(PROJECTED, arguments, cx);
            });
            if let Err(error) = placed {
                log::debug!("the design closed before its view was placed: {error}");
            }
        }));
    }

    fn commit_new_note(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let Some((at, editor)) = open.note.take() else {
            return;
        };
        cx.notify();
        let text = editor.text(cx).trim().to_owned();
        let (Some(contents), Some(sheet)) = (&open.contents, &open.sheet) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let line = open.in_use.as_ref().and_then(|in_use| in_use.lines.first());
        let pointed = line.and_then(|line| Some((line, contents.object(&line.hit.view)?)));
        let arguments = match pointed {
            Some((line, view)) => json!({
                "anchor": { "edge": { "view": view.id.as_ref(), "edge": line.reference() } },
                "at": from_middle(view, at),
                "content": text,
            }),
            None => json!({
                "anchor": { "sheet": sheet.as_ref() },
                "at": contents.on_paper(at),
                "content": text,
            }),
        };
        self.change_with_tool("drawing.note.add", arguments, cx);
    }

    fn cancel_new_note(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.sheets.open {
            open.note = None;
        }
        cx.notify();
    }

    fn edit_field(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        // A click on another value first keeps the one that is being typed.
        self.commit_field(cx);
        let editor = FieldEditor::open(0, field.value.clone(), window, cx, Self::commit_field);
        if let Some(open) = &mut self.sheets.open {
            open.editing = Some((field, editor));
        }
        cx.notify();
    }

    fn cancel_field(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.sheets.open {
            open.editing = None;
        }
        cx.notify();
    }

    fn commit_field(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let Some((field, editor)) = open.editing.take() else {
            return;
        };
        cx.notify();
        let text = editor.text(cx).trim().to_owned();
        if text == field.value {
            return;
        }
        let sheet = open.sheet.clone().unwrap_or_default();
        let or_none = |text: &str| match text {
            "" => Value::Null,
            text => json!(text),
        };
        let dimension = |id: SharedString, name: &str, value: Value| {
            let set = json!({ name: value });
            let arguments = json!({ "dimension": id.as_ref(), "set": set });
            Some(("drawing.dimension.edit", arguments))
        };
        let change = match field.kind {
            FieldKind::Cell(cell) => {
                let cells = json!({ cell: or_none(&text) });
                let arguments = json!({ "sheet": sheet.as_ref(), "title_block_overrides": cells });
                Some(("drawing.sheet.set", arguments))
            }
            FieldKind::Property(key) => {
                let property = json!({ "key": key, "value": or_none(&text) });
                Some(("document.metadata.set", property))
            }
            FieldKind::View(id, name) => {
                let set = json!({ name: or_none(&text) });
                let arguments = json!({ "view": id.as_ref(), "set": set });
                Some(("drawing.view.edit", arguments))
            }
            FieldKind::Text(id) => {
                let text = or_none(text.trim_start_matches("{value}"));
                let text = if text.is_null() {
                    Value::Null
                } else {
                    json!(editor.text(cx).trim())
                };
                dimension(id, "override_text", text)
            }
            FieldKind::Tolerance(id) => {
                tolerance(&text).and_then(|value| dimension(id, "tolerance", value))
            }
            FieldKind::Decimals(id) => {
                let decimals = text.parse::<u8>().ok();
                decimals.and_then(|decimals| dimension(id, "decimals", json!(decimals)))
            }
            FieldKind::Note(id) => {
                let arguments = json!({ "note": id.as_ref(), "set": { "content": text } });
                (!text.is_empty()).then_some(("drawing.note.edit", arguments))
            }
            FieldKind::Zone(id) => {
                let zone = text.trim_end_matches("mm").trim().parse::<f64>().ok();
                zone.filter(|zone| *zone > 0.).map(|zone| {
                    let set = json!({ "tolerance_mm": zone });
                    let arguments = json!({ "frame": id.as_ref(), "set": set });
                    ("drawing.gdt.frame.edit", arguments)
                })
            }
            FieldKind::Datums(id) => {
                let letters = text.split(|letter: char| !letter.is_alphanumeric());
                let datums: Vec<_> = letters
                    .filter(|letters| !letters.is_empty())
                    .map(|letters| json!({ "letters": letters.to_uppercase() }))
                    .collect();
                let arguments = json!({ "frame": id.as_ref(), "set": { "datums": datums } });
                Some(("drawing.gdt.frame.edit", arguments))
            }
            FieldKind::Letters(id) => {
                let set = json!({ "letters": text.to_uppercase() });
                let arguments = json!({ "datum": id.as_ref(), "set": set });
                Some(("drawing.gdt.datum.edit", arguments))
            }
            FieldKind::Revision => {
                let today = chrono::Local::now().format("%Y-%m-%d").to_string();
                let set = json!({ "description": text, "date": today });
                Some(("drawing.revision.add", json!({ "set": set })))
            }
        };
        match change {
            Some((command, arguments)) => self.change(command, arguments, cx),
            None => self.show_notice("Zee cannot read this value.", cx),
        }
    }

    pub(crate) fn delete_from_sheet(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &self.sheets.open else {
            return;
        };
        if open.selection.is_empty() {
            return;
        }
        let items = open.selection.iter().map(|object| {
            json!({ "type": "drawing", "drawing": open.id.as_ref(), "object": object.as_ref() })
        });
        let items: Vec<_> = items.collect();
        // Views that were made from a deleted one go too.
        let arguments = json!({ "items": items, "contents": "delete" });
        self.change("selection.delete", arguments, cx);
    }

    /// Takes back the last thing a person began on the sheet.
    pub(crate) fn cancel_on_sheet(&mut self) {
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let has_begun = open.in_use.as_ref().is_some_and(|in_use| {
            !in_use.lines.is_empty() || !in_use.points.is_empty() || in_use.view.is_some()
        });
        if has_begun {
            self.restart_sheet_tool();
        } else if open.in_use.take().is_none() {
            open.selection.clear();
            open.details = None;
        }
    }

    pub(crate) fn zoom_sheet(&mut self, factor: f32, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.sheets.open
            && let Some(viewport) = &mut open.viewport
        {
            let canvas = open.bounds.size;
            viewport.zoom(factor, engineering_workbench::middle(canvas), canvas);
            cx.notify();
        }
    }

    pub(crate) fn fit_sheet(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.sheets.open {
            open.viewport = None;
            cx.notify();
        }
    }

    fn scroll_sheet(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(WHEEL_LINE);
        let is_wheel = matches!(event.delta, ScrollDelta::Lines(_));
        if let Some(open) = &mut self.sheets.open
            && let Some(viewport) = &mut open.viewport
        {
            if is_wheel || event.modifiers.platform || event.modifiers.control {
                let factor = (delta.y.as_f32() / SCROLL_PER_ZOOM).exp();
                let around = event.position - open.bounds.origin;
                viewport.zoom(factor, around, open.bounds.size);
            } else {
                viewport.pan(delta);
            }
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn pinch_sheet(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.sheets.open
            && let Some(viewport) = &mut open.viewport
        {
            let around = event.position - open.bounds.origin;
            viewport.zoom(1. + event.delta, around, open.bounds.size);
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn select_on_sheet(&mut self, at: Place, extends: bool, cx: &mut Context<Self>) -> bool {
        let Some(open) = &mut self.sheets.open else {
            return false;
        };
        let object = open.contents.as_ref().and_then(|contents| {
            let object = contents.object_at(at, open.reach() / 2.)?;
            Some(object.id.clone())
        });
        let is_found = object.is_some();
        match object {
            Some(id) => match open.selection.iter().position(|other| *other == id) {
                Some(index) if extends => {
                    open.selection.remove(index);
                }
                Some(_) => {}
                None if extends => open.selection.push(id),
                None => open.selection = vec![id],
            },
            None if !extends => open.selection.clear(),
            None => {}
        }
        self.load_details(cx);
        cx.notify();
        is_found
    }

    fn press_sheet(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        let Some(open) = &self.sheets.open else {
            return;
        };
        let Some(at) = open.place_at(event.position) else {
            return;
        };
        let selects = event.button == MouseButton::Left && open.in_use.is_none();
        let holds_selection = selects && self.select_on_sheet(at, event.modifiers.shift, cx);
        if let Some(open) = &mut self.sheets.open {
            open.press = Some(Press {
                button: event.button,
                start: event.position,
                last: event.position,
                has_moved: false,
                holds_selection,
            });
        }
    }

    fn move_on_sheet(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        if let Some(at) = open.place_at(event.position) {
            open.pointer = at;
        }
        if open.in_use.is_some() {
            cx.notify();
        }
        let Some(press) = &mut open.press else {
            return;
        };
        if event.pressed_button != Some(press.button) {
            // The button was released outside the window.
            open.press = None;
            cx.notify();
            return;
        }
        let moved = event.position - press.start;
        if !press.has_moved && moved.x.as_f32().hypot(moved.y.as_f32()) < DRAG_THRESHOLD {
            return;
        }
        press.has_moved = true;
        let delta = event.position - press.last;
        press.last = event.position;
        if !press.holds_selection
            && let Some(viewport) = &mut open.viewport
        {
            viewport.pan(delta);
        }
        cx.notify();
    }

    fn release_sheet(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        let drag = open.drag();
        let Some(press) = open.press.take() else {
            return;
        };
        cx.notify();
        if let Some([x, y]) = drag {
            let objects: Vec<_> = open.selection.iter().map(|id| id.as_ref()).collect();
            let arguments = json!({ "objects": objects, "by_mm": [x, -y] });
            self.change("drawing.object.move", arguments, cx);
            return;
        }
        if press.has_moved {
            return;
        }
        let Some(at) = open.place_at(event.position) else {
            return;
        };
        match press.button {
            MouseButton::Left => self.click_with_tool(at, window, cx),
            MouseButton::Right => {
                let is_selected = open.contents.as_ref().is_some_and(|contents| {
                    let object = contents.object_at(at, 0.);
                    object.is_some_and(|object| open.selection.contains(&object.id))
                });
                if !is_selected && open.in_use.is_none() {
                    self.select_on_sheet(at, false, cx);
                }
                self.open_sheet_menu(event.position, window, cx);
            }
            _ => {}
        }
    }

    fn open_sheet_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups = self.sheet_choices(cx);
        self.item_menu = Some(PlacedMenu::open(
            groups,
            position,
            self.focus_handle.clone(),
            window,
            cx,
            |this: &mut Self| this.item_menu = None,
        ));
        cx.notify();
    }

    fn sheet_choices(&self, cx: &Context<Self>) -> Vec<Vec<MenuChoice>> {
        let Some(open) = &self.sheets.open else {
            return Vec::new();
        };
        let mut groups = Vec::new();
        if open.in_use.is_some() {
            groups.push(vec![self.choice("Cancel", cx, |this, _, cx| {
                this.restart_sheet_tool();
                this.cancel_on_sheet();
                cx.notify();
            })]);
        } else if let Some(view) = open.selected_view() {
            groups.push(self.view_choices_on_sheet(view, cx));
        }
        if !open.selection.is_empty() {
            groups.push(vec![
                self.choice("Delete", cx, |this, _, cx| this.delete_from_sheet(cx)),
            ]);
        }
        groups.push(vec![self.choice("Zoom to Fit", cx, |this, window, cx| {
            this.zoom_to_fit(&ZoomToFit, window, cx)
        })]);
        groups
    }

    fn view_choices_on_sheet(&self, view: SharedString, cx: &Context<Self>) -> Vec<MenuChoice> {
        let details = self
            .sheets
            .open
            .as_ref()
            .and_then(|open| open.details.as_ref());
        let details = details.filter(|(shown, _)| *shown == view);
        let shows_hidden = details.is_some_and(|(_, details)| {
            details["settings"]["visual_style"]["value"] == "visible_hidden"
        });
        let is_broken = details.is_some_and(|(_, details)| {
            let breaks = details["breaks"]["breaks"].as_array();
            breaks.is_some_and(|breaks| !breaks.is_empty())
        });
        let (styled, measured, joined) = (view.clone(), view.clone(), view);
        let mut choices = vec![
            self.choice("Projected View", cx, |this, window, cx| {
                let tool = SheetTool::ProjectedView;
                this.use_sheet_tool(&UseSheetTool { tool }, window, cx)
            }),
            self.choice("Show Hidden Lines", cx, move |this, _, cx| {
                let style = if shows_hidden {
                    "visible"
                } else {
                    "visible_hidden"
                };
                let set = json!({ "visual_style": style });
                let arguments = json!({ "view": styled.as_ref(), "set": set });
                this.change("drawing.view.edit", arguments, cx);
            })
            .on(shows_hidden),
            self.choice("Add Dimensions from the Part", cx, move |this, _, cx| {
                this.add_model_dimensions(measured.clone(), cx)
            }),
        ];
        if is_broken {
            choices.push(self.choice("Remove Breaks", cx, move |this, _, cx| {
                let arguments = json!({ "view": joined.as_ref(), "angle_rad": 0, "breaks": [] });
                this.change("drawing.view.break", arguments, cx);
            }));
        }
        choices
    }

    /// Leaves out what is between two points of the sheet. The engine wants to
    /// know where that is on the part.
    fn break_view(&mut self, view: SharedString, ends: [Position; 2], cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let arguments = json!({ "view": view.as_ref() });
        let details = session.update(cx, |session, cx| {
            session.query_as::<BreakableView>("drawing.view.inspect", arguments, cx)
        });
        cx.spawn(async move |this, cx| {
            let details = details.await;
            let shown = this.update(cx, |this, cx| {
                let broken = details.and_then(|details| details.with_break(ends));
                match broken {
                    Ok(mut arguments) => {
                        arguments["view"] = json!(view.as_ref());
                        this.change("drawing.view.break", arguments, cx);
                    }
                    Err(error) => this
                        .design
                        .update(cx, |design, cx| design.show_error(&error, cx)),
                }
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its view was broken: {error}");
            }
        })
        .detach();
    }

    /// Opens all sheets at their real size in the program for PDF files, which
    /// prints them.
    pub(crate) fn print_drawing(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let name = session.read(cx).project().with_extension("pdf");
        let name = name.file_name().unwrap_or_default().to_owned();
        cx.spawn(async move |this, cx| {
            let printed: Result<_> = async {
                // The other program reads it later, so it has to stay.
                let folder = tempfile::Builder::new().prefix("zee-print-").tempdir()?;
                let file = folder.keep().join(name);
                let arguments = json!({ "path": file });
                session
                    .update(cx, |session, cx| {
                        session.query("drawing.print", arguments, cx)
                    })
                    .await?;
                Ok(file)
            }
            .await;
            let shown = this.update(cx, |this, cx| match printed {
                Ok(file) => cx.open_with_system(&file),
                Err(error) => this
                    .design
                    .update(cx, |design, cx| design.show_error(&error, cx)),
            });
            if let Err(error) = shown {
                log::debug!("the design closed before it was printed: {error}");
            }
        })
        .detach();
    }

    fn add_model_dimensions(&mut self, view: SharedString, cx: &mut Context<Self>) {
        let arguments = json!({ "view": view.as_ref() });
        let added = self.design.update(cx, |design, cx| {
            design.change("drawing.dimension.from_model", arguments, cx)
        });
        cx.spawn(async move |this, cx| {
            let Some(reply) = added.await else {
                return;
            };
            let count = reply["added"].as_array().map_or(0, Vec::len);
            if count > 0 {
                return;
            }
            let shown = this.update(cx, |this, cx| {
                this.show_notice("This view shows none of the part's dimensions.", cx)
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its dimensions came: {error}");
            }
        })
        .detach();
    }

    /// The choice between the part and its drawings, for the end of the toolbar.
    pub(crate) fn drawing_tools(&self, cx: &Context<Self>) -> Vec<Tool> {
        let refusal = if self.active_plane().is_some() {
            Some("Finish the sketch first")
        } else {
            (!self.has_bodies()).then_some("There is no body to draw")
        };
        let mut tools = Vec::new();
        let open = self.sheets.open.as_ref();
        let drawings = &self.sheets.drawings;
        if open.is_some() || drawings.len() > 1 {
            let mut choices: Vec<_> = drawings
                .iter()
                .map(|drawing| {
                    let id = drawing.id.clone();
                    let is_open = open.is_some_and(|open| open.id == id);
                    self.choice(drawing.name.clone(), cx, move |this, _, cx| {
                        this.open_drawing(id.clone(), cx)
                    })
                    .on(is_open)
                })
                .collect();
            choices.push(
                self.choice("New Drawing", cx, |this, _, cx| this.create_drawing(cx))
                    .unavailable(refusal),
            );
            if open.is_some() {
                choices.push(self.choice("Delete This Drawing", cx, |this, _, cx| {
                    this.delete_drawing(cx)
                }));
            }
            tools.push(Tool::Menu {
                id: "drawings",
                label: "Drawings".into(),
                choices,
            });
        }
        let part = self.choice("Part", cx, |this, _, cx| this.close_drawing(cx));
        let first = drawings.first().map(|drawing| drawing.id.clone());
        let drawing = self.choice("Drawing", cx, move |this, _, cx| {
            if this.is_on_sheet() {
                return;
            }
            match (&first, refusal) {
                (Some(id), _) => this.open_drawing(id.clone(), cx),
                (None, Some(refusal)) => this.show_notice(refusal, cx),
                (None, None) => this.create_drawing(cx),
            }
        });
        tools.push(Tool::Switch {
            id: "part-or-drawing",
            choices: vec![part.on(open.is_none()), drawing.on(open.is_some())],
        });
        tools
    }

    pub(crate) fn sheet_toolbar(&self, cx: &Context<Self>) -> Vec<Tool> {
        let Some(open) = &self.sheets.open else {
            return Vec::new();
        };
        let in_use = open.in_use.as_ref().map(|in_use| in_use.tool);
        let button = |id, icon, label: &'static str, tool| {
            let button = ToolButton::new(id, icon, label, UseSheetTool { tool });
            Tool::Button(button.active(in_use == Some(tool)))
        };
        let sheet = open.sheet.clone().unwrap_or_default();
        let mut views = vec![{
            let sheet = sheet.clone();
            self.choice("Front, Top, Right and Isometric", cx, move |this, _, cx| {
                let arguments = json!({ "sheet": sheet.as_ref() });
                this.change("drawing.view.standard", arguments, cx)
            })
        }];
        views.extend(VIEWS.map(|(title, view)| {
            let sheet = sheet.clone();
            self.choice(title, cx, move |this, _, cx| {
                let arguments = json!({ "sheet": sheet.as_ref(), "view": view });
                this.change("drawing.view.base", arguments, cx)
            })
        }));
        views.push({
            let sheet = sheet.clone();
            self.choice("Flat Pattern of Sheet Metal", cx, move |this, _, cx| {
                let arguments = json!({ "sheet": sheet.as_ref() });
                this.change("drawing.view.flat", arguments, cx)
            })
        });
        let symbol = |title: &'static str, tool| {
            let choice = self.choice(title, cx, move |this, window, cx| {
                this.use_sheet_tool(&UseSheetTool { tool }, window, cx)
            });
            choice.on(in_use == Some(tool))
        };
        let symbols = vec![
            symbol("Datum", SheetTool::Datum),
            symbol("Note with Arrow", SheetTool::Leader),
        ];
        let tolerances = Characteristic::ALL
            .map(|(characteristic, title)| symbol(title, SheetTool::Tolerance(characteristic)));
        let revisions = {
            let sheet = sheet.clone();
            self.choice("Revision Table", cx, move |this, _, cx| {
                let arguments = json!({ "sheet": sheet.as_ref() });
                this.change("drawing.revision_table", arguments, cx)
            })
        };
        let parts_list = self.choice("Parts List", cx, move |this, _, cx| {
            let arguments = json!({ "sheet": sheet.as_ref(), "kind": "parts_list" });
            this.change("drawing.table.add", arguments, cx)
        });
        vec![
            Tool::Menu {
                id: "drawing-views",
                label: "Views".into(),
                choices: views,
            },
            button(
                "projected-view",
                IconName::ProjectedView,
                "Projected View",
                SheetTool::ProjectedView,
            ),
            button(
                "section-of-view",
                IconName::SectionView,
                "Section View",
                SheetTool::SectionView,
            ),
            button(
                "detail-view",
                IconName::DetailView,
                "Detail View",
                SheetTool::DetailView,
            ),
            button(
                "break-view",
                IconName::BreakView,
                "Break View",
                SheetTool::BreakView,
            ),
            Tool::Separator,
            button(
                "sheet-dimension",
                IconName::Dimension,
                "Dimension",
                SheetTool::Dimension,
            ),
            button(
                "center-mark",
                IconName::CenterMark,
                "Center Mark",
                SheetTool::CenterMark,
            ),
            button(
                "center-line",
                IconName::CenterLine,
                "Center Line",
                SheetTool::CenterLine,
            ),
            button("sheet-note", IconName::Note, "Note", SheetTool::Note),
            button("balloon", IconName::Balloon, "Balloon", SheetTool::Balloon),
            Tool::Menu {
                id: "drawing-symbols",
                label: "Symbols".into(),
                choices: symbols,
            },
            Tool::Menu {
                id: "drawing-tolerances",
                label: "Tolerances".into(),
                choices: tolerances.into(),
            },
            Tool::Separator,
            Tool::Menu {
                id: "drawing-tables",
                label: "Tables".into(),
                choices: vec![parts_list, revisions],
            },
            Tool::Menu {
                id: "drawing-sheets",
                label: "Sheets".into(),
                choices: self.choices_of_sheets(open, cx),
            },
            Tool::Menu {
                id: "drawing-export",
                label: "Export".into(),
                choices: EXPORTS
                    .map(|(title, format)| {
                        self.choice(title, cx, move |this, _, cx| this.export_sheet(format, cx))
                    })
                    .into_iter()
                    .chain([self.choice("Print…", cx, |this, _, cx| this.print_drawing(cx))])
                    .collect(),
            },
        ]
    }

    /// A PDF has all sheets, and the other files the one that shows.
    pub(crate) fn export_sheet(&mut self, format: &'static str, cx: &mut Context<Self>) {
        let mut arguments = json!({ "format": format });
        let sheet = self
            .sheets
            .open
            .as_ref()
            .and_then(|open| open.sheet.as_ref());
        if let Some(sheet) = sheet.filter(|_| format != "pdf") {
            arguments["sheet"] = json!(sheet.as_ref());
        }
        self.export_with("drawing.export", arguments, format, cx);
    }

    fn choices_of_sheets(&self, open: &OpenDrawing, cx: &Context<Self>) -> Vec<MenuChoice> {
        let shown = open.sheet.clone().unwrap_or_default();
        let mut choices: Vec<_> = open
            .sheets
            .iter()
            .map(|sheet| {
                let id = sheet.id.clone();
                self.choice(sheet.name.clone(), cx, move |this, _, cx| {
                    this.show_sheet(id.clone(), cx)
                })
                .on(sheet.id == shown)
            })
            .collect();
        choices.push(self.choice("Add Sheet", cx, |this, _, cx| this.add_sheet(cx)));
        let is_only = open.sheets.len() < 2;
        let deleted = shown.clone();
        choices.push(
            self.choice("Delete This Sheet", cx, move |this, _, cx| {
                let arguments = json!({ "sheet": deleted.as_ref(), "contents": "delete" });
                this.change("drawing.sheet.delete", arguments, cx)
            })
            .unavailable(is_only.then_some("A drawing keeps at least one sheet")),
        );
        let is_portrait = open
            .record()
            .is_some_and(|sheet| sheet.orientation == "portrait");
        let turned = shown.clone();
        choices.push(
            self.choice("Portrait", cx, move |this, _, cx| {
                let orientation = if is_portrait { "landscape" } else { "portrait" };
                let arguments = json!({ "sheet": turned.as_ref(), "orientation": orientation });
                this.change("drawing.sheet.set", arguments, cx)
            })
            .on(is_portrait),
        );
        choices.extend(PAPERS.map(|(title, paper)| {
            let sheet = shown.clone();
            self.choice(format!("Paper {title}"), cx, move |this, _, cx| {
                let size = json!({ "standard": paper });
                let arguments = json!({ "sheet": sheet.as_ref(), "size": size });
                this.change("drawing.sheet.set", arguments, cx)
            })
        }));
        choices
    }

    fn add_sheet(&mut self, cx: &mut Context<Self>) {
        let added = self.design.update(cx, |design, cx| {
            design.change("drawing.sheet.add", json!({}), cx)
        });
        cx.spawn(async move |this, cx| {
            let Some(reply) = added.await else {
                return;
            };
            let id = SharedString::new(reply["sheet"].as_str().unwrap_or_default());
            if let Err(error) = this.update(cx, |this, cx| this.show_sheet(id, cx)) {
                log::debug!("the design closed before its sheet showed: {error}");
            }
        })
        .detach();
    }

    pub(crate) fn render_sheet_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.sheets.open.as_ref()?;
        let selected = open.selected();
        let title = match selected.map(|(_, kind)| kind) {
            Some("view") => "View",
            Some("dimension") => "Dimension",
            Some("note") => "Note",
            Some(_) => "Selection",
            None if open.selection.len() > 1 => "Selection",
            None => "Title Block",
        };
        let mut panel = v_flex()
            .debug_selector(|| "sheet-panel".into())
            .w_full()
            .gap_1()
            .child(Label::new(title));
        if open.selection.len() < 2 {
            for (index, field) in open.fields().into_iter().enumerate() {
                let editing = open.editing.as_ref();
                let editing = editing.filter(|(edited, _)| edited.kind == field.kind);
                let value = match editing {
                    Some((_, editor)) => editor.render(cx, Self::commit_field, Self::cancel_field),
                    None => {
                        let value = Label::new(field.value.clone()).size(LabelSize::Small);
                        let edited = field.clone();
                        editable_value(("sheet-field", index), value, cx)
                            .debug_selector(|| format!("sheet-field-{}", field.label))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_field(edited.clone(), window, cx)
                            }))
                            .into_any_element()
                    }
                };
                panel = panel.child(row(field.label, value, cx));
            }
        }
        if selected.is_some_and(|(_, kind)| kind == "dimension") {
            panel = panel.child(
                Label::new("{value} stands for the measured size. A tolerance is 0.1, +0.2 -0.1, or a fit such as H7.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        if let Some(view) = open.selected_view() {
            let measured = view;
            panel = panel.child(
                Button::new("view-dimensions", "Add Dimensions from the Part")
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.add_model_dimensions(measured.clone(), cx)
                    })),
            );
        }
        if !open.selection.is_empty() {
            panel = panel.child(
                Button::new("delete-from-sheet", "Delete")
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, _, cx| this.delete_from_sheet(cx))),
            );
        }
        Some(panel.into_any_element())
    }

    fn paint_sheet(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let Some(open) = &mut self.sheets.open else {
            return;
        };
        open.bounds = bounds;
        let Some(contents) = open.contents.clone() else {
            return;
        };
        let viewport = *open.viewport.get_or_insert_with(|| {
            let paper = engineering_workbench::Extent {
                min: [0.; 2],
                max: contents.size,
            };
            Viewport::fitting(paper, bounds.size)
        });
        let painter = Painter {
            origin: bounds.origin,
            corner: viewport.origin(bounds.size),
            scale: viewport.scale(),
        };
        let accent = cx.theme().colors().text_accent;
        let [width, height] = contents.size;
        let paper = Bounds::from_corners(painter.at([0.; 2]), painter.at([width, height]));
        // A sheet looks like its print, in any theme.
        window.paint_quad(fill(paper, gpui::white()));
        let dragged = open.drag().unwrap_or_default();
        for shape in &contents.shapes {
            if open.selection.contains(&shape.object) {
                painter.moved(dragged).paint(shape, accent, window);
            } else {
                painter.paint(shape, gpui::black(), window);
            }
        }
        for id in &open.selection {
            let object = contents.object(id).filter(|object| object.kind == "view");
            if let Some(object) = object {
                let painter = painter.moved(dragged);
                let frame = Bounds::from_corners(
                    painter.at(object.extent.min),
                    painter.at(object.extent.max),
                );
                window.paint_quad(outline(frame, accent, gpui::BorderStyle::Dashed));
            }
        }
        let Some(in_use) = &open.in_use else {
            return;
        };
        for at in in_use.lines.iter().map(|line| line.at) {
            let half = point(px(3.), px(3.));
            let at = painter.at(at);
            window.paint_quad(fill(Bounds::from_corners(at - half, at + half), accent));
        }
        let mut line = PathBuilder::stroke(px(1.5));
        match (in_use.tool, in_use.points.as_slice()) {
            (SheetTool::SectionView, [start, rest @ ..]) => {
                let end = rest.first().copied();
                let end = end.unwrap_or_else(|| straightened(*start, open.pointer));
                line.move_to(painter.at(*start));
                line.line_to(painter.at(end));
            }
            (SheetTool::BreakView, [start, ..]) => {
                line.move_to(painter.at(*start));
                line.line_to(painter.at(open.pointer));
            }
            (SheetTool::DetailView, [middle, ..]) => {
                let reach = [open.pointer[0] - middle[0], open.pointer[1] - middle[1]];
                let radius = px(reach[0].hypot(reach[1]) * painter.scale);
                let middle = painter.at(*middle);
                let radii = point(radius, radius);
                let (left, right) = (
                    point(middle.x - radius, middle.y),
                    point(middle.x + radius, middle.y),
                );
                line.move_to(left);
                line.arc_to(radii, px(0.), false, true, right);
                line.arc_to(radii, px(0.), false, true, left);
            }
            _ => return,
        }
        match line.build() {
            Ok(line) => window.paint_path(line, accent),
            Err(error) => log::debug!("a line cannot be painted: {error}"),
        }
    }

    pub(crate) fn render_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.sheets.open.as_ref()?;
        let this = cx.entity();
        let mut input = div()
            .id("sheet-canvas")
            .absolute()
            .inset_0()
            .occlude()
            .on_scroll(cx.listener(Self::scroll_sheet))
            .on_pinch(cx.listener(Self::pinch_sheet))
            .on_mouse_move(cx.listener(Self::move_on_sheet))
            .when(open.in_use.is_some(), |input| input.cursor_crosshair());
        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            input = input
                .on_mouse_down(button, cx.listener(Self::press_sheet))
                .on_mouse_up(button, cx.listener(Self::release_sheet));
        }
        let hint = open.hint().map(|hint| {
            div()
                .absolute()
                .top_2()
                .left_2()
                .px_2()
                .py_0p5()
                .elevation_2(cx)
                .child(Label::new(hint).size(LabelSize::Small))
        });
        let note = open.note.as_ref().zip(open.viewport);
        let note = note.map(|((at, editor), viewport)| {
            let [left, top] = viewport.origin(open.bounds.size);
            let scale = viewport.scale();
            div()
                .absolute()
                .left(px((at[0] - left) * scale))
                .top(px((at[1] - top) * scale))
                .w(px(240.))
                .occlude()
                .elevation_2(cx)
                .child(editor.render(cx, Self::commit_new_note, Self::cancel_new_note))
        });
        Some(
            div()
                .relative()
                .size_full()
                .overflow_hidden()
                .bg(cx.theme().colors().editor_background)
                .child(
                    input.child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, cx| {
                                this.update(cx, |this, cx| this.paint_sheet(bounds, window, cx))
                            },
                        )
                        .size_full(),
                    ),
                )
                .children(hint)
                .children(note)
                .children(self.item_menu.as_ref().map(PlacedMenu::render))
                .into_any_element(),
        )
    }
}

/// Puts places on the sheet where they are in the window.
#[derive(Clone, Copy)]
struct Painter {
    origin: Point<Pixels>,
    /// The place on the sheet that is at the origin.
    corner: Place,
    scale: f32,
}

impl Painter {
    fn at(&self, [x, y]: Place) -> Point<Pixels> {
        let across = px((x - self.corner[0]) * self.scale);
        self.origin + point(across, px((y - self.corner[1]) * self.scale))
    }

    fn moved(mut self, [x, y]: Place) -> Self {
        self.corner = [self.corner[0] - x, self.corner[1] - y];
        self
    }

    fn paint(&self, shape: &Shape, color: Hsla, window: &mut Window) {
        let mut path = match shape.ink {
            Ink::Fill => PathBuilder::fill(),
            Ink::Line { width, .. } => {
                let width = px((width * self.scale).max(1.));
                // Most lines are level or upright, and boxes are cheaper.
                if let [curve] = shape.curves.as_slice()
                    && curve.control.is_none()
                    && (curve.start[0] == curve.end[0] || curve.start[1] == curve.end[1])
                {
                    let (start, end) = (self.at(curve.start), self.at(curve.end));
                    let is_level = curve.start[1] == curve.end[1];
                    let corner = point(start.x.min(end.x), start.y.min(end.y));
                    let length = (end.x - start.x).abs().max((end.y - start.y).abs());
                    let bounds = if is_level {
                        Bounds::new(corner - point(px(0.), width / 2.), size(length, width))
                    } else {
                        Bounds::new(corner - point(width / 2., px(0.)), size(width, length))
                    };
                    window.paint_quad(fill(bounds, color));
                    return;
                }
                PathBuilder::stroke(width)
            }
        };
        let mut end = None;
        for curve in &shape.curves {
            if end != Some(curve.start) {
                path.move_to(self.at(curve.start));
            }
            match curve.control {
                Some(control) => path.curve_to(self.at(curve.end), self.at(control)),
                None => path.line_to(self.at(curve.end)),
            }
            end = Some(curve.end);
        }
        match path.build() {
            Ok(path) => window.paint_path(path, color),
            Err(error) => log::debug!("a shape cannot be painted: {error}"),
        }
    }
}

#[cfg(test)]
impl PartCanvas {
    pub(crate) fn sheet_objects(
        &self,
        kind: &str,
    ) -> Vec<(SharedString, engineering_workbench::Extent)> {
        let contents = self
            .sheets
            .open
            .as_ref()
            .and_then(|open| open.contents.as_ref());
        let objects = contents.into_iter().flat_map(|contents| &contents.objects);
        objects
            .filter(|object| object.kind == kind)
            .map(|object| (object.id.clone(), object.extent))
            .collect()
    }

    /// Where a place on the sheet is in the window, once it has been painted.
    pub(crate) fn sheet_on_screen(&self, at: Place) -> Option<Point<Pixels>> {
        let open = self.sheets.open.as_ref()?;
        let viewport = open.viewport?;
        let painter = Painter {
            origin: open.bounds.origin,
            corner: viewport.origin(open.bounds.size),
            scale: viewport.scale(),
        };
        Some(painter.at(at))
    }

    pub(crate) fn sheet_size(&self) -> Option<[f32; 2]> {
        let contents = self.sheets.open.as_ref()?.contents.as_ref()?;
        Some(contents.size)
    }

    pub(crate) fn picked_lines(&self) -> usize {
        let open = self.sheets.open.as_ref();
        let in_use = open.and_then(|open| open.in_use.as_ref());
        in_use.map_or(0, |in_use| in_use.lines.len())
    }

    pub(crate) fn sheet_cell(&self, cell: &str) -> Option<String> {
        let record = self.sheets.open.as_ref()?.record()?;
        Some(text_of(&record.title_block_overrides[cell]))
    }

    pub(crate) fn open_first_drawing(&mut self, cx: &mut Context<Self>) {
        let id = self.sheets.drawings[0].id.clone();
        self.open_drawing(id, cx);
    }

    pub(crate) fn sheet_details(&self) -> Option<&Value> {
        let details = self.sheets.open.as_ref()?.details.as_ref();
        details.map(|(_, details)| details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(edge: u64, form: Form) -> Line {
        Line {
            hit: LineHit {
                view: "view".into(),
                body: "Body1".into(),
                occurrence: Vec::new(),
                source: LineSource::Edge { edge },
            },
            form,
            at: [0.; 2],
        }
    }

    #[test]
    fn test_edges_say_what_to_measure() {
        let level = line(1, Form::Straight([1., 0.]));
        let other_level = line(2, Form::Straight([-1., 0.]));
        let upright = line(3, Form::Straight([0., 1.]));
        let round = line(4, Form::Round);
        let kind = |lines: &[Line]| {
            let kind = measured(lines)?;
            let name = kind.as_object()?.keys().next()?.clone();
            Some((name, kind))
        };
        let name = |lines: &[Line]| kind(lines).map(|(name, _)| name);
        assert_eq!(
            name(std::slice::from_ref(&level)).as_deref(),
            Some("length")
        );
        assert_eq!(
            name(std::slice::from_ref(&round)).as_deref(),
            Some("radial")
        );
        assert_eq!(
            name(&[level.clone(), other_level]).as_deref(),
            Some("centres")
        );
        assert_eq!(name(&[level.clone(), upright]).as_deref(), Some("angle"));
        let (_, distance) = kind(&[round, level]).unwrap();
        assert_eq!(distance["linear"]["a"]["centre"]["index"], 4);
        assert_eq!(
            distance["linear"]["direction"],
            json!({ "along": [-0., 1.] })
        );
    }

    #[test]
    fn test_reads_tolerances() {
        assert_eq!(tolerance(""), Some(Value::Null));
        assert_eq!(
            tolerance("±0.1"),
            Some(json!({ "plus": 0.1, "minus": 0.1 }))
        );
        assert_eq!(
            tolerance("+0.2 -0.1"),
            Some(json!({ "plus": 0.2, "minus": 0.1 }))
        );
        assert_eq!(tolerance("H7"), Some(json!({ "fit": "H7" })));
        assert_eq!(tolerance("1 2 3"), None);
        assert_eq!(tolerance("0.1x"), None);
        for text in ["", "±0.1", "+0.2 -0.1", "H7"] {
            assert_eq!(tolerance_text(&tolerance(text).unwrap()), text);
        }
    }

    #[test]
    fn test_cuts_become_level() {
        assert_eq!(straightened([0., 0.], [100., 3.]), [100., 0.]);
        assert_eq!(straightened([0., 0.], [-3., 100.]), [0., 100.]);
        assert_eq!(straightened([0., 0.], [100., 30.]), [100., 30.]);
    }
}
