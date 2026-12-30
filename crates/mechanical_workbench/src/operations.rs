//! Runs the commands of the engine from the toolbar: with a form and a preview
//! of the result, by drawing in a sketch, or as a report.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use engineering_engine::{
    EngineSession,
    solidcraft::{GATHER_BODIES, NO_MATERIAL},
};
use engineering_workbench::{
    BillLine, BillOfMaterials, FieldEditor, Materials, MenuChoice, OpenMaterialLibrary,
    SearchChoice, SearchPicker, Tool, ToolButton,
    camera::{Camera, Segment, Vector, add, scaled, subtract},
    editable_value, render_bill, search_picker,
};
use gpui::{
    Action, AsyncWindowContext, DismissEvent, Entity, Focusable as _, Pixels, Point, SharedString,
    Subscription, Task, Window,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use ui::{Tooltip, prelude::*};

use crate::{
    PartCanvas,
    components::notice_for,
    drawing::{Drawing, Position},
    freeform::{OPENERS, Sculpt, SculptEdit},
    layout::{self, Group, Input, Kind, Operation, Source},
    operation_form::{Catalog, FormEvent, Names, OperationForm, StandardPart},
    overlap::Fault,
    part::{Part, Reach, Sketch, segments_along},
    part_canvas::{Extrude, FinishSketch, Rectangle, SNAP, Sketch as StartSketch},
    part_renderer::BODY_COLORS,
    picking::{Pick, Pickable, PickedItem},
    sheet_view::{SheetTool, UseSheetTool},
    signature::{CommandDetails, title},
    snapping::Snap,
    standards::Standards,
    step_inspector::row,
    variants::Parameters,
};
use settings::Settings as _;

/// How near a click has to be to an edge or a point, in pixels.
const REACH: f32 = 6.;
/// How many thin places a check looks for on each body.
const MOST_PLACES: u32 = 64;
/// More labels than this would hide the part.
const MOST_LABELS: usize = 12;
/// How far the mark of a found place reaches to each side, in pixels.
const PLACE_MARK: f32 = 7.;
/// Half of the side of the square around an exact place, in pixels.
const SNAP_MARK: f32 = 5.;
const PREVIEW_DELAY: Duration = Duration::from_millis(150);
/// What a part can be written as, with the command for it and how closely the
/// file follows round faces.
const EXPORTS: [(&str, &str, &str, Option<&str>); 7] = [
    ("STEP", "step", "file.export", None),
    ("IGES", "iges", "file.export", None),
    ("STL", "stl", "file.export", None),
    ("STL, Fine", "stl", "file.save_mesh", Some("fine")),
    ("3MF", "3mf", "file.export", None),
    ("3MF, Fine", "3mf", "file.save_mesh", Some("fine")),
    ("OBJ", "obj", "file.export", None),
];

/// Starts a tool of the part, by the name of its command.
#[derive(Clone, Debug, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = mechanical_workbench)]
#[serde(deny_unknown_fields)]
pub struct RunTool {
    pub command: SharedString,
}

/// What a person is doing with the tools.
#[derive(Default)]
pub struct Tools {
    group: usize,
    form: Option<OpenForm>,
    pub drawing: Option<Drawing>,
    /// Drawn already, but not yet part of what the engine sent.
    pub pending: Vec<Vec<Position>>,
    /// Where the press began that placed the last point.
    pressed: Option<Point<Pixels>>,
    pub pointer: Point<Pixels>,
    /// The exact place that a click would be drawn to.
    pub snap: Option<Snap>,
    /// The part as it would be with the values in the form.
    pub preview: Option<Arc<Part>>,
    /// What a cut would take away, with a body for each piece.
    pub removed: Option<Arc<Part>>,
    pub selection: Vec<Pick>,
    report: Option<Report>,
    pub search: Option<(Entity<SearchPicker>, Subscription)>,
    dimension: Option<FieldEditor>,
    _start: Option<Task<()>>,
}

struct OpenForm {
    form: Entity<OperationForm>,
    /// The values that were last previewed, if they were complete.
    tried: Option<Value>,
    version: u64,
    is_running: bool,
    preview: Option<Task<()>>,
    /// Whether the preview has not come yet.
    is_waiting: bool,
    _events: [Subscription; 2],
}

/// What the colours of the bodies are called, in their order.
const COLOR_NAMES: [&str; 8] = [
    "blue",
    "orange",
    "green",
    "red",
    "purple",
    "yellow",
    "turquoise",
    "pink",
];

struct Report {
    title: &'static str,
    bill: Option<BillOfMaterials>,
    /// The answer in one line.
    verdict: Option<Verdict>,
    rows: Vec<(String, String)>,
    places: Vec<Place>,
    /// The part that it is about, and the faces to colour of what a person saw
    /// of it.
    part: Option<Arc<Part>>,
    seen: Option<Arc<Part>>,
    faces: Vec<usize>,
    /// Faces of what a person saw, in colours that the rows explain.
    colors: Vec<(usize, [f32; 4])>,
    curves: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Verdict {
    pub is_good: bool,
    pub text: String,
}

/// A place on the part that a report is about.
struct Place {
    body: String,
    at: Vector,
    label: String,
    /// What is wrong with the face there.
    fault: Option<Fault>,
}

/// The reply to SolidCraft's `view.pick` command.
#[derive(Deserialize)]
struct PickReply {
    hits: Vec<Option<PickHit>>,
}

#[derive(Deserialize)]
struct PickHit {
    /// The way from the design to the body.
    #[serde(default, rename = "occurrence")]
    path: Vec<u64>,
    occurrence_name: Option<SharedString>,
}

fn faulty_faces(places: &[Place], part: &Part) -> Vec<usize> {
    let faces = places
        .iter()
        .filter_map(|place| part.faulty_face(&place.body, place.at, place.fault?));
    faces.collect()
}

pub(crate) fn render_verdict(verdict: &Verdict) -> AnyElement {
    let (icon, tone) = if verdict.is_good {
        (IconName::Check, Color::Success)
    } else {
        (IconName::Warning, Color::Warning)
    };
    h_flex()
        .items_start()
        .gap_1p5()
        .child(Icon::new(icon).size(IconSize::Small).color(tone))
        .child(
            div()
                .min_w_0()
                .child(Label::new(verdict.text.clone()).size(LabelSize::Small)),
        )
        .into_any_element()
}

fn first_line(error: &anyhow::Error) -> SharedString {
    let text = format!("{error:#}");
    SharedString::new(text.lines().next().unwrap_or_default())
}

/// Tools that have the same name in a sketch and on a part share a key.
fn for_sketch(command: &str) -> &str {
    match command {
        "solid.fillet" => "sketch.fillet",
        "solid.chamfer" => "sketch.chamfer.equal_distance",
        "solid.mirror" => "sketch.mirror",
        "solid.move" => "sketch.move",
        command => command,
    }
}

/// The lists of the engine that a command chooses from.
async fn read_catalog(
    operation: &Operation,
    session: &Entity<EngineSession>,
    cx: &mut AsyncWindowContext,
) -> Result<Catalog> {
    #[derive(Deserialize)]
    struct Named {
        name: SharedString,
    }
    #[derive(Deserialize)]
    struct ListedMaterial {
        name: SharedString,
        #[serde(default)]
        user: bool,
    }
    #[derive(Deserialize)]
    struct ListedMaterials {
        materials: Vec<ListedMaterial>,
    }
    #[derive(Deserialize)]
    struct Library {
        families: Vec<StandardPart>,
    }
    #[derive(Deserialize)]
    struct Profiles {
        sizes: Vec<Series>,
    }
    #[derive(Deserialize)]
    struct Series {
        names: Vec<SharedString>,
    }

    let mut catalog = Catalog::default();
    if operation.takes(Input::Name(Source::Materials)) {
        let list = session.update(cx, |session, cx| {
            session.query_as::<ListedMaterials>("material.list", json!({}), cx)
        });
        let listed = list.await?.materials;
        catalog.materials = cx.update(|_, cx| {
            let materials = Materials::global(cx);
            materials.update(cx, |materials, cx| materials.read_again(cx));
            let library = materials.read(cx).library();
            // Those of the engine have a density and nothing else.
            let only_here = listed
                .into_iter()
                .filter(|material| material.user && library.find(&material.name).is_none());
            let only_here: Vec<_> = only_here.map(|material| material.name).collect();
            let shared = library.all().map(|material| material.name.clone().into());
            let none = SharedString::from(NO_MATERIAL);
            shared.chain(only_here).chain([none]).collect()
        })?;
    }
    if operation.takes(Input::Name(Source::StandardParts)) {
        let list = session.update(cx, |session, cx| {
            session.query_as::<Library>("parts.library", json!({}), cx)
        });
        catalog.standard_parts = list.await?.families.into();
    }
    if operation.takes(Input::Profile) {
        let list = session.update(cx, |session, cx| {
            session.query_as::<Profiles>("frame.profile.list", json!({}), cx)
        });
        let series = list.await?.sizes.into_iter();
        catalog.profiles = series.flat_map(|series| series.names).collect();
    }
    if operation.takes(Input::Names(Source::Sizes)) {
        let list = session.update(cx, |session, cx| {
            session.query_as::<Parameters>("parameters.list", json!({}), cx)
        });
        catalog.sizes = list.await?.parameters;
    }
    if operation.takes(Input::Name(Source::PlasticRules)) {
        #[derive(Deserialize)]
        struct Rules {
            rules: Vec<Named>,
        }
        let list = session.update(cx, |session, cx| {
            session.query_as::<Rules>("plastic.rules", json!({}), cx)
        });
        let rules = list.await?.rules.into_iter();
        catalog.plastic_rules = rules.map(|rule| rule.name).collect();
    }
    if operation.takes(Input::Name(Source::Slicers)) {
        #[derive(Deserialize)]
        struct Slicers {
            slicers: Vec<Named>,
        }
        let list = session.update(cx, |session, cx| {
            session.query_as::<Slicers>("file.slicers", json!({}), cx)
        });
        let slicers = list.await?.slicers.into_iter();
        catalog.slicers = slicers.map(|slicer| slicer.name).collect();
    }
    Ok(catalog)
}

const BILL_COLUMNS: [&str; 8] = [
    "Quantity",
    "Name",
    "Part Number",
    "Description",
    "Material",
    "Finish",
    "Mass Each (g)",
    "Mass (g)",
];

fn mass(grams: f64) -> String {
    if grams >= 1000. {
        format!("{:.2} kg", grams / 1000.)
    } else {
        format!("{grams:.1} g")
    }
}

fn bill_of(reply: &Value) -> BillOfMaterials {
    let mut lines = Vec::new();
    let mut notes: Vec<SharedString> = Vec::new();
    let mut without_material = Vec::new();
    let mut total = 0.;
    let mut parts = 0;
    for row in listed(&reply["rows"]) {
        let text = |name: &str| row[name].as_str().unwrap_or_default().to_owned();
        let count = row["count"].as_u64().unwrap_or_default() as usize;
        let each = row["mass_g"].as_f64().unwrap_or_default();
        let name = text("definition");
        let material = Some(text("material")).filter(|material| material != NO_MATERIAL);
        if material.is_none() {
            without_material.push(name.clone());
        }
        let material = material.unwrap_or_default();
        parts += count;
        total += each * count as f64;
        let details = [text("part_number"), text("description"), text("finish")];
        let mut details: Vec<SharedString> = details
            .into_iter()
            .filter(|detail| !detail.is_empty() && *detail != name)
            .map(SharedString::from)
            .collect();
        let weight = mass(each * count as f64);
        details.push(if material.is_empty() {
            weight.into()
        } else {
            format!("{material}, {weight}").into()
        });
        lines.push(BillLine {
            count,
            values: vec![
                count.to_string(),
                name.clone(),
                text("part_number"),
                text("description"),
                material,
                text("finish"),
                format!("{each:.2}"),
                format!("{:.2}", each * count as f64),
            ],
            name: name.into(),
            details,
        });
    }
    if !without_material.is_empty() {
        let names = without_material.join(", ");
        notes.push(format!("The mass is a guess without a material: {names}.").into());
    }
    let parts = if parts == 1 {
        "1 part".into()
    } else {
        format!("{parts} parts")
    };
    BillOfMaterials {
        kind: "mechanical",
        columns: BILL_COLUMNS.to_vec(),
        lines,
        summary: format!("{parts}, {}", mass(total)).into(),
        notes,
    }
}

fn report_rows(command: &str, reply: &Value) -> Vec<(String, String)> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let number = |value: &Value| {
        let number = value.as_f64().unwrap_or_default();
        format!("{}", (number * 100.).round() / 100.)
    };
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let point = |value: &Value| {
        let sides: Vec<_> = list(value).iter().map(number).collect();
        sides.join(", ")
    };
    let mut rows = Vec::new();
    match command {
        "measure" => {
            for body in list(&reply["bodies"]) {
                let (min, max) = (list(&body["bbox"]["min"]), list(&body["bbox"]["max"]));
                let sides = min.iter().zip(&max).map(|(min, max)| {
                    let side = max.as_f64().unwrap_or_default() - min.as_f64().unwrap_or_default();
                    number(&json!(side))
                });
                let sides = sides.collect::<Vec<_>>().join(" × ");
                rows.push((text(&body["name"]), format!("{sides} mm")));
                let volume = number(&body["volume_mm3"]);
                rows.push(("Volume".into(), format!("{volume} mm³")));
            }
            let total = number(&reply["total"]["volume_mm3"]);
            rows.push(("Total Volume".into(), format!("{total} mm³")));
        }
        "inspect.center_of_mass" => {
            rows.push(("All".into(), point(&reply["center"])));
            for body in list(&reply["bodies"]) {
                rows.push((text(&body["body"]), point(&body["center"])));
            }
        }
        "inspect.interference" => {
            for overlap in list(&reply["interferences"]) {
                let pair = format!("{} and {}", text(&overlap["a"]), text(&overlap["b"]));
                rows.push((pair, format!("{} mm³", number(&overlap["volume_mm3"]))));
            }
            if rows.is_empty() {
                rows.push(("Overlaps".into(), "None".into()));
            }
            let unchecked = list(&reply["unchecked"]).len();
            if unchecked > 0 {
                rows.push(("Not Checked".into(), format!("{unchecked} pairs")));
            }
        }
        "inspect.curvature_comb" => {
            for comb in list(&reply["combs"]) {
                let radius = &comb["min_radius"];
                let tightest = if radius.is_number() {
                    format!("{} mm", number(radius))
                } else {
                    "Straight".into()
                };
                rows.push(("Tightest Radius".into(), tightest));
            }
        }
        "inspect.isocurve" => {
            let count = list(&reply["curves"]).len();
            rows.push(("Lines".into(), count.to_string()));
        }
        layout::CONTROL_NET => {
            let net = list(&reply["control_points"]);
            let across = net.first().map_or(0, |row| list(row).len());
            rows.push(("Control Points".into(), format!("{} × {across}", net.len())));
        }
        "inspect.minimum_radius" => {
            let tightest = &reply["min_radius"];
            let value = if tightest.is_number() {
                format!("{} mm", number(tightest))
            } else {
                "Nothing is round".into()
            };
            rows.push(("Tightest".into(), value));
        }
        "inspect.continuity" => {
            let summary = &reply["summary"];
            let orders = &summary["orders"];
            let sum = |names: &[&str]| -> u64 {
                let counts = names.iter().filter_map(|name| orders[*name].as_u64());
                counts.sum()
            };
            let kinds = [
                ("Gaps", summary["gap"].as_u64().unwrap_or_default()),
                ("Sharp", sum(&["g0"])),
                ("Tangent Only", sum(&["g1"])),
                ("Smooth", sum(&["g2", "g3", "g4"])),
            ];
            let found = kinds.into_iter().filter(|(_, count)| *count > 0);
            rows.extend(found.map(|(title, count)| (title.into(), format!("{count} edges"))));
        }
        "inspect.socket_reach" => {
            for body in list(&reply["blocked"]) {
                let from = number(&body["from_mm"]);
                rows.push((text(&body["body"]), format!("In the way from {from} mm")));
            }
            let is_clear = reply["clear"] == true;
            let answer = if is_clear { "Fits" } else { "Does not fit" };
            rows.push(("Socket".into(), answer.into()));
        }
        "sketch.inspect" => {
            let free = number(&reply["dof"]);
            let counts = ["curves", "constraints", "dimensions"].map(|kind| {
                let count = listed(&reply[kind]).count();
                (kind, count)
            });
            for (kind, count) in counts.into_iter().filter(|(_, count)| *count > 0) {
                let mut title = kind.to_owned();
                title[..1].make_ascii_uppercase();
                rows.push((title, count.to_string()));
            }
            rows.push(("Can Still Move".into(), format!("{free} ways")));
        }
        "inspect.thickness" => {
            for body in list(&reply["bodies"]) {
                let thinnest = &body["thinnest"]["thickness"];
                if thinnest.is_number() {
                    rows.push((text(&body["body"]), format!("{} mm", number(thinnest))));
                }
                let places = list(&body["thin_places"]).len();
                if places > 0 {
                    rows.push(("Too Thin".into(), format!("{places} faces, coloured")));
                }
            }
            if reply["complete"] == false {
                rows.push(("Not Finished".into(), "Some places were not checked".into()));
            }
        }
        "inspect.overhang.report" => {
            let faces = list(&reply["faces"]);
            for face in &faces {
                let steepest = number(&face["steepest_angle_deg"]);
                let area = number(&face["area_mm2"]);
                rows.push((text(&face["body"]), format!("{steepest}°, {area} mm²")));
            }
            let total = number(&reply["total_area_mm2"]);
            rows.push(if faces.is_empty() {
                ("Overhangs".into(), "None".into())
            } else {
                ("All, Coloured".into(), format!("{total} mm²"))
            });
            if reply["complete"] == false {
                rows.push(("Not Finished".into(), "Some faces were not checked".into()));
            }
        }
        _ => {}
    }
    rows
}

fn rounded(value: &Value) -> f64 {
    (value.as_f64().unwrap_or_default() * 100.).round() / 100.
}

fn listed(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn report_places(command: &str, reply: &Value) -> Vec<Place> {
    let place = |body: &Value, at: &Value, label: String, fault| {
        Some(Place {
            body: body.as_str().unwrap_or_default().to_owned(),
            at: Vector::deserialize(at).ok()?,
            label,
            fault,
        })
    };
    match command {
        "inspect.thickness" => {
            let bodies = listed(&reply["bodies"]);
            let places = bodies.flat_map(|body| {
                listed(&body["thin_places"]).filter_map(|thin| {
                    let label = format!("{} mm", rounded(&thin["thickness"]));
                    place(&body["body"], &thin["point"], label, Some(Fault::Thin))
                })
            });
            places.collect()
        }
        "inspect.overhang.report" => {
            let up = Vector::deserialize(&reply["direction"]).unwrap_or([0., 0., 1.]);
            let faces = listed(&reply["faces"]).filter_map(|face| {
                let label = format!("{}°", rounded(&face["steepest_angle_deg"]));
                let fault = Some(Fault::Overhang(up));
                place(&face["body"], &face["steepest_point_mm"], label, fault)
            });
            faces.collect()
        }
        "inspect.interference" => {
            let overlaps = listed(&reply["interferences"]).filter_map(|overlap| {
                let label = format!("{} mm³", rounded(&overlap["volume_mm3"]));
                place(&overlap["a"], &overlap["center"], label, None)
            });
            overlaps.collect()
        }
        _ => Vec::new(),
    }
}

/// The lines that a report draws on the part.
fn report_curves(command: &str, reply: &Value) -> Vec<Segment> {
    let chain = |points: &Value| {
        let points = listed(points).filter_map(|point| Vector::deserialize(point).ok());
        let points: Vec<_> = points.collect();
        let pairs = points.windows(2).map(|pair| Segment {
            start: pair[0],
            end: pair[1],
        });
        pairs.collect::<Vec<_>>()
    };
    match command {
        "inspect.isocurve" => listed(&reply["curves"]).flat_map(chain).collect(),
        "inspect.curvature_comb" => listed(&reply["combs"])
            .flat_map(|comb| {
                let teeth = listed(&comb["teeth"]).flat_map(chain);
                teeth.chain(chain(&comb["envelope"])).collect::<Vec<_>>()
            })
            .collect(),
        layout::CONTROL_NET => {
            let rows: Vec<_> = listed(&reply["control_points"]).collect();
            let width = rows.first().map_or(0, |row| listed(row).count());
            let columns = (0..width).map(|column| {
                let points = rows.iter().map(|row| row[column].clone());
                Value::Array(points.collect())
            });
            let columns: Vec<_> = columns.collect();
            rows.into_iter().chain(&columns).flat_map(chain).collect()
        }
        _ => Vec::new(),
    }
}

fn report_verdict(command: &str, reply: &Value) -> Option<Verdict> {
    let is_complete = reply["complete"] != false;
    let (is_good, text) = match command {
        "inspect.thickness" => {
            let wanted = rounded(&reply["analysis"]["min"]);
            let thinnest = &reply["thinnest"]["thickness"];
            let is_thin =
                listed(&reply["bodies"]).any(|body| listed(&body["thin_places"]).next().is_some());
            let measured = thinnest
                .is_number()
                .then(|| format!(" The thinnest is {} mm.", rounded(thinnest)));
            let measured = measured.unwrap_or_default();
            if is_thin {
                (
                    false,
                    format!("Walls are thinner than {wanted} mm.{measured}"),
                )
            } else {
                (
                    true,
                    format!("No wall is thinner than {wanted} mm.{measured}"),
                )
            }
        }
        "inspect.overhang.report" => {
            let angle = rounded(&reply["angle_deg"]);
            match listed(&reply["faces"]).count() {
                0 => (true, format!("No face leans out more than {angle}°.")),
                1 => (
                    false,
                    format!("1 face leans out more than {angle}° and needs support."),
                ),
                count => (
                    false,
                    format!("{count} faces lean out more than {angle}° and need support."),
                ),
            }
        }
        "inspect.interference" => match listed(&reply["interferences"]).count() {
            0 => (true, "No bodies are inside each other.".to_owned()),
            1 => (false, "2 bodies are inside each other.".to_owned()),
            count => (
                false,
                format!("{count} pairs of bodies are inside each other."),
            ),
        },
        _ => return None,
    };
    let is_checked = is_complete && listed(&reply["unchecked"]).next().is_none();
    Some(if is_checked {
        Verdict { is_good, text }
    } else {
        Verdict {
            is_good: false,
            text: format!("{text} Some places could not be checked."),
        }
    })
}

fn matching(text: &str) -> Vec<SearchChoice> {
    let text = text.to_lowercase();
    let words: Vec<_> = text.split_whitespace().collect();
    let groups = layout::GROUPS.iter().chain([&layout::SKETCH]);
    let mut found: Vec<SearchChoice> = Vec::new();
    for group in groups {
        for menu in group.menus {
            for operation in menu.operations {
                let choice = SearchChoice {
                    id: operation.command.into(),
                    label: operation.title.into(),
                    detail: format!("{} › {}", group.title, menu.title).into(),
                };
                let place = format!("{} {}", choice.label, choice.detail).to_lowercase();
                let is_known = found.iter().any(|other| other.id == choice.id);
                if !is_known && words.iter().all(|word| place.contains(word)) {
                    found.push(choice);
                }
            }
        }
    }
    found.sort_by_key(|choice| !choice.label.to_lowercase().starts_with(text.trim()));
    found
}

impl Tools {
    #[cfg(test)]
    pub(crate) fn awaits_preview(&self) -> bool {
        self.form.as_ref().is_some_and(|open| open.is_waiting)
    }

    pub fn needs_panel(&self) -> bool {
        self.form.is_some()
            || self.report.is_some()
            || self.drawing.as_ref().is_some_and(Drawing::has_sides)
    }

    pub fn is_in_use(&self) -> bool {
        self.form.is_some() || self.drawing.is_some()
    }

    /// Whether Enter would end what a person is doing.
    pub fn can_confirm(&self) -> bool {
        self.form.is_some() || self.drawing.as_ref().is_some_and(Drawing::is_open_ended)
    }
}

impl PartCanvas {
    pub(crate) fn active_sketch(&self) -> Option<&Sketch> {
        self.part.as_ref()?.active_sketch.as_ref()
    }

    /// How near a click has to be to a line of the part, in millimetres.
    pub(crate) fn reach(&self) -> f32 {
        self.camera.map_or(0., |camera| REACH / camera.scale)
    }

    /// Whether the engine is reading a file that a person chose.
    pub(crate) fn is_reading_file(&self, cx: &App) -> bool {
        let open = self.tools.form.as_ref().filter(|open| open.is_running);
        open.is_some_and(|open| open.form.read(cx).takes_file())
    }

    pub(crate) fn form_in_use(&self) -> Option<&Entity<OperationForm>> {
        let open = self.tools.form.as_ref();
        open.filter(|open| !open.is_running).map(|open| &open.form)
    }

    pub(crate) fn close_tools(&mut self) {
        self.tools.form = None;
        self.tools.drawing = None;
        self.tools.report = None;
        self.tools.preview = None;
        self.tools.removed = None;
    }

    pub(crate) fn unavailable(&self, operation: &Operation, cx: &App) -> Option<SharedString> {
        if operation.is_for_sketch() && self.active_plane().is_none() {
            return Some("Start a sketch first".into());
        }
        self.refusal(operation.command, cx)
    }

    pub(crate) fn run_tool_action(
        &mut self,
        action: &RunTool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_tool(&action.command, window, cx);
    }

    pub(crate) fn run_tool(&mut self, command: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_on_sheet() && command == layout::DIMENSION {
            let tool = SheetTool::Dimension;
            self.use_sheet_tool(&UseSheetTool { tool }, window, cx);
            return;
        }
        if self.refuses_on_sheet(cx) {
            return;
        }
        let command = if self.active_plane().is_some() {
            for_sketch(command)
        } else {
            command
        };
        let Some(operation) = layout::operation(command) else {
            let notice = format!("Zee has no tool named {command}.");
            self.design
                .update(cx, |design, cx| design.show_notice(notice, cx));
            return;
        };
        if let Some(reason) = self.unavailable(operation, cx) {
            let notice = format!("{} is not available: {reason}", operation.title);
            self.design
                .update(cx, |design, cx| design.show_notice(notice, cx));
            return;
        }
        self.close_form(window, cx);
        self.hide_motion(cx);
        self.tools.report = None;
        let was_drawing = self.tools.drawing.take();
        match operation.kind {
            Kind::Draw(..) => {
                let is_same =
                    was_drawing.is_some_and(|drawing| drawing.operation.command == command);
                if !is_same {
                    self.tools.selection.clear();
                    self.tools.drawing = Drawing::new(operation);
                }
            }
            Kind::Report => self.run_report(operation, json!({}), cx),
            Kind::MotionStudy => self.new_study(cx),
            Kind::MaterialLibrary => window.dispatch_action(Box::new(OpenMaterialLibrary), cx),
            Kind::Form(_) | Kind::Check(_) => self.start_form(operation, None, window, cx),
        }
        cx.notify();
    }

    /// Starts a tool with a name filled in, such as the sketch to extrude.
    pub(crate) fn start_named(
        &mut self,
        command: &'static str,
        field: &'static str,
        name: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(operation) = layout::operation(command) else {
            return;
        };
        self.close_tools();
        self.hide_motion(cx);
        self.tools.selection.clear();
        self.start_form(operation, Some((field, name.clone())), window, cx);
        cx.notify();
    }

    fn run_report(
        &mut self,
        operation: &'static Operation,
        mut arguments: Value,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let mut command = operation.command;
        match command {
            layout::SURFACE_TYPES => return self.show_surface_types(operation, session, cx),
            layout::ACCESSIBILITY => return self.show_reach(operation, &arguments, cx),
            // The engine draws the net only in its own window.
            layout::CONTROL_NET => {
                command = "model.control_net";
                arguments = json!({ "face": arguments["faces"][0] });
            }
            "measure" => arguments["summary"] = json!(true),
            layout::BILL => arguments = json!({ "mass": true, "levels": "flat" }),
            "inspect.thickness" => arguments["places"] = json!(MOST_PLACES),
            _ => {}
        }
        let reply = session.update(cx, |session, cx| session.query(command, arguments, cx));
        self.tools._start = Some(cx.spawn(async move |this, cx| {
            let reply = reply.await;
            let shown = this.update(cx, |this, cx| {
                match reply {
                    Ok(reply) => {
                        let seen = this.seen_part();
                        let places = report_places(operation.command, &reply);
                        let faces = seen.as_ref().map(|seen| faulty_faces(&places, seen));
                        let bill = (operation.command == layout::BILL).then(|| bill_of(&reply));
                        this.tools.report = Some(Report {
                            title: operation.title,
                            bill,
                            verdict: report_verdict(operation.command, &reply),
                            rows: report_rows(operation.command, &reply),
                            places,
                            part: this.part.clone(),
                            seen,
                            faces: faces.unwrap_or_default(),
                            colors: Vec::new(),
                            curves: report_curves(operation.command, &reply),
                        });
                    }
                    Err(error) => this
                        .design
                        .update(cx, |design, cx| design.show_error(&error, cx)),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its report: {error}");
            }
        }));
    }

    /// Bodies that are in no component, although the design has some.
    fn loose_bodies(&self) -> Vec<SharedString> {
        let Some(part) = &self.part else {
            return Vec::new();
        };
        let bodies = part.bodies.iter();
        let loose = bodies.clone().filter(|body| body.within.is_empty());
        if loose.clone().count() == bodies.count() {
            return Vec::new();
        }
        loose.map(|body| body.name.clone()).collect()
    }

    /// The list with a note about what it leaves out. The note follows the part
    /// on the screen, which can be a moment behind the engine.
    pub(crate) fn bill(&self) -> Option<BillOfMaterials> {
        let mut bill = self.tools.report.as_ref()?.bill.clone()?;
        let loose = self.loose_bodies();
        if !loose.is_empty() {
            let names = loose.iter().map(|name| name.as_ref()).collect::<Vec<_>>();
            let names = names.join(", ");
            let note = format!("Not listed, as it is in no component: {names}.");
            bill.notes.insert(0, note.into());
        }
        Some(bill)
    }

    fn render_bill(&self, bill: &BillOfMaterials, cx: &Context<Self>) -> AnyElement {
        let export = cx.listener(|this, _, _, cx| this.export_bill(cx));
        let close = cx.listener(|this, _, _, cx| {
            this.tools.report = None;
            cx.notify();
        });
        let list = render_bill(bill, export, close, cx);
        let has_loose_bodies = !self.loose_bodies().is_empty();
        v_flex()
            .w_full()
            .gap_1()
            .child(list)
            .when(has_loose_bodies, |list| {
                list.child(
                    div().debug_selector(|| "list-loose-bodies".into()).child(
                        Button::new("list-loose-bodies", "Make One Component of Loose Bodies")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| this.list_loose_bodies(cx))),
                    ),
                )
            })
            .into_any_element()
    }

    fn export_bill(&mut self, cx: &mut Context<Self>) {
        let report = self.tools.report.as_ref();
        let Some(bill) = report.and_then(|report| report.bill.as_ref()) else {
            return;
        };
        let written = bill.write_beside(self.design.read(cx).abs_path());
        self.design.update(cx, |design, cx| match written {
            Ok(path) => design.show_notice(format!("The list is in {}.", path.display()), cx),
            Err(error) => design.show_error(&error, cx),
        });
    }

    /// Makes a component of the bodies that the list leaves out, and lists the
    /// parts again.
    fn list_loose_bodies(&mut self, cx: &mut Context<Self>) {
        let gathered = self
            .design
            .update(cx, |design, cx| design.change(GATHER_BODIES, json!({}), cx));
        cx.spawn(async move |this, cx| {
            if gathered.await.is_none() {
                return;
            }
            let listed = this.update(cx, |this, cx| {
                if let Some(operation) = layout::operation(layout::BILL) {
                    this.run_report(operation, json!({}), cx);
                }
            });
            if let Err(error) = listed {
                log::debug!("the design closed before its bodies were gathered: {error}");
            }
        })
        .detach();
    }

    fn names(&self, cx: &App) -> Names {
        let mut names = Names {
            folder: self.design.read(cx).project_folder(cx),
            occurrences: self.components.occurrence_names(),
            components: self.components.names(),
            links: self.components.linked_names(),
            views: self.components.view_names(),
            pictures: self.picture_names(),
            scans: self.scan_names(),
            joints: self.joints.names(),
            origins: self.joints.origins(),
            ..Names::default()
        };
        if let Some(session) = self.session(cx)
            && let Some(history) = &session.read(cx).state().history
        {
            for step in &history.steps {
                names.steps.push(step.name.clone());
                match step.kind.as_ref() {
                    "Sketch" => names.sketches.push(step.name.clone()),
                    "ConstructionPlane" => names.planes.push(step.name.clone()),
                    "ConstructionAxis" => names.axes.push(step.name.clone()),
                    _ => {}
                }
            }
        }
        names
    }

    /// The sketch that a person means without choosing one.
    fn meant_sketch(&self, cx: &App) -> Option<SharedString> {
        if let Some(sketch) = self.active_sketch() {
            return Some(sketch.name.clone());
        }
        let session = self.session(cx)?;
        let history = session.read(cx).state().history.as_ref()?;
        let mut steps = history.steps.iter();
        let step = steps.find(|step| Some(&step.id) == self.selected_step.as_ref())?;
        (step.kind == "Sketch").then(|| step.name.clone())
    }

    fn start_form(
        &mut self,
        operation: &'static Operation,
        chosen: Option<(&'static str, SharedString)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let sketch = self.meant_sketch(cx);
        let active = self.active_sketch().map(|sketch| sketch.id);
        let named = chosen.as_ref().and_then(|(_, name)| {
            let mut sketches = self.part.as_ref()?.sketches.iter();
            Some(sketches.find(|sketch| sketch.name == *name)?.id)
        });
        let joins = self.sketch_on_body.is_some()
            && active
                .or(named)
                .is_none_or(|sketch| Some(sketch) == self.sketch_on_body);
        // The result shows from the side, so the sketch ends first.
        let finished = (active.is_some() && !operation.is_for_sketch()).then(|| {
            self.design.update(cx, |design, cx| {
                design.change("sketch.finish", json!({}), cx)
            })
        });
        self.tools._start = Some(cx.spawn_in(window, async move |this, cx| {
            if let Some(finished) = finished
                && finished.await.is_none()
            {
                return;
            }
            let details = async {
                let details = session.update(cx, |session, cx| {
                    let id = json!({ "id": operation.command });
                    session.query_as::<CommandDetails>("describe_command", id, cx)
                });
                let details = details.await?;
                let catalog = read_catalog(operation, &session, cx).await?;
                anyhow::Ok((details, catalog))
            }
            .await;
            let opened = this.update_in(cx, |this, window, cx| match details {
                Ok((details, catalog)) => {
                    let selection = std::mem::take(&mut this.tools.selection);
                    let mut names = this.names(cx);
                    names.catalog = catalog;
                    names.standards = *Standards::get_global(cx);
                    let mut form = OperationForm::new(operation, &details, names, &selection);
                    if let Some(sketch) = sketch {
                        form.choose("sketch", sketch);
                    }
                    if joins {
                        form.choose("operation", "join");
                    }
                    if let Some((field, name)) = chosen {
                        form.choose(field, name);
                    }
                    this.open_form(form, window, cx);
                }
                Err(error) => this
                    .design
                    .update(cx, |design, cx| design.show_error(&error, cx)),
            });
            if let Err(error) = opened {
                log::debug!("the design closed before the tool opened: {error}");
            }
        }));
    }

    fn open_form(&mut self, form: OperationForm, window: &mut Window, cx: &mut Context<Self>) {
        let version = self
            .session(cx)
            .map_or(0, |session| session.read(cx).design_version());
        let form = cx.new(|_| form);
        let events = [
            cx.observe_in(&form, window, Self::form_changed),
            cx.subscribe_in(&form, window, |this, _, event, window, cx| match event {
                FormEvent::Submitted => this.confirm_form(window, cx),
                FormEvent::Cancelled => {
                    this.close_form(window, cx);
                }
                FormEvent::GatherBodies => this.gather_bodies(window, cx),
            }),
        ];
        self.tools.form = Some(OpenForm {
            form: form.clone(),
            tried: None,
            version,
            is_running: false,
            preview: None,
            is_waiting: false,
            _events: events,
        });
        form.update(cx, |form, cx| {
            form.start(window, cx);
            cx.notify();
        });
        cx.notify();
    }

    pub(crate) fn close_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.tools._start = None;
        self.tools.preview = None;
        self.tools.removed = None;
        let was_open = self.tools.form.take().is_some();
        if was_open {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
        was_open
    }

    /// Shows what the values in the form would make.
    fn form_changed(
        &mut self,
        form: Entity<OperationForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
        form.update(cx, |form, cx| {
            form.edit_next(window, cx);
            form.follow_distances(cx);
        });
        let (operation, arguments) = {
            let form = form.read(cx);
            (form.operation, form.arguments(cx).ok())
        };
        let Some(open) = self.tools.form.as_mut().filter(|open| !open.is_running) else {
            return;
        };
        if open.tried == arguments {
            return;
        }
        // An arrow would start the preview anew with every move, and nothing
        // would show before it rests. The end of the preview comes back here.
        let is_dragged = self.dragged.is_some();
        if is_dragged && open.is_waiting {
            return;
        }
        open.tried = arguments.clone();
        open.preview = None;
        open.is_waiting = false;
        let Some(arguments) = arguments else {
            self.tools.preview = None;
            self.tools.removed = None;
            return;
        };
        if operation.is_instant {
            self.confirm_form(window, cx);
            return;
        }
        if matches!(operation.kind, Kind::Check(_)) || operation.is_beside_design() {
            return;
        }
        let Some(session) = self.session(cx) else {
            return;
        };
        let preview = cx.spawn(async move |this, cx| {
            if !is_dragged {
                cx.background_executor().timer(PREVIEW_DELAY).await;
            }
            // As a body of its own, a cut shows what it takes away.
            let as_body = (arguments["operation"] == "cut").then(|| {
                let mut arguments = arguments.clone();
                arguments["operation"] = json!("new");
                arguments
            });
            let part = session.update(cx, |session, cx| {
                session.preview(operation.command, arguments, Part::read, cx)
            });
            let part = part.await;
            let removed = match as_body {
                Some(arguments) => {
                    let whole = session.update(cx, |session, cx| {
                        session.preview(operation.command, arguments, Part::read, cx)
                    });
                    whole.await.ok()
                }
                None => None,
            };
            let shown = this.update(cx, |this, cx| {
                if let Some(open) = &mut this.tools.form {
                    open.is_waiting = false;
                }
                let removed = removed.zip(this.part.as_ref());
                this.tools.removed = removed.map(|(whole, part)| Arc::new(whole.added_to(part)));
                let refusal = match part {
                    Ok(part) => {
                        this.tools.preview = Some(Arc::new(part));
                        None
                    }
                    Err(error) => {
                        this.tools.preview = None;
                        Some(first_line(&error))
                    }
                };
                form.update(cx, |form, cx| {
                    form.refusal = refusal;
                    cx.notify();
                });
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its preview: {error}");
            }
        });
        if let Some(open) = &mut self.tools.form {
            open.preview = Some(preview);
            open.is_waiting = true;
        }
    }

    fn confirm_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.tools.form.as_mut().filter(|open| !open.is_running) else {
            return;
        };
        let form = open.form.read(cx);
        let operation = form.operation;
        let Ok(arguments) = form.arguments(cx) else {
            return;
        };
        if matches!(operation.kind, Kind::Check(_)) {
            self.close_form(window, cx);
            self.run_report(operation, arguments, cx);
            return;
        }
        let repeats = operation.is_instant && form.picks().next().is_some();
        open.is_running = true;
        open.preview = None;
        let changed = self.design.update(cx, |design, cx| {
            design.change(operation.command, arguments, cx)
        });
        cx.spawn_in(window, async move |this, cx| {
            let reply = changed.await;
            let done = this.update_in(cx, |this, window, cx| {
                let Some(reply) = reply else {
                    // The design says why. The values stay, to be corrected.
                    if operation.is_instant {
                        this.close_form(window, cx);
                    } else if let Some(open) = &mut this.tools.form {
                        open.is_running = false;
                    }
                    return;
                };
                let preview = this.tools.preview.take();
                this.close_form(window, cx);
                // It stays until the part itself has arrived.
                let waits = !operation.is_beside_design() && !this.has_new_scene(cx);
                this.tools.preview = preview.filter(|_| waits);
                if OPENERS.contains(&operation.command) {
                    this.open_cage(Some(operation.command), cx);
                } else if operation.is_beside_design() {
                    this.load_remarks(cx);
                }
                if operation.command == layout::EXTRUDE {
                    this.sketch_on_body = None;
                }
                if repeats && operation.command != "sketch.delete" {
                    this.tools.selection.clear();
                    this.start_form(operation, None, window, cx);
                }
                if let Some(notice) = notice_for(operation.command, &reply) {
                    this.design
                        .update(cx, |design, cx| design.show_notice(notice, cx));
                }
                if let Some(step) = reply["feature"].as_u64() {
                    this._load_step = this.show_step(step.to_string().into(), cx);
                }
            });
            if let Err(error) = done {
                log::debug!("the design closed before its change ended: {error}");
            }
        })
        .detach();
    }

    /// Puts the bodies outside of components into one, and starts the tool again.
    fn gather_bodies(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.tools.form else {
            return;
        };
        let operation = open.form.read(cx).operation;
        self.close_form(window, cx);
        let gathered = self
            .design
            .update(cx, |design, cx| design.change(GATHER_BODIES, json!({}), cx));
        cx.spawn_in(window, async move |this, cx| {
            let Some(reply) = gathered.await else {
                return;
            };
            let shown = this.update_in(cx, |this, window, cx| {
                if let Some(notice) = notice_for(GATHER_BODIES, &reply) {
                    this.design
                        .update(cx, |design, cx| design.show_notice(notice, cx));
                }
                this.start_form(operation, None, window, cx);
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its bodies were gathered: {error}");
            }
        })
        .detach();
    }

    fn has_new_scene(&self, cx: &App) -> bool {
        self.session(cx)
            .is_some_and(|session| session.read(cx).design_version() == self.scene_version)
    }

    /// Keeps the tools in step with a part that has changed.
    pub(crate) fn refresh_tools(&mut self, cx: &mut Context<Self>) {
        self.tools.pending.clear();
        self.tools.preview = None;
        self.tools.removed = None;
        self.tools.selection.clear();
        // Some checks count as a change for the engine, but the part is the same.
        let is_about = |report: &Report| {
            let parts = report.part.as_ref().zip(self.part.as_ref());
            parts.is_some_and(|(before, now)| now.has_shape_of(before))
        };
        if !self.tools.report.as_ref().is_some_and(is_about) {
            self.tools.report = None;
        }
        if self.active_plane().is_none() {
            self.tools.drawing = None;
            self.tools.dimension = None;
        }
        let version = self
            .session(cx)
            .map_or(0, |session| session.read(cx).design_version());
        let is_outdated = self.tools.form.as_ref().is_some_and(|open| {
            // What was picked may be gone.
            !open.is_running
                && open.version != version
                && open.form.read(cx).picks().next().is_some()
        });
        if is_outdated {
            self.tools.form = None;
        } else if let Some(open) = &mut self.tools.form {
            open.tried = None;
            open.version = version;
            open.form.update(cx, |_, cx| cx.notify());
        }
        self.load_components(cx);
    }

    /// Enter ends a curve with any number of points, and accepts a form.
    pub(crate) fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(drawing) = &mut self.tools.drawing {
            let outline = drawing.outline();
            let command = drawing.operation.command;
            if let Some(parameters) = drawing.finish() {
                self.draw(command, outline, parameters, cx);
            }
        } else if let Some(open) = &self.tools.form {
            open.form.clone().update(cx, |form, cx| form.submit(cx));
        } else {
            cx.propagate();
        }
    }

    /// Takes back the last thing a person began. Returns whether there was one.
    pub(crate) fn cancel_tool(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(drawing) = &mut self.tools.drawing {
            if drawing.has_points() {
                drawing.clear();
            } else {
                self.tools.drawing = None;
            }
            return true;
        }
        if self.close_form(window, cx) {
            return true;
        }
        self.tools.report.take().is_some() || !std::mem::take(&mut self.tools.selection).is_empty()
    }

    pub(crate) fn delete_selection(&mut self, cx: &mut Context<Self>) {
        if self.is_on_sheet() {
            self.delete_from_sheet(cx);
            return;
        }
        if self.is_sculpting() {
            let edit = SculptEdit::Delete;
            self.sculpt(&Sculpt { edit }, cx);
            return;
        }
        if self.active_plane().is_some() {
            let entities: Vec<_> = self
                .tools
                .selection
                .iter()
                .filter_map(|pick| match &pick.item {
                    PickedItem::Curve { id, .. } | PickedItem::SketchPoint(id) => Some(id.as_ref()),
                    _ => None,
                })
                .collect();
            if !entities.is_empty() {
                let entities = json!({ "entities": entities });
                self.change("sketch.delete", entities, cx);
            }
            return;
        }
        if let Some(step) = self.selected_history_step(cx).map(|step| step.name) {
            let features = json!({ "features": [step.as_ref()] });
            self.change("timeline.delete", features, cx);
        }
    }

    pub(crate) fn find_tool(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refuses_on_sheet(cx) {
            return;
        }
        let this = cx.weak_entity();
        let picker = search_picker(
            "Find a tool…",
            |text, _| Task::ready(Ok(matching(&text))),
            move |choice, window, cx| {
                let run = this.update(cx, |this, cx| this.run_tool(&choice.id, window, cx));
                if let Err(error) = run {
                    log::debug!("the design closed before the choice: {error}");
                }
            },
            window,
            cx,
        );
        window.focus(&picker.focus_handle(cx), cx);
        let dismissed =
            cx.subscribe_in(&picker, window, |this, _, _: &DismissEvent, window, cx| {
                this.tools.search = None;
                window.focus(&this.focus_handle, cx);
                cx.notify();
            });
        self.tools.search = Some((picker, dismissed));
        cx.notify();
    }

    fn draw(
        &mut self,
        command: &str,
        outline: Vec<Position>,
        parameters: Value,
        cx: &mut Context<Self>,
    ) {
        self.tools.pending.push(outline);
        let drawn = self
            .design
            .update(cx, |design, cx| design.change(command, parameters, cx));
        cx.spawn(async move |this, cx| {
            if drawn.await.is_none()
                && let Err(error) = this.update(cx, |this, cx| {
                    this.tools.pending.clear();
                    cx.notify();
                })
            {
                log::debug!("the design closed before its curve was drawn: {error}");
            }
        })
        .detach();
        cx.notify();
    }

    fn add_point(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let at = self.sketch_position(position);
        let (Some(at), Some(drawing)) = (at, &mut self.tools.drawing) else {
            return;
        };
        drawing.pointer = Some(at);
        let (command, outline) = (drawing.operation.command, drawing.outline());
        if let Some(parameters) = drawing.add(at) {
            self.draw(command, outline, parameters, cx);
        }
        cx.notify();
    }

    /// Takes a press of the mouse while a drawing tool is on.
    pub(crate) fn press_drawing(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.tools.pressed = Some(position);
        self.tools.pointer = position;
        self.add_point(position, cx);
    }

    /// The end of a drag is a point too, but the end of a click is not.
    pub(crate) fn release_drawing(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(pressed) = self.tools.pressed.take() else {
            return;
        };
        let moved = position - pressed;
        let is_drag = moved.x.as_f32().hypot(moved.y.as_f32()) > REACH;
        let is_started = self.tools.drawing.as_ref().is_some_and(Drawing::has_points);
        if is_drag && is_started {
            self.add_point(position, cx);
        }
    }

    /// Follows the mouse. Returns whether a drawing tool is on.
    pub(crate) fn move_drawing(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        if self.tools.drawing.is_none() {
            return false;
        }
        let at = self.sketch_position(position);
        self.tools.snap = self.sketch_snap(position);
        let Some(drawing) = &mut self.tools.drawing else {
            return false;
        };
        drawing.pointer = at;
        self.tools.pointer = position;
        cx.notify();
        true
    }

    pub(crate) fn selected_face(&self) -> Option<(Vector, bool)> {
        match &self.tools.selection.last()?.item {
            PickedItem::Face { point, is_flat, .. } => Some((*point, *is_flat)),
            _ => None,
        }
    }

    pub(crate) fn has_selected_edge(&self) -> bool {
        let last = self.tools.selection.last();
        last.is_some_and(|pick| matches!(pick.item, PickedItem::Edge { .. }))
    }

    pub(crate) fn selected_plane(&self) -> Option<SharedString> {
        match &self.tools.selection.last()?.item {
            PickedItem::Plane(name) => Some(name.clone()),
            _ => None,
        }
    }

    /// Takes a click: for the open form, or else to select something.
    pub(crate) fn click_at(
        &mut self,
        position: Point<Pixels>,
        extends: bool,
        cx: &mut Context<Self>,
    ) {
        let (Some(camera), Some(part)) = (self.camera, self.seen_part()) else {
            return;
        };
        let ray = camera.ray(position - self.bounds.origin, self.bounds.size);
        let reach = self.reach();
        cx.notify();
        if let Some(open) = self.tools.form.as_ref().filter(|open| !open.is_running) {
            let form = open.form.clone();
            let (accepted, wants_place, snaps) = {
                let form = form.read(cx);
                (form.accepts(), form.wants_place(), form.snaps())
            };
            let pick = if accepted == [Pickable::Spot] {
                let at = self.sketch_position(position);
                self.active_plane()
                    .zip(at)
                    .map(|(plane, at)| Pick::spot(plane, at, reach.into()))
            } else {
                part.pick(ray, reach, accepted)
            };
            let Some(mut pick) = pick else {
                return;
            };
            self.tools.snap = None;
            if snaps
                && let PickedItem::Face {
                    index,
                    point,
                    is_flat: true,
                    ..
                } = pick.item
            {
                let exact = part.snap_on_face(ray, SNAP / REACH * reach);
                let plane = part.plane_of(index, point);
                self.tools.snap = exact;
                pick = pick.snapped_to(exact, plane, reach.into());
            }
            if wants_place {
                let seen = part.face_at(ray).map(|(_, point)| point);
                self.pick_place(form, pick, seen, cx);
            } else {
                form.update(cx, |form, cx| form.take_pick(pick, cx));
            }
            return;
        }
        let accepted: &[Pickable] = if part.active_sketch.is_some() {
            &[Pickable::SketchPoint, Pickable::Curve]
        } else {
            &[Pickable::Edge, Pickable::Face, Pickable::Plane]
        };
        let pick = part.pick(ray, reach, accepted);
        let selection = &mut self.tools.selection;
        if !extends {
            selection.clear();
        }
        if let Some(pick) = pick {
            match selection.iter().position(|other| other.is_same(&pick)) {
                Some(same) => {
                    selection.remove(same);
                }
                None => selection.push(pick),
            }
        }
    }

    /// Shows where a click would go, before it.
    pub(crate) fn hover_snap(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let open = self.tools.form.as_ref().filter(|open| !open.is_running);
        let snap = open
            .filter(|open| open.form.read(cx).snaps())
            .and_then(|_| {
                let ray = self
                    .camera?
                    .ray(position - self.bounds.origin, self.bounds.size);
                let part = self.seen_part()?;
                part.snap_on_face(ray, SNAP / REACH * self.reach())
            });
        if snap != self.tools.snap {
            self.tools.snap = snap;
            cx.notify();
        }
    }

    /// The exact place under the mouse, while a tool can use it.
    pub(crate) fn shown_snap(&self) -> Option<Snap> {
        let is_placing = self.tools.form.is_some() || self.tools.drawing.is_some();
        self.tools.snap.filter(|_| is_placing)
    }

    /// A small square around that place, as large at every zoom.
    pub(crate) fn snap_mark(&self, camera: &Camera) -> Vec<Segment> {
        let Some(snap) = self.shown_snap() else {
            return Vec::new();
        };
        let size = SNAP_MARK / camera.scale;
        let corner = |right: f32, up: f32| {
            let aside = add(
                scaled(camera.right, right * size),
                scaled(camera.up, up * size),
            );
            add(snap.point, aside)
        };
        let corners = [
            corner(-1., -1.),
            corner(1., -1.),
            corner(1., 1.),
            corner(-1., 1.),
        ];
        let next = corners.into_iter().cycle().skip(1);
        let sides = corners.into_iter().zip(next);
        sides.map(|(start, end)| Segment { start, end }).collect()
    }

    /// A joint needs to know on which component a place is.
    fn pick_place(
        &mut self,
        form: Entity<OperationForm>,
        pick: Pick,
        seen: Option<Vector>,
        cx: &mut Context<Self>,
    ) {
        let (kind, point) = match pick.item {
            PickedItem::Face { point, .. } => ("face", point),
            // On a round edge, `edge` would be the rim and not the center.
            PickedItem::Edge { point, .. } if pick.is_straight() => ("edge", point),
            PickedItem::Edge { point, .. } => ("circle", point),
            _ => return,
        };
        let (Some(session), Some(camera)) = (self.session(cx), self.camera) else {
            return;
        };
        // The engine looks only ahead, so the ray starts in front of the part.
        let origin = add(seen.unwrap_or(point), camera.back());
        let direction = camera.back().map(|side| -side);
        let rays = json!({ "rays": [{ "origin": origin, "dir": direction }] });
        let hits = session.update(cx, |session, cx| {
            session.query_as::<PickReply>("view.pick", rays, cx)
        });
        cx.spawn(async move |this, cx| {
            let hit = hits
                .await
                .map(|reply| reply.hits.into_iter().flatten().next());
            let held = this.read_with(cx, |this, _| match &hit {
                Ok(Some(hit)) => this.components.held_by_joint(&hit.path),
                _ => None,
            });
            let held = held.ok().flatten();
            form.update(cx, |form, cx| {
                form.offers_component = matches!(
                    &hit,
                    Ok(Some(hit)) if hit.occurrence_name.is_none()
                );
                form.refusal = match hit {
                    Ok(Some(PickHit {
                        occurrence_name: Some(occurrence),
                        ..
                    })) => {
                        let occurrence = held.unwrap_or(occurrence);
                        let item = PickedItem::Place {
                            occurrence,
                            kind,
                            point,
                        };
                        let outline = pick.outline;
                        form.take_pick(Pick { item, outline }, cx);
                        None
                    }
                    Ok(Some(_)) => Some(
                        "This body is in no component yet, and joints hold only components.".into(),
                    ),
                    Ok(None) => Some("Click a little further inside the part.".into()),
                    Err(error) => Some(first_line(&error)),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// What stands out on the canvas: the selection, or what the form holds.
    pub(crate) fn highlights(&self, cx: &App) -> (Vec<usize>, Vec<Segment>) {
        let picks: Vec<_> = match &self.tools.form {
            Some(open) => open.form.read(cx).picks().cloned().collect(),
            None => self.tools.selection.clone(),
        };
        let faces = picks.iter().filter_map(|pick| match pick.item {
            PickedItem::Face { index, .. } => Some(index),
            _ => None,
        });
        let faces = faces.collect();
        (
            faces,
            picks.into_iter().flat_map(|pick| pick.outline).collect(),
        )
    }

    /// Crosses at the places that a check found, as large at every zoom.
    pub(crate) fn report_marks(&self, camera: &Camera) -> Vec<Segment> {
        let places = self.report_shown().map(|report| report.places.as_slice());
        let size = PLACE_MARK / camera.scale;
        let (right, up) = (scaled(camera.right, size), scaled(camera.up, size));
        let arms = [add(right, up), subtract(right, up)];
        let places = places.unwrap_or_default().iter();
        places
            .flat_map(|place| {
                arms.map(|arm| Segment {
                    start: subtract(place.at, arm),
                    end: add(place.at, arm),
                })
            })
            .collect()
    }

    fn report_shown(&self) -> Option<&Report> {
        let report = self.tools.report.as_ref();
        report.filter(|_| !self.motion.is_shown() && self.playback.is_none())
    }

    pub(crate) fn report_verdict(&self) -> Option<&Verdict> {
        self.report_shown()?.verdict.as_ref()
    }

    /// The faces that a report is about, by their numbers in a part.
    pub(crate) fn report_faces(&self, part: &Arc<Part>) -> Vec<usize> {
        let Some(report) = self.report_shown() else {
            return Vec::new();
        };
        let is_seen = report.seen.as_ref().is_some_and(|it| Arc::ptr_eq(it, part));
        if is_seen {
            report.faces.clone()
        } else {
            faulty_faces(&report.places, part)
        }
    }

    #[cfg(test)]
    pub(crate) fn report_lines(&self) -> &[(String, String)] {
        self.report_shown().map_or(&[], |report| &report.rows)
    }

    pub(crate) fn report_curves(&self) -> Vec<Segment> {
        let report = self.report_shown();
        report.map_or_else(Vec::new, |report| report.curves.clone())
    }

    pub(crate) fn report_colors(&self, part: &Arc<Part>) -> Vec<(usize, [f32; 4])> {
        let report = self.report_shown();
        let is_seen = |seen: &Arc<Part>| Arc::ptr_eq(seen, part);
        let report = report.filter(|report| report.seen.as_ref().is_some_and(is_seen));
        report.map_or_else(Vec::new, |report| report.colors.clone())
    }

    fn show_colors(
        &mut self,
        operation: &'static Operation,
        seen: Arc<Part>,
        rows: Vec<(String, String)>,
        verdict: Option<Verdict>,
        colors: Vec<(usize, [f32; 4])>,
        cx: &mut Context<Self>,
    ) {
        self.tools.report = Some(Report {
            title: operation.title,
            bill: None,
            verdict,
            rows,
            places: Vec::new(),
            part: self.part.clone(),
            seen: Some(seen),
            faces: Vec::new(),
            colors,
            curves: Vec::new(),
        });
        cx.notify();
    }

    /// Colours the faces by what they are to the modeller.
    fn show_surface_types(
        &mut self,
        operation: &'static Operation,
        session: Entity<EngineSession>,
        cx: &mut Context<Self>,
    ) {
        #[derive(Deserialize)]
        struct Faces {
            faces: Vec<Kind>,
        }
        #[derive(Deserialize)]
        struct Kind {
            index: usize,
            surface_type: String,
        }

        let Some(seen) = self.seen_part() else {
            return;
        };
        let lists = seen.bodies.iter().map(|body| {
            let body = json!({ "body": body.name.as_ref() });
            session.update(cx, |session, cx| {
                session.query_as::<Faces>("model.faces", body, cx)
            })
        });
        let lists = futures::future::try_join_all(lists.collect::<Vec<_>>());
        self.tools._start = Some(cx.spawn(async move |this, cx| {
            let lists = lists.await;
            let shown = this.update(cx, |this, cx| {
                let lists = match lists {
                    Ok(lists) => lists,
                    Err(error) => {
                        this.design
                            .update(cx, |design, cx| design.show_error(&error, cx));
                        return;
                    }
                };
                let mut kinds: Vec<(String, usize)> = Vec::new();
                let mut colors = Vec::new();
                for (body, list) in lists.into_iter().enumerate() {
                    let faces = seen.faces.iter().enumerate();
                    let faces: Vec<_> = faces
                        .filter(|(_, face)| face.body == body)
                        .map(|(face, _)| face)
                        .collect();
                    for kind in list.faces {
                        let known = kinds
                            .iter()
                            .position(|(name, _)| *name == kind.surface_type);
                        let place = known.unwrap_or_else(|| {
                            kinds.push((kind.surface_type, 0));
                            kinds.len() - 1
                        });
                        kinds[place].1 += 1;
                        let color = BODY_COLORS[place % BODY_COLORS.len()];
                        colors.extend(faces.get(kind.index).map(|face| (*face, color)));
                    }
                }
                let rows = kinds.into_iter().enumerate().map(|(place, (name, count))| {
                    let color = COLOR_NAMES[place % COLOR_NAMES.len()];
                    (title(&name), format!("{count}, {color}"))
                });
                this.show_colors(operation, seen, rows.collect(), None, colors, cx);
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its report: {error}");
            }
        }));
    }

    /// Colours the faces by whether a straight tool can get to them.
    fn show_reach(
        &mut self,
        operation: &'static Operation,
        arguments: &Value,
        cx: &mut Context<Self>,
    ) {
        let Some(seen) = self.seen_part() else {
            return;
        };
        let from = Vector::deserialize(&arguments["direction"]).unwrap_or([0., 0., 1.]);
        let found = cx.background_spawn({
            let seen = seen.clone();
            async move { seen.reached_from(from) }
        });
        self.tools._start = Some(cx.spawn(async move |this, cx| {
            let found = found.await;
            let shown = this.update(cx, |this, cx| {
                let count = |reach| found.iter().filter(|found| **found == reach).count();
                let hidden = count(Reach::None);
                let kinds = [
                    (Reach::Full, "Reached", "green", [0.25, 0.7, 0.35, 1.]),
                    (
                        Reach::Part,
                        "Partly Reached",
                        "yellow",
                        [0.9, 0.75, 0.25, 1.],
                    ),
                    (Reach::None, "Not Reached", "red", [0.85, 0.22, 0.2, 1.]),
                ];
                let rows = kinds.map(|(reach, title, color, _)| {
                    (title.to_owned(), format!("{}, {color}", count(reach)))
                });
                let color = |reach: &Reach| {
                    let kind = kinds.iter().find(|(kind, ..)| kind == reach);
                    kind.map(|(.., color)| *color)
                };
                let colors = found.iter().enumerate();
                let colors = colors.filter_map(|(face, reach)| Some((face, color(reach)?)));
                let verdict = Verdict {
                    is_good: hidden == 0,
                    text: match hidden {
                        0 => "A straight tool gets to every face.".into(),
                        1 => "1 face is out of reach from there.".into(),
                        count => format!("{count} faces are out of reach from there."),
                    },
                };
                let colors = colors.collect();
                this.show_colors(operation, seen, rows.to_vec(), Some(verdict), colors, cx);
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its report: {error}");
            }
        }));
    }

    pub(crate) fn report_labels(&self) -> Vec<(SharedString, Vector)> {
        let places = self.report_shown().into_iter();
        places
            .flat_map(|report| &report.places)
            .take(MOST_LABELS)
            .map(|place| (place.label.clone().into(), place.at))
            .collect()
    }

    /// The curves that are not part of the sketch yet.
    pub(crate) fn drafts(&self) -> Vec<Segment> {
        let Some(plane) = self.active_plane() else {
            return Vec::new();
        };
        let drawing = self.tools.drawing.as_ref().map(Drawing::outline);
        let outlines = self.tools.pending.iter().cloned().chain(drawing);
        outlines
            .flat_map(|outline| segments_along(plane, &outline))
            .collect()
    }

    pub(crate) fn is_tool_typing(&self, cx: &App) -> bool {
        let form = self.tools.form.as_ref();
        form.is_some_and(|open| open.form.read(cx).is_editing())
            || self.tools.dimension.is_some()
            || self.variants.is_typing()
            || self.tools.search.is_some()
    }

    pub(crate) fn choice(
        &self,
        label: impl Into<SharedString>,
        cx: &Context<Self>,
        choose: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> MenuChoice {
        let this = cx.weak_entity();
        MenuChoice::new(label, move |window, cx| {
            if let Err(error) = this.update(cx, |this, cx| choose(this, window, cx)) {
                log::debug!("the design closed before the choice: {error}");
            }
        })
    }

    fn group_tools(&self, group: &'static Group, cx: &Context<Self>) -> Vec<Tool> {
        let drawing = self.tools.drawing.as_ref();
        let form = self.tools.form.as_ref();
        let in_use = drawing
            .map(|drawing| drawing.operation.command)
            .or(form.map(|open| open.form.read(cx).operation.command));
        let mut tools = Vec::new();
        for menu in group.menus {
            if !tools.is_empty() {
                tools.push(Tool::Separator);
            }
            let buttons = menu.operations.iter().filter_map(|operation| {
                // In a sketch, Extrude comes with the tools that end it.
                let action = RunTool {
                    command: operation.command.into(),
                };
                let button =
                    ToolButton::new(operation.command, operation.icon?, operation.title, action);
                let button = if operation.command == layout::RECTANGLE {
                    ToolButton::new("rectangle", IconName::Rectangle, "Rectangle", Rectangle)
                } else if operation.command == layout::EXTRUDE {
                    ToolButton::new("extrude", IconName::Extrude, "Extrude", Extrude)
                } else {
                    button
                };
                Some(Tool::Button(
                    button
                        .active(in_use == Some(operation.command))
                        .unavailable(self.unavailable(operation, cx)),
                ))
            });
            tools.extend(buttons);
            let choices = menu.operations.iter().map(|operation| {
                self.choice(operation.title, cx, |this, window, cx| {
                    this.run_tool(operation.command, window, cx)
                })
                .unavailable(self.unavailable(operation, cx))
            });
            tools.push(Tool::Menu {
                id: menu.title,
                label: menu.title.into(),
                choices: choices.collect(),
            });
        }
        tools
    }

    /// The groups of tools to choose from, or the one that belongs to what is open.
    pub(crate) fn tool_groups(&self, cx: &Context<Self>) -> Tool {
        let choices = if self.active_plane().is_some() {
            vec![MenuChoice::new(layout::SKETCH.title, |_, _| {}).on(true)]
        } else {
            let shown = self.tools.group;
            let groups = layout::GROUPS.iter().enumerate();
            let groups = groups.map(|(index, group)| {
                self.choice(group.title, cx, move |this, _, cx| {
                    this.tools.group = index;
                    cx.notify();
                })
                .on(index == shown)
            });
            groups.collect()
        };
        Tool::Switch {
            id: "tool-groups",
            choices,
        }
    }

    pub(crate) fn export_menu(&self, cx: &Context<Self>) -> Tool {
        let has_bodies = self.has_bodies();
        let choices = EXPORTS
            .into_iter()
            .map(|(title, extension, command, quality)| {
                self.choice(title, cx, move |this, _, cx| {
                    let settings =
                        quality.map_or(json!({}), |quality| json!({ "quality": quality }));
                    this.export_with(command, settings, extension, cx)
                })
                .unavailable((!has_bodies).then_some("There is no body to export"))
            });
        let blender = [
            ("Blender", true, has_bodies, "There is no body to export"),
            (
                "Blender, Freeform Cages",
                false,
                self.has_forms(cx),
                "There is no finished freeform shape",
            ),
        ];
        let blender = blender.map(|(title, is_mesh, is_there, refusal)| {
            self.choice(title, cx, move |this, _, cx| {
                let settings = json!({ "surface": is_mesh });
                this.export_with("form.blend.export", settings, "blend", cx)
            })
            .unavailable((!is_there).then_some(refusal))
        });
        Tool::Menu {
            id: "export",
            label: "Export".into(),
            choices: choices.chain(blender).collect(),
        }
    }

    pub(crate) fn toolbar(&self, cx: &Context<Self>) -> Vec<Tool> {
        if self.active_plane().is_some() {
            let finish = ToolButton::new(
                "finish-sketch",
                IconName::Check,
                "Finish Sketch",
                FinishSketch,
            );
            let extrude = ToolButton::new("extrude", IconName::Extrude, "Extrude", Extrude)
                .unavailable(self.refusal(layout::EXTRUDE, cx));
            let mut tools = vec![Tool::Button(finish), Tool::Button(extrude), Tool::Separator];
            tools.extend(self.group_tools(&layout::SKETCH, cx));
            return tools;
        }
        let sketch = match (self.selected_face(), self.selected_plane()) {
            (Some(_), _) => "Sketch on Selected Face".into(),
            (_, Some(plane)) => format!("Sketch on {plane}"),
            _ => "Sketch on Ground Plane".into(),
        };
        let refusal = self.refusal("sketch.create", cx);
        let mut planes = vec![
            ("Ground (XY)".into(), "XY".into()),
            ("Front (XZ)".into(), "XZ".into()),
            ("Side (YZ)".into(), "YZ".into()),
        ];
        planes.extend(
            self.names(cx)
                .planes
                .into_iter()
                .map(|plane| (plane.clone(), plane)),
        );
        let planes = planes.into_iter().map(|(title, plane): (SharedString, _)| {
            self.choice(title, cx, move |this, _, cx| this.sketch_on(&plane, cx))
                .unavailable(refusal.clone())
        });
        let mut tools = vec![
            Tool::Button(
                ToolButton::new("sketch", IconName::Pencil, sketch, StartSketch)
                    .unavailable(refusal.clone()),
            ),
            Tool::Menu {
                id: "sketch-plane",
                label: "Sketch On".into(),
                choices: planes.collect(),
            },
            Tool::Separator,
        ];
        let Some(group) = layout::GROUPS.get(self.tools.group) else {
            return tools;
        };
        tools.extend(self.group_tools(group, cx));
        tools
    }

    /// Asks for a file, and runs a command that writes it.
    pub(crate) fn export_with(
        &mut self,
        command: &'static str,
        mut arguments: Value,
        extension: &'static str,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let file = session.read(cx).project().with_extension(extension);
        let folder = file.parent().unwrap_or(&file);
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        let chosen = cx.prompt_for_new_path(folder, Some(&name));
        cx.spawn(async move |this, cx| {
            let exported = async {
                let Some(file) = chosen.await?? else {
                    return Ok(None);
                };
                arguments["path"] = json!(file);
                session
                    .update(cx, |session, cx| session.query(command, arguments, cx))
                    .await?;
                anyhow::Ok(Some(file))
            };
            let exported: Result<_> = exported.await;
            let shown = this.update(cx, |this, cx| {
                this.design.update(cx, |design, cx| match exported {
                    Ok(Some(file)) => {
                        design.show_notice(format!("Exported to {}.", file.display()), cx)
                    }
                    Ok(None) => {}
                    Err(error) => design.show_error(&error, cx),
                })
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its export ended: {error}");
            }
        })
        .detach();
    }

    fn edit_dimension(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let dimensions = self.active_sketch().map(|sketch| &sketch.dimensions);
        let Some(dimension) = dimensions.and_then(|dimensions| dimensions.get(index)) else {
            return;
        };
        let text = dimension.expression.to_string();
        self.tools.dimension = Some(FieldEditor::open(
            index,
            text,
            window,
            cx,
            Self::commit_dimension,
        ));
        cx.notify();
    }

    fn commit_dimension(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.tools.dimension.take() else {
            return;
        };
        let text = editing.text(cx).trim().to_owned();
        let dimensions = self.active_sketch().map(|sketch| &sketch.dimensions);
        let dimension = dimensions.and_then(|dimensions| dimensions.get(editing.index));
        if let Some(dimension) = dimension
            && !text.is_empty()
            && text != dimension.expression.as_ref()
        {
            let name = dimension.parameter.clone();
            self.set_parameter(&name, &text, cx);
        }
        cx.notify();
    }

    fn cancel_dimension(&mut self, cx: &mut Context<Self>) {
        self.tools.dimension = None;
        cx.notify();
    }

    /// What the open tool shows in the panel, above the properties.
    pub(crate) fn render_tool(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(open) = &self.tools.form {
            let title = open.form.read(cx).operation.title;
            return Some(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(Label::new(title))
                    .child(open.form.clone())
                    .into_any_element(),
            );
        }
        if let Some(drawing) = self.tools.drawing.as_ref().filter(|it| it.has_sides()) {
            let button = |id: &'static str, icon, by: i32, cx: &mut Context<Self>| {
                IconButton::new(id, icon)
                    .icon_size(IconSize::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(drawing) = &mut this.tools.drawing {
                            drawing.change_sides(by);
                            cx.notify();
                        }
                    }))
            };
            let sides = h_flex()
                .gap_1()
                .child(button("fewer-sides", IconName::Dash, -1, cx))
                .child(Label::new(drawing.sides.to_string()).size(LabelSize::Small))
                .child(button("more-sides", IconName::Plus, 1, cx));
            return Some(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(Label::new(drawing.operation.title))
                    .child(row("Sides", sides, cx))
                    .into_any_element(),
            );
        }
        let report = self.tools.report.as_ref()?;
        if let Some(bill) = &self.bill() {
            return Some(self.render_bill(bill, cx));
        }
        let close = IconButton::new("close-report", IconName::Close)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text("Close"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.tools.report = None;
                cx.notify();
            }));
        let title = h_flex()
            .w_full()
            .justify_between()
            .child(Label::new(report.title))
            .child(close);
        let mut rows = v_flex().w_full().gap_0p5().child(title);
        if let Some(verdict) = &report.verdict {
            rows = rows.child(render_verdict(verdict));
        }
        for (name, value) in &report.rows {
            let value = Label::new(value.clone()).size(LabelSize::Small);
            rows = rows.child(row(name.clone(), value, cx));
        }
        Some(rows.into_any_element())
    }

    pub(crate) fn render_dimensions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dimensions = self.active_sketch()?.dimensions.clone();
        if dimensions.is_empty() {
            return None;
        }
        let mut rows = v_flex().w_full().gap_0p5().child(Label::new("Dimensions"));
        for (index, dimension) in dimensions.into_iter().enumerate() {
            let editing = self.tools.dimension.as_ref();
            let value = match editing.filter(|editing| editing.index == index) {
                Some(editing) => editing.render(cx, Self::commit_dimension, Self::cancel_dimension),
                None => {
                    let value = Label::new(dimension.expression).size(LabelSize::Small);
                    editable_value(("dimension", index), value, cx)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_dimension(index, window, cx)
                        }))
                        .into_any_element()
                }
            };
            rows = rows.child(row(dimension.title, value, cx));
        }
        Some(rows.into_any_element())
    }

    #[cfg(test)]
    pub(crate) fn report_text(&self) -> String {
        let rows = self.tools.report.iter().flat_map(|report| &report.rows);
        let rows = rows.map(|(name, value)| format!("{name}: {value}"));
        rows.collect::<Vec<_>>().join("\n")
    }

    #[cfg(test)]
    pub(crate) fn form(&self) -> Option<&Entity<OperationForm>> {
        self.tools.form.as_ref().map(|open| &open.form)
    }
}
