//! A form for a command of the engine. The layout says what comes first, and
//! the engine's own description adds the kinds of the values and all further
//! options.

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, bail, ensure};
use engineering_engine::solidcraft::{MATERIAL_DEFINITION, NO_MATERIAL, material_definition};
use engineering_workbench::{
    FieldEditor, Materials, OpenMaterialLibrary, SearchChoice,
    camera::{Vector, add, cross, dot, normalized, scaled, subtract},
    choose_file, editable_value, search_picker,
};
use gpui::{EventEmitter, SharedString, Task, Window};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use ui::{Checkbox, ContextMenu, PopoverMenu, ToggleState, prelude::*};

use crate::{
    drawing::rounded,
    layout::{Along, Field, Input, Operation, Source, Target, meaning},
    picking::{Pick, Pickable, PickedItem},
    signature::{CommandDetails, ValueKind, title},
    standards::{SCREWS, Standards, THREADS},
    step_inspector::row,
    variants::NamedSize,
};

/// More choices than this go into a menu.
const MOST_CHOICES_IN_SIGHT: usize = 5;

/// How deep inside a body a point is that stands for the space there.
const INSIDE: f32 = 0.01;

/// A place this near to an edge is on neither side of it.
const ON_EDGE: f32 = 1e-3;

/// The first distance for a place on the edge itself. The engine measures to
/// the side where the place is, so it has to be on one.
const OFF_EDGE: f32 = 1.;

/// The rows for an edge that a place is measured from, and for the distance.
const MEASURED: [(&str, &str); 2] = [
    ("references.0.edge", "references.0.distance"),
    ("references.1.edge", "references.1.distance"),
];

/// The names that a design offers to choose from.
#[derive(Clone, Debug, Default)]
pub struct Names {
    /// Where the files are that a person can choose.
    pub folder: Option<PathBuf>,
    pub sketches: Vec<SharedString>,
    pub steps: Vec<SharedString>,
    pub occurrences: Vec<SharedString>,
    pub joints: Vec<SharedString>,
    pub origins: Vec<SharedString>,
    pub components: Vec<SharedString>,
    pub links: Vec<SharedString>,
    pub views: Vec<SharedString>,
    pub pictures: Vec<SharedString>,
    pub scans: Vec<SharedString>,
    pub planes: Vec<SharedString>,
    pub axes: Vec<SharedString>,
    pub catalog: Catalog,
    pub standards: Standards,
}

/// What the engine keeps for all designs.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub materials: Vec<SharedString>,
    pub standard_parts: Arc<[StandardPart]>,
    pub profiles: Vec<SharedString>,
    pub plastic_rules: Vec<SharedString>,
    /// Programs on this computer that prepare a 3D print.
    pub slicers: Vec<SharedString>,
    pub sizes: Vec<NamedSize>,
}

#[derive(Debug, Deserialize)]
pub struct StandardPart {
    pub family: SharedString,
    pub name: SharedString,
    pub standard: SharedString,
    pub sizes: Vec<PartSize>,
    pub lengths: Option<Vec<f64>>,
}

#[derive(Debug, Deserialize)]
pub struct PartSize {
    pub size: SharedString,
}

impl Names {
    fn of(&self, source: Source) -> &[SharedString] {
        match source {
            Source::Sketches => &self.sketches,
            Source::Steps => &self.steps,
            Source::Occurrences => &self.occurrences,
            Source::Joints => &self.joints,
            Source::Components => &self.components,
            Source::Links => &self.links,
            Source::Views => &self.views,
            Source::Pictures => &self.pictures,
            Source::Scans => &self.scans,
            Source::Slicers => &self.catalog.slicers,
            Source::Materials => &self.catalog.materials,
            Source::PlasticRules => &self.catalog.plastic_rules,
            // They have titles of their own.
            Source::StandardParts | Source::Sizes => &[],
        }
    }
}

struct Row {
    name: SharedString,
    label: SharedString,
    input: Input,
    kind: ValueKind,
    is_required: bool,
    /// Whether it only shows among the further options.
    is_extra: bool,
    along: Option<Along>,
    only: Option<(&'static str, &'static [&'static str])>,
    beside: Option<&'static str>,
    otherwise: &'static str,
    value: RowValue,
}

#[derive(Clone, Debug, PartialEq)]
enum RowValue {
    Nothing,
    Text(String),
    On(bool),
    Picks(Vec<Pick>),
    Points(Vec<[f64; 2]>),
    Names(Vec<SharedString>),
}

impl RowValue {
    fn is_empty(&self) -> bool {
        match self {
            RowValue::Nothing => true,
            RowValue::Text(text) => text.trim().is_empty(),
            RowValue::On(_) => false,
            RowValue::Picks(picks) => picks.is_empty(),
            RowValue::Points(points) => points.is_empty(),
            RowValue::Names(names) => names.is_empty(),
        }
    }
}

pub struct OperationForm {
    pub operation: &'static Operation,
    rows: Vec<Row>,
    names: Names,
    /// The row that takes what is clicked on the canvas.
    picking: Option<usize>,
    editing: Option<FieldEditor>,
    /// A row to open for typing as soon as there is a window for it.
    to_edit: Option<usize>,
    shows_extras: bool,
    /// Why the engine refuses the present values.
    pub refusal: Option<SharedString>,
    /// Whether the refusal is about a body that is in no component.
    pub offers_component: bool,
}

pub enum FormEvent {
    Submitted,
    Cancelled,
    /// The bodies outside of components should become one.
    GatherBodies,
}

impl EventEmitter<FormEvent> for OperationForm {}

/// A number if it is one, and an expression for the engine otherwise.
fn number(text: &str) -> Value {
    let Ok(number) = text.parse::<f64>() else {
        return json!(text);
    };
    if number.fract() == 0. && number.abs() < 1e15 {
        json!(number as i64)
    } else {
        json!(number)
    }
}

/// Sets a parameter. Dots in its name lead into the objects that hold it.
fn insert(parameters: &mut Map<String, Value>, name: &str, value: Value) -> Result<()> {
    let Some((outer, inner)) = name.split_once('.') else {
        parameters.insert(name.into(), value);
        return Ok(());
    };
    let nested = parameters.entry(outer).or_insert_with(|| json!({}));
    let nested = nested
        .as_object_mut()
        .with_context(|| format!("{outer} has a value already"))?;
    insert(nested, inner, value)
}

impl Row {
    fn of(field: &Field, details: &[crate::signature::Parameter]) -> Self {
        let kind = details
            .iter()
            .find(|parameter| parameter.name == field.name)
            .map_or(ValueKind::Other, |parameter| parameter.kind.clone());
        let value = match (field.first, field.input) {
            (None, _) => RowValue::Nothing,
            (Some(first), Input::Value) if kind == ValueKind::Toggle => {
                RowValue::On(first == "true")
            }
            (Some(first), Input::Value | Input::Vector | Input::Degrees) => {
                RowValue::Text(first.into())
            }
            (Some(first), _) => RowValue::Names(vec![first.into()]),
        };
        Self {
            name: field.name.into(),
            label: field.label.into(),
            input: field.input,
            kind,
            is_required: field.is_required,
            is_extra: false,
            along: field.along,
            only: field.only,
            beside: field.beside,
            otherwise: field.otherwise,
            value,
        }
    }

    fn is_typed(&self) -> bool {
        match self.input {
            Input::Vector | Input::Degrees => true,
            Input::Value => !matches!(self.kind, ValueKind::Toggle | ValueKind::Choice(_)),
            _ => false,
        }
    }

    /// Adds the parameters of this row. `text` is what is being typed.
    fn write(&self, text: Option<String>, parameters: &mut Map<String, Value>) -> Result<()> {
        if matches!(self.input, Input::Mode(_)) {
            return Ok(());
        }
        let typed = text.map(RowValue::Text);
        let value = typed.as_ref().unwrap_or(&self.value);
        if value.is_empty() {
            ensure!(
                !self.is_required,
                "{}",
                if self.input.accepts().is_empty() {
                    format!("Set {}.", self.label)
                } else {
                    format!("Click on the canvas to pick: {}.", self.label)
                }
            );
            return Ok(());
        }
        let name = self.name.as_ref();
        match value {
            RowValue::Nothing => {}
            RowValue::On(is_on) => {
                insert(parameters, name, json!(is_on))?;
            }
            RowValue::Text(text) => {
                let text = text.trim();
                let value = match (self.input, &self.kind) {
                    (Input::Degrees, _) if text.parse::<f64>().is_ok() => {
                        json!(format!("{text} deg"))
                    }
                    (Input::Vector, _) => {
                        json!(
                            text.split(',')
                                .map(|part| number(part.trim()))
                                .collect::<Vec<_>>()
                        )
                    }
                    (_, ValueKind::Number | ValueKind::Angle | ValueKind::Other) => number(text),
                    _ => json!(text),
                };
                insert(parameters, name, value)?;
            }
            RowValue::Names(names) => {
                let value = match (self.input, names.as_slice()) {
                    (Input::Direction, [axis, ..]) => match axis.as_ref() {
                        "X" => json!([1, 0, 0]),
                        "Y" => json!([0, 1, 0]),
                        _ => json!([0, 0, 1]),
                    },
                    (Input::Sections, names) => {
                        ensure!(names.len() > 1, "Choose at least two sketches.");
                        let section = |name: &SharedString| json!({ "sketch": name.as_ref() });
                        names.iter().map(section).collect()
                    }
                    (Input::Names(_), names) => {
                        json!(names.iter().map(|name| name.as_ref()).collect::<Vec<_>>())
                    }
                    (Input::PartLength, [length, ..]) => number(length),
                    (Input::Profile, [size, ..]) => json!({ "size": size.as_ref() }),
                    (_, [name, ..]) => json!(name.as_ref()),
                    (_, []) => return Ok(()),
                };
                insert(parameters, name, value)?;
            }
            RowValue::Points(points) => insert(parameters, name, json!(points))?,
            RowValue::Picks(picks) => self.write_picks(picks, parameters)?,
        }
        Ok(())
    }

    fn write_picks(&self, picks: &[Pick], parameters: &mut Map<String, Value>) -> Result<()> {
        if let Input::Chain(sketch_name, curves_name) = self.input {
            let mut curves = Vec::new();
            let mut chosen = None;
            for pick in picks {
                if let PickedItem::Curve { sketch, id, .. } = &pick.item {
                    ensure!(
                        *chosen.get_or_insert(*sketch) == *sketch,
                        "Pick curves of one sketch only."
                    );
                    curves.push(id.as_ref());
                }
            }
            parameters.insert(sketch_name.into(), json!(chosen));
            parameters.insert(curves_name.into(), json!(curves));
            return Ok(());
        }
        if let Some(wanted) = self.input.wanted() {
            ensure!(
                picks.len() == wanted,
                "Pick {wanted} on the canvas: {}.",
                self.label
            );
        }
        if let (Some(place), Some(PickedItem::Curve { at, .. })) = (
            self.input.place_name(),
            picks.first().map(|pick| &pick.item),
        ) {
            parameters.insert(place.into(), json!(at));
        }
        if let (
            Input::Pick(Target::PlaceOf(prefix)),
            Some(PickedItem::Place {
                occurrence,
                kind,
                point,
            }),
        ) = (self.input, picks.first().map(|pick| &pick.item))
        {
            parameters.insert("occurrence".into(), json!(occurrence.as_ref()));
            parameters.insert(format!("{prefix}{kind}"), json!(point));
            return Ok(());
        }
        if let (Input::Pick(Target::CurveOfSketch), Some(PickedItem::Curve { sketch, .. })) =
            (self.input, picks.first().map(|pick| &pick.item))
        {
            parameters.insert("sketch".into(), json!(sketch));
        }
        let target = match self.input {
            Input::Pick(target) | Input::PickMany(target) | Input::PickSome(target, _) => {
                Some(target)
            }
            _ => None,
        };
        if target == Some(Target::EdgesOfBody) {
            let mut points = Vec::new();
            let mut chosen = None;
            for pick in picks {
                if let PickedItem::Edge { point, body, .. } = &pick.item {
                    ensure!(
                        *chosen.get_or_insert(body) == body,
                        "Pick edges of one body only: {}.",
                        self.label
                    );
                    points.push(point);
                }
            }
            let body = chosen.map(|body| body.as_ref());
            let edges = json!({ "body": body, "edges": points });
            return insert(parameters, &self.name, edges);
        }
        let mut values = Vec::new();
        for pick in picks {
            values.push(match (&pick.item, self.input) {
                (PickedItem::Edge { direction, .. }, Input::Direction) => json!(direction),
                (PickedItem::Face { point, normal, .. }, _) if target == Some(Target::Inside) => {
                    json!(subtract(*point, scaled(*normal, INSIDE)))
                }
                (PickedItem::Face { point, .. }, _)
                    if matches!(
                        target,
                        Some(Target::Face | Target::Seat | Target::PlaceOnFace)
                    ) =>
                {
                    json!(point)
                }
                (PickedItem::Face { point, body, .. }, _) if target == Some(Target::FaceOfBody) => {
                    json!({ "body": body.as_ref(), "point": point })
                }
                (
                    PickedItem::Face {
                        point,
                        body,
                        number,
                        ..
                    },
                    _,
                ) if target == Some(Target::NumberedFace) => {
                    json!({ "body": body.as_ref(), "face": point, "index": number })
                }
                (PickedItem::Edge { point, .. }, _)
                    if matches!(target, Some(Target::Edge | Target::Seat)) =>
                {
                    json!(point)
                }
                (PickedItem::Face { point, body, .. }, _) if target == Some(Target::Meeting) => {
                    json!({ "face": point, "body": body.as_ref() })
                }
                (PickedItem::Curve { sketch, id, .. }, _)
                    if matches!(target, Some(Target::Meeting | Target::OtherCurve)) =>
                {
                    json!({ "sketch": sketch, "curve": id.as_ref() })
                }
                (PickedItem::Corner(point), _) if target == Some(Target::Vertex) => {
                    json!(point)
                }
                (PickedItem::Face { point, .. }, _) => json!({ "face": point }),
                (PickedItem::Edge { point, .. }, _) => json!({ "edge": point }),
                (PickedItem::Corner(point), _) => json!({ "vertex": point }),
                (PickedItem::Body(name) | PickedItem::Plane(name), _) => json!(name.as_ref()),
                (
                    PickedItem::Place {
                        occurrence,
                        kind,
                        point,
                    },
                    _,
                ) => json!({ "occurrence": occurrence.as_ref(), *kind: point }),
                (PickedItem::Curve { sketch, id, .. }, Input::Axis) => {
                    json!({ "sketch": sketch, "curve": id.as_ref() })
                }
                (PickedItem::Curve { id, .. } | PickedItem::SketchPoint(id), _) => {
                    json!(id.as_ref())
                }
                (PickedItem::Region(at), _) => json!({ "point": at }),
                (PickedItem::Spot(at), _) => json!(at),
                (PickedItem::Scanned(point), _) => json!(point),
            });
        }
        let value = if self.input.takes_many() {
            Value::Array(values)
        } else {
            match values.into_iter().next() {
                Some(value) => value,
                None => bail!("Pick {} on the canvas.", self.label),
            }
        };
        insert(parameters, &self.name, value)
    }
}

impl OperationForm {
    pub fn new(
        operation: &'static Operation,
        details: &CommandDetails,
        names: Names,
        selection: &[Pick],
    ) -> Self {
        let parameters = details.parameters();
        let fields = operation.fields_for(&names.standards);
        let mut rows: Vec<_> = fields
            .iter()
            .map(|field| Row::of(field, &parameters))
            .collect();
        let is_covered = |name: &str| {
            fields.iter().any(|field| match field.input {
                Input::Chain(sketch, curves) => name == sketch || name == curves,
                Input::Pick(Target::CurveOfSketch) => name == field.name || name == "sketch",
                input => {
                    field.name.split('.').next() == Some(name) || input.place_name() == Some(name)
                }
            })
        };
        for parameter in parameters {
            let is_simple = match parameter.kind {
                ValueKind::Other => false,
                ValueKind::Text => parameter.name == "name",
                _ => true,
            };
            if is_simple && !is_covered(&parameter.name) {
                rows.push(Row {
                    label: title(&parameter.name).into(),
                    name: parameter.name,
                    input: Input::Value,
                    kind: parameter.kind,
                    is_required: false,
                    is_extra: true,
                    along: None,
                    only: None,
                    beside: None,
                    otherwise: "Automatic",
                    value: RowValue::Nothing,
                });
            }
        }
        let mut form = Self {
            operation,
            rows,
            names,
            picking: None,
            editing: None,
            to_edit: None,
            shows_extras: false,
            refusal: None,
            offers_component: false,
        };
        form.take_selection(selection);
        form.picking = form.next_to_pick(0).or_else(|| form.seat());
        form
    }

    /// Fills the rows with what was selected before the command.
    fn take_selection(&mut self, selection: &[Pick]) {
        let mut rest = selection.to_vec();
        for row in &mut self.rows {
            let is_pick = matches!(
                row.input,
                Input::Pick(_) | Input::PickMany(_) | Input::PickSome(..) | Input::Plane
            );
            if !is_pick || !row.value.is_empty() {
                continue;
            }
            let accepted = row.input.accepts();
            let mut taken = Vec::new();
            rest.retain(|pick| {
                let wanted = row.input.wanted();
                let has_room = wanted.is_none_or(|wanted| taken.len() < wanted);
                let is_taken = has_room && pick.is_accepted_by(accepted);
                if is_taken && !row.input.is_place() {
                    taken.push(pick.clone());
                }
                !is_taken
            });
            if !taken.is_empty() {
                row.value = RowValue::Picks(taken);
            }
        }
    }

    /// Where a standard part goes. It can also stay loose, but a click on the
    /// canvas can mean nothing else.
    fn seat(&self) -> Option<usize> {
        let mut rows = self.rows.iter();
        rows.position(|row| row.input == Input::PickMany(Target::Seat))
    }

    /// Whether the choices in other rows leave a meaning for this one.
    fn counts(&self, row: &Row) -> bool {
        let is_chosen = row.only.is_none_or(|(field, choices)| {
            let chosen = self.chosen(field);
            chosen.is_some_and(|chosen| choices.contains(&chosen))
        });
        let has_other = row.beside.is_none_or(|field| {
            let mut rows = self.rows.iter();
            rows.any(|row| row.name == field && !row.value.is_empty())
        });
        is_chosen && has_other
    }

    fn row_named(&self, name: &str) -> Option<usize> {
        self.rows.iter().position(|row| row.name == name)
    }

    fn pick_in(&self, name: &str) -> Option<&Pick> {
        match &self.rows.get(self.row_named(name)?)?.value {
            RowValue::Picks(picks) => picks.first(),
            _ => None,
        }
    }

    /// The edges that the place is measured from: the row of each distance, the
    /// way from the edge into the face, and how far along it the place is.
    fn measured(&self) -> Vec<(usize, Vector, f32)> {
        let Some(position) = self.pick_in("position") else {
            return Vec::new();
        };
        let PickedItem::Face {
            point: place,
            normal,
            is_flat: true,
            ..
        } = &position.item
        else {
            return Vec::new();
        };
        let measured = MEASURED.iter().filter_map(|(edge, distance)| {
            let PickedItem::Edge {
                point, direction, ..
            } = &self.pick_in(edge)?.item
            else {
                return None;
            };
            let across = normalized(cross(*normal, *direction));
            let offset = dot(subtract(*place, *point), across);
            let side = if offset.abs() > ON_EDGE {
                offset
            } else {
                let outline = position.outline.iter();
                outline
                    .map(|line| dot(subtract(line.start, *point), across))
                    .sum()
            };
            let side = 1_f32.copysign(side);
            Some((
                self.row_named(distance)?,
                scaled(across, side),
                offset * side,
            ))
        });
        measured.collect()
    }

    /// Reads the distances from where the place is now.
    fn measure(&mut self, cx: &App) {
        for (index, _, offset) in self.measured() {
            if let Some(row) = self.rows.get_mut(index) {
                let distance = if offset > ON_EDGE { offset } else { OFF_EDGE };
                row.value = RowValue::Text(rounded(distance.into()).to_string());
            }
        }
        self.follow_distances(cx);
    }

    /// Moves the place to where the typed distances put it, as the engine will,
    /// so that the arrow and the mark go along.
    pub fn follow_distances(&mut self, cx: &App) {
        let mut ways = Vec::new();
        for (index, across, offset) in self.measured() {
            let distance = self
                .text_of(index, cx)
                .and_then(|text| text.trim().parse::<f32>().ok());
            let Some(distance) = distance.filter(|distance| *distance > ON_EDGE) else {
                return;
            };
            ways.push((across, distance - offset));
        }
        let moved = match ways.as_slice() {
            [(across, way)] => scaled(*across, *way),
            [(first, one), (second, two)] => {
                let shared = dot(*first, *second);
                let apart = 1. - shared * shared;
                if apart < 1e-6 {
                    return;
                }
                add(
                    scaled(*first, (one - shared * two) / apart),
                    scaled(*second, (two - shared * one) / apart),
                )
            }
            _ => return,
        };
        let row = self.row_named("position");
        if dot(moved, moved) > ON_EDGE * ON_EDGE
            && let Some(row) = row.and_then(|index| self.rows.get_mut(index))
            && let RowValue::Picks(picks) = &mut row.value
        {
            for pick in picks {
                pick.move_by(moved);
            }
        }
    }

    /// Opens the value that a click on the canvas asks for next.
    pub fn edit_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.to_edit.take() {
            self.edit(index, window, cx);
        }
    }

    fn next_to_pick(&self, from: usize) -> Option<usize> {
        let mut rows = self.rows.iter().enumerate().skip(from);
        let next = rows.find(|(_, row)| {
            let is_open = match &row.value {
                RowValue::Picks(picks) => {
                    picks.is_empty() || row.input.wanted().is_some_and(|it| picks.len() < it)
                }
                value => value.is_empty(),
            };
            row.is_required && is_open && !row.input.accepts().is_empty() && self.counts(row)
        });
        next.map(|(index, _)| index)
    }

    /// Chooses a name for a row before the form is shown.
    pub fn takes_file(&self) -> bool {
        let mut rows = self.rows.iter();
        rows.any(|row| matches!(row.input, Input::File(_) | Input::Points))
    }

    pub fn choose(&mut self, name: &str, choice: impl Into<SharedString>) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.name == name) {
            row.value = RowValue::Names(vec![choice.into()]);
        }
    }

    #[cfg(test)]
    pub fn offers(&self, name: &str, choice: &str) -> bool {
        let row = self.rows.iter().find(|row| row.name == name);
        let offered = row.map(|row| self.offered(row)).unwrap_or_default();
        offered.iter().any(|(name, _)| name == choice)
    }

    pub fn chosen(&self, name: &str) -> Option<&str> {
        let row = self.rows.iter().find(|row| row.name == name)?;
        match &row.value {
            RowValue::Names(names) => names.first().map(|name| name.as_ref()),
            _ => None,
        }
    }

    fn sized_row(&self) -> Option<usize> {
        self.rows.iter().position(|row| row.along.is_some())
    }

    /// What is typed in a row, even while it is being typed.
    fn text_of(&self, index: usize, cx: &App) -> Option<String> {
        let editing = self.editing.as_ref();
        if let Some(editing) = editing.filter(|editing| editing.index == index) {
            return Some(editing.text(cx));
        }
        match &self.rows.get(index)?.value {
            RowValue::Text(text) => Some(text.clone()),
            _ => None,
        }
    }

    /// The size that an arrow on the canvas sets. An expression has none.
    pub fn sized(&self, cx: &App) -> Option<(Along, f32)> {
        let index = self.sized_row()?;
        let row = self.rows.get(index)?;
        let text = self.text_of(index, cx)?;
        let size = text.trim().parse::<f32>().ok()?;
        Some((row.along?, Some(size).filter(|size| size.is_finite())?))
    }

    pub fn set_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let Some(index) = self.sized_row() else {
            return;
        };
        if self.editing.as_ref().is_some_and(|it| it.index == index) {
            self.editing = None;
        }
        let text = RowValue::Text(size.to_string());
        if self.rows.get(index).is_some_and(|row| row.value != text) {
            self.set_value(index, text, cx);
        }
    }

    pub fn accepts(&self) -> &'static [Pickable] {
        let row = self.picking.and_then(|index| self.rows.get(index));
        row.map_or(&[], |row| row.input.accepts())
    }

    pub fn snaps(&self) -> bool {
        let row = self.picking.and_then(|index| self.rows.get(index));
        row.is_some_and(|row| row.input.snaps())
    }

    pub fn wants_place(&self) -> bool {
        let row = self.picking.and_then(|index| self.rows.get(index));
        row.is_some_and(|row| row.input.is_place())
    }

    /// Takes a click on the canvas. A second click on the same takes it away.
    pub fn take_pick(&mut self, pick: Pick, cx: &mut Context<Self>) {
        let Some(index) = self.picking else {
            return;
        };
        let Some(row) = self.rows.get_mut(index) else {
            return;
        };
        let sketch = match (&pick.item, row.input) {
            (
                PickedItem::Curve { sketch_name, .. },
                Input::Sections | Input::Name(Source::Sketches),
            ) => Some(sketch_name.clone()),
            _ => None,
        };
        if let Some(sketch) = sketch {
            toggle_name(&mut row.value, sketch, row.input.takes_many());
        } else if row.input.takes_many() {
            let mut picks = match std::mem::replace(&mut row.value, RowValue::Nothing) {
                RowValue::Picks(picks) => picks,
                _ => Vec::new(),
            };
            match picks.iter().position(|other| other.is_same(&pick)) {
                Some(same) => {
                    picks.remove(same);
                }
                None => picks.push(pick),
            }
            row.value = RowValue::Picks(picks);
        } else {
            row.value = RowValue::Picks(vec![pick]);
        }
        let is_complete = match (&row.value, row.input.wanted()) {
            (RowValue::Picks(picks), Some(wanted)) => picks.len() >= wanted,
            (_, wanted) => wanted.is_some(),
        };
        if is_complete {
            self.picking = self.next_to_pick(index + 1).or(Some(index));
            self.measure_from_pick(index, cx);
        }
        self.refusal = None;
        cx.notify();
    }

    fn measure_from_pick(&mut self, picked: usize, cx: &App) {
        let Some(name) = self.rows.get(picked).map(|row| row.name.clone()) else {
            return;
        };
        let edge = MEASURED.iter().position(|(edge, _)| name == *edge);
        if edge.is_none() && name != "position" {
            return;
        }
        // What was being typed would come back over the new distance.
        self.editing = None;
        self.measure(cx);
        if let Some(edge) = edge {
            let distance = MEASURED.get(edge).map(|(_, distance)| *distance);
            self.to_edit = distance.and_then(|name| self.row_named(name));
            let next = MEASURED.get(edge + 1).map(|(edge, _)| *edge);
            if let Some(next) = next.and_then(|name| self.row_named(name)) {
                self.picking = Some(next);
            }
        }
    }

    /// The lines around everything that is picked.
    pub fn picks(&self) -> impl Iterator<Item = &Pick> {
        self.rows.iter().flat_map(|row| match &row.value {
            RowValue::Picks(picks) => picks.as_slice(),
            _ => &[],
        })
    }

    /// The parameters of the command, or what is missing.
    pub fn arguments(&self, cx: &App) -> Result<Value> {
        let mut parameters = Map::new();
        for (index, row) in self.rows.iter().enumerate() {
            if !self.counts(row) {
                continue;
            }
            let editing = self.editing.as_ref();
            let text = editing
                .filter(|editing| editing.index == index)
                .map(|editing| editing.text(cx));
            row.write(text, &mut parameters)?;
        }
        // They are numbered here only to tell them apart.
        if let Some(Value::Object(references)) = parameters.remove("references") {
            let references = references.into_iter().map(|(_, reference)| reference);
            parameters.insert("references".into(), references.collect());
        }
        ensure!(
            self.seat().is_none()
                || parameters.contains_key("size")
                || parameters.contains_key("at"),
            "Choose a size, or click a hole that the part has to fit."
        );
        if let Some(name) = parameters.get("material").and_then(Value::as_str)
            && let Some(material) = Materials::known(cx).and_then(|library| library.find(name))
        {
            let definition = material_definition(material)?;
            parameters.insert(MATERIAL_DEFINITION.into(), definition);
        }
        Ok(Value::Object(parameters))
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    /// Opens the first value for typing, if there is nothing to pick first.
    pub fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A file is all that the first step can be, so ask for it right away.
        if let Some(row) = self.rows.first()
            && let Some(types) = file_types(row.input)
            && row.value.is_empty()
        {
            self.choose_file(0, types, cx);
            return;
        }
        if self.picking.is_some() {
            return;
        }
        let first = self
            .rows
            .iter()
            .position(|row| row.is_typed() && !row.is_extra);
        if let Some(index) = first {
            self.edit(index, window, cx);
        }
    }

    #[cfg(test)]
    pub fn pick_for(&mut self, name: &str) {
        self.picking = self.rows.iter().position(|row| row.name == name);
        assert!(self.picking.is_some(), "{name} is not in the form");
    }

    #[cfg(test)]
    pub fn edit_named(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.rows.iter().position(|row| row.name == name).unwrap();
        self.edit(index, window, cx);
    }

    fn edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_edit(cx);
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let text = match &row.value {
            RowValue::Text(text) => text.clone(),
            _ => String::new(),
        };
        self.editing = Some(FieldEditor::open(index, text, window, cx, Self::keep_edit));
        cx.notify();
    }

    fn keep_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        let text = editing.text(cx).trim().to_owned();
        if let Some(row) = self.rows.get_mut(editing.index)
            && !(text.is_empty() && row.is_required)
        {
            row.value = RowValue::Text(text);
        }
        self.follow_distances(cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        cx.emit(FormEvent::Cancelled);
        cx.notify();
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        self.keep_edit(cx);
        match self.arguments(cx) {
            Ok(_) => cx.emit(FormEvent::Submitted),
            Err(missing) => self.refusal = Some(missing.to_string().into()),
        }
        cx.notify();
    }

    fn set_value(&mut self, index: usize, value: RowValue, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get_mut(index) {
            row.value = value;
            if row.input == Input::Name(Source::StandardParts) {
                // Another family comes in other sizes.
                for row in &mut self.rows {
                    if matches!(row.input, Input::PartSize | Input::PartLength) {
                        row.value = RowValue::Nothing;
                    }
                }
            }
            // A choice can bring in rows that need a pick, or take one away.
            let is_shown = |index| self.rows.get(index).is_some_and(|row| self.counts(row));
            if !self.picking.is_some_and(is_shown) {
                self.picking = self.next_to_pick(0);
            }
            self.refusal = None;
            cx.notify();
        }
    }

    fn choose_file(
        &mut self,
        index: usize,
        types: &'static [&'static str],
        cx: &mut Context<Self>,
    ) {
        let chosen = choose_file(self.names.folder.as_deref(), "Insert", cx);
        cx.spawn(async move |this, cx| {
            let chosen = chosen.await??;
            let Some(file) = chosen else {
                return anyhow::Ok(());
            };
            let points = std::path::Path::to_owned(&file);
            let points = cx.background_spawn(async move {
                let is_table = points
                    .extension()
                    .is_some_and(|it| it == "csv" || it == "txt");
                let text = is_table.then(|| std::fs::read_to_string(&points));
                anyhow::Ok(text.transpose()?.map(|text| points_in(&text)))
            });
            let points = points.await?;
            this.update(cx, |this, cx| {
                let wants_points = this
                    .rows
                    .get(index)
                    .is_some_and(|row| row.input == Input::Points);
                if let Some(points) = points.filter(|_| wants_points) {
                    match points {
                        Ok(points) => this.set_value(index, RowValue::Points(points), cx),
                        Err(error) => {
                            this.refusal = Some(error.to_string().into());
                            cx.notify();
                        }
                    }
                    return;
                }
                let extension = file.extension().unwrap_or_default().to_string_lossy();
                if types.contains(&extension.to_lowercase().as_str()) {
                    let file = file.to_string_lossy().into_owned();
                    this.set_value(index, RowValue::Text(file), cx);
                } else {
                    let types = types.join(", ");
                    this.refusal = Some(format!("Choose a file of these types: {types}.").into());
                    cx.notify();
                }
            })
        })
        .detach_and_log_err(cx);
    }

    /// The names a menu offers for a row, as the engine and as a person knows
    /// them.
    fn offered(&self, row: &Row) -> Vec<(SharedString, SharedString)> {
        let same = |name: &SharedString| (name.clone(), name.clone());
        let words = |names: &[&'static str]| -> Vec<(SharedString, SharedString)> {
            names
                .iter()
                .map(|name| {
                    let title = match *name {
                        "new" => "New Body".into(),
                        "ISO 4762" => "Socket Head (ISO 4762)".into(),
                        "ISO 7380-1" => "Button Head (ISO 7380-1)".into(),
                        "ISO 10642" => "Countersunk (ISO 10642)".into(),
                        size if SCREWS.contains(&size) || THREADS.contains(&size) => size.into(),
                        name => title(name),
                    };
                    ((*name).into(), title.into())
                })
                .collect()
        };
        match row.input {
            Input::Choice(choices) | Input::Mode(choices) => words(choices),
            Input::Name(Source::StandardParts) => {
                let parts = self.names.catalog.standard_parts.iter();
                parts
                    .map(|part| {
                        let title = format!("{} ({})", part.name, part.standard);
                        (part.family.clone(), title.into())
                    })
                    .collect()
            }
            Input::Names(Source::Sizes) => {
                let sizes = self.names.catalog.sizes.iter();
                sizes
                    .map(|size| (size.name.clone(), size.title()))
                    .collect()
            }
            Input::PartSize => {
                let sizes = self.standard_part().map(|part| &part.sizes);
                let sizes = sizes.into_iter().flatten();
                sizes.map(|size| same(&size.size)).collect()
            }
            Input::PartLength => {
                let lengths = self.standard_part().and_then(|part| part.lengths.as_ref());
                let lengths = lengths.into_iter().flatten();
                lengths
                    .map(|length| (length.to_string().into(), format!("{length} mm").into()))
                    .collect()
            }
            Input::Profile => self.names.catalog.profiles.iter().map(same).collect(),
            Input::Name(Source::Materials) => {
                let materials = self.names.catalog.materials.iter();
                materials
                    .map(|name| (name.clone(), material_title(name)))
                    .collect()
            }
            Input::Name(source) | Input::Names(source) => {
                self.names.of(source).iter().map(same).collect()
            }
            Input::Pick(Target::Place) => self.names.origins.iter().map(same).collect(),
            Input::Sections => self.names.sketches.iter().map(same).collect(),
            Input::Plane => {
                let mut planes = vec![
                    ("XY".into(), "Ground (XY)".into()),
                    ("XZ".into(), "Front (XZ)".into()),
                    ("YZ".into(), "Side (YZ)".into()),
                ];
                planes.extend(self.names.planes.iter().map(same));
                planes
            }
            Input::Axis => {
                let mut axes = words(&["X", "Y", "Z"]);
                axes.extend([
                    ("x".into(), "Across the Sketch".into()),
                    ("y".into(), "Up the Sketch".into()),
                ]);
                axes.extend(self.names.axes.iter().map(same));
                axes
            }
            Input::Direction => words(&["X", "Y", "Z"]),
            Input::Value => match &row.kind {
                ValueKind::Choice(choices) => choices
                    .iter()
                    .map(|choice| (choice.clone(), title(choice).into()))
                    .collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    fn standard_part(&self) -> Option<&StandardPart> {
        let family = self.chosen("family")?;
        let mut parts = self.names.catalog.standard_parts.iter();
        parts.find(|part| part.family == family)
    }

    fn summary(&self, row: &Row) -> SharedString {
        match &row.value {
            RowValue::Picks(picks) => match picks.as_slice() {
                [] => "Click to pick…".into(),
                [pick] => pick.title(),
                picks => format!("{} picked", picks.len()).into(),
            },
            RowValue::Names(names) => {
                let offered = self.offered(row);
                let shown = |name: &SharedString| {
                    let known = offered.iter().find(|(offered, _)| offered == name);
                    known.map_or_else(|| name.to_string(), |(_, title)| title.to_string())
                };
                names
                    .iter()
                    .map(shown)
                    .collect::<Vec<_>>()
                    .join(", ")
                    .into()
            }
            _ if row.input.accepts().is_empty() || !row.is_required => row.otherwise.into(),
            _ => "Click to pick…".into(),
        }
    }

    fn render_menu(&self, index: usize, row: &Row, cx: &Context<Self>) -> AnyElement {
        let offered = self.offered(row);
        let (value, input) = (row.value.clone(), row.input);
        let (is_required, otherwise) = (row.is_required, row.otherwise);
        let this = cx.weak_entity();
        PopoverMenu::new(("form-menu", index))
            .trigger(
                Button::new(("form-choice", index), self.summary(row))
                    .label_size(LabelSize::Small)
                    .truncate(true)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let (offered, value, this) = (offered.clone(), value.clone(), this.clone());
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    let set = move |change: Box<dyn Fn(&mut RowValue)>| {
                        let this = this.clone();
                        move |_: &mut Window, cx: &mut App| {
                            let set = this.update(cx, |this, cx| {
                                if let Some(row) = this.rows.get(index) {
                                    let mut value = row.value.clone();
                                    change(&mut value);
                                    this.set_value(index, value, cx);
                                }
                            });
                            if let Err(error) = set {
                                log::debug!("the form closed before the choice: {error}");
                            }
                        }
                    };
                    if !is_required && !input.takes_many() {
                        let clear = set(Box::new(|value| *value = RowValue::Nothing));
                        menu = menu.entry(otherwise, None, clear);
                    }
                    for (name, title) in offered {
                        let is_on = match &value {
                            RowValue::Names(names) => names.contains(&name),
                            _ => false,
                        };
                        let toggle = set(Box::new(move |value| {
                            toggle_name(value, name.clone(), input.takes_many());
                        }));
                        menu =
                            menu.toggleable_entry(title, is_on, IconPosition::Start, None, toggle);
                    }
                    menu
                }))
            })
            .into_any_element()
    }

    /// There are too many materials for a menu, and their names alone say little.
    fn render_materials(&self, index: usize, row: &Row, cx: &Context<Self>) -> AnyElement {
        let this = cx.weak_entity();
        let listed = self.names.catalog.materials.clone();
        let button = Button::new(("form-material", index), self.summary(row))
            .label_size(LabelSize::Small)
            .truncate(true)
            .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall));
        let menu = PopoverMenu::new(("form-materials", index))
            .trigger(button)
            .menu(move |window, cx| {
                let (this, listed) = (this.clone(), listed.clone());
                Some(search_picker(
                    "Search materials…",
                    move |text, cx| Task::ready(Ok(matching_materials(&text, &listed, cx))),
                    move |choice, window, cx| {
                        if choice.id.is_empty() {
                            window.dispatch_action(Box::new(OpenMaterialLibrary), cx);
                            return;
                        }
                        let set = this.update(cx, |this, cx| {
                            this.set_value(index, RowValue::Names(vec![choice.id]), cx)
                        });
                        if let Err(error) = set {
                            log::debug!("the form closed before the choice: {error}");
                        }
                    },
                    window,
                    cx,
                ))
            });
        div()
            .debug_selector(|| "choose-material".into())
            .child(menu)
            .into_any_element()
    }

    /// The few choices that a person has to know of, all in sight.
    fn render_choices(&self, index: usize, row: &Row, cx: &Context<Self>) -> Option<AnyElement> {
        let (Input::Choice(choices) | Input::Mode(choices)) = row.input else {
            return None;
        };
        if !row.is_required || choices.len() > MOST_CHOICES_IN_SIGHT {
            return None;
        }
        let chosen = match &row.value {
            RowValue::Names(names) => names.first().cloned(),
            _ => None,
        };
        let buttons = self.offered(row).into_iter().enumerate();
        let buttons = buttons.map(|(place, (name, title))| {
            let selector = format!("choice-{name}");
            let is_on = chosen.as_ref() == Some(&name);
            div().debug_selector(|| selector).child(
                Button::new(("form-in-sight", index * 16 + place), title)
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Outlined)
                    .selected_style(ButtonStyle::Filled)
                    .toggle_state(is_on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_value(index, RowValue::Names(vec![name.clone()]), cx)
                    })),
            )
        });
        let small =
            |text: SharedString| Label::new(text).size(LabelSize::Small).color(Color::Muted);
        let meaning = chosen.as_deref().and_then(meaning);
        Some(
            v_flex()
                .w_full()
                .py_1()
                .gap_1()
                .child(small(row.label.clone()))
                .child(h_flex().w_full().flex_wrap().gap_1().children(buttons))
                .children(meaning.map(|meaning| small(meaning.into())))
                .into_any_element(),
        )
    }

    fn render_value(&self, index: usize, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        if let Some(editing) = self
            .editing
            .as_ref()
            .filter(|editing| editing.index == index)
        {
            return editing.render(cx, Self::submit, Self::cancel_edit);
        }
        if row.is_typed() {
            let (text, color) = match &row.value {
                RowValue::Text(text) if !text.is_empty() => (text.clone(), Color::Default),
                _ => (row.otherwise.into(), Color::Muted),
            };
            let label = Label::new(text).size(LabelSize::Small).color(color);
            return editable_value(("form-value", index), label, cx)
                .on_click(cx.listener(move |this, _, window, cx| this.edit(index, window, cx)))
                .into_any_element();
        }
        if row.kind == ValueKind::Toggle && row.input == Input::Value {
            let is_on = row.value == RowValue::On(true);
            return Checkbox::new(("form-toggle", index), ToggleState::from(is_on))
                .on_click(cx.listener(move |this, state: &ToggleState, _, cx| {
                    this.set_value(index, RowValue::On(state.selected()), cx);
                }))
                .into_any_element();
        }
        if let Some(types) = file_types(row.input) {
            let name = match &row.value {
                RowValue::Text(path) => std::path::Path::new(path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
                RowValue::Points(points) => Some(format!("{} points", points.len())),
                _ => None,
            };
            return Button::new(
                ("form-file", index),
                name.unwrap_or_else(|| "Choose File…".into()),
            )
            .label_size(LabelSize::Small)
            .on_click(cx.listener(move |this, _, _, cx| this.choose_file(index, types, cx)))
            .into_any_element();
        }
        if row.input == Input::Name(Source::Materials) {
            return self.render_materials(index, row, cx);
        }
        let menu = (!self.offered(row).is_empty()).then(|| self.render_menu(index, row, cx));
        if row.input.accepts().is_empty() {
            return menu.unwrap_or_else(|| {
                Label::new("There are none yet")
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element()
            });
        }
        let colors = cx.theme().colors();
        let is_picking = self.picking == Some(index);
        let has_picks = matches!(&row.value, RowValue::Picks(picks) if !picks.is_empty());
        let target = div()
            .id(("form-pick", index))
            .flex_1()
            .min_w_0()
            .px_1()
            .rounded_sm()
            .border_1()
            .cursor_pointer()
            .border_color(if is_picking {
                colors.border_focused
            } else {
                colors.border_variant
            })
            .child(
                Label::new(if menu.is_some() && !has_picks {
                    "Click to pick…".into()
                } else {
                    self.summary(row)
                })
                .size(LabelSize::Small)
                .color(if has_picks {
                    Color::Default
                } else {
                    Color::Muted
                })
                .truncate(),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.picking = Some(index);
                cx.notify();
            }));
        v_flex()
            .w_full()
            .gap_0p5()
            .child(h_flex().gap_1().child(target).when(has_picks, |target| {
                target.child(
                    IconButton::new(("form-clear", index), IconName::Close)
                        .icon_size(IconSize::XSmall)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.picking = Some(index);
                            this.set_value(index, RowValue::Nothing, cx);
                        })),
                )
            }))
            .children(menu.filter(|_| !has_picks))
            .into_any_element()
    }
}

fn file_types(input: Input) -> Option<&'static [&'static str]> {
    match input {
        Input::File(types) => Some(types),
        Input::Points => Some(&["csv", "txt"]),
        _ => None,
    }
}

/// Reads two numbers from each line. The first line can hold titles.
fn points_in(text: &str) -> Result<Vec<[f64; 2]>> {
    let mut points = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let mut numbers = line
            .split(|letter: char| letter.is_whitespace() || ",;".contains(letter))
            .filter(|number| !number.is_empty())
            .map(str::parse::<f64>);
        match (numbers.next(), numbers.next()) {
            (Some(Ok(x)), Some(Ok(y))) => points.push([x, y]),
            _ if index == 0 => {}
            _ => bail!("Line {} does not start with two numbers.", index + 1),
        }
    }
    ensure!(points.len() > 1, "The file has fewer than two points.");
    Ok(points)
}

fn toggle_name(value: &mut RowValue, name: SharedString, takes_many: bool) {
    let mut names = match std::mem::replace(value, RowValue::Nothing) {
        RowValue::Names(names) if takes_many => names,
        _ => Vec::new(),
    };
    match names.iter().position(|other| *other == name) {
        Some(index) => {
            names.remove(index);
        }
        None => names.push(name),
    }
    *value = RowValue::Names(names);
}

fn material_title(name: &SharedString) -> SharedString {
    if name == NO_MATERIAL {
        "No Material".into()
    } else {
        name.clone()
    }
}

/// The last choice, without an id, opens the library.
fn matching_materials(search: &str, listed: &[SharedString], cx: &App) -> Vec<SearchChoice> {
    let library = Materials::known(cx);
    let shared = library.into_iter().flat_map(|library| library.all());
    let mut found: Vec<_> = shared
        .filter(|material| material.matches(search))
        .map(|material| SearchChoice {
            id: material.name.clone().into(),
            label: material.name.clone().into(),
            detail: material.summary().into(),
        })
        .collect();
    let is_shared =
        |name: &SharedString| library.is_some_and(|library| library.find(name).is_some());
    for name in listed.iter().filter(|name| !is_shared(name)) {
        let label = material_title(name);
        if label.to_lowercase().contains(&search.to_lowercase()) {
            let detail = if name == NO_MATERIAL {
                "The mass is then only a guess"
            } else {
                "Only in this design"
            };
            found.push(SearchChoice {
                id: name.clone(),
                label,
                detail: detail.into(),
            });
        }
    }
    found.push(SearchChoice {
        id: SharedString::default(),
        label: "Open the Material Library…".into(),
        detail: "See all properties, or define your own material".into(),
    });
    found
}

impl Render for OperationForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut shown = v_flex().w_full().gap_0p5();
        let missing = self.arguments(cx).err().map(|missing| missing.to_string());
        for (index, row_shown) in self.rows.iter().enumerate() {
            if row_shown.is_extra && !self.shows_extras || !self.counts(row_shown) {
                continue;
            }
            if let Some(choices) = self.render_choices(index, row_shown, cx) {
                shown = shown.child(choices);
                continue;
            }
            let value = self.render_value(index, row_shown, cx);
            shown = shown.child(row(row_shown.label.clone(), value, cx));
        }
        let note = |text: SharedString, color| Label::new(text).size(LabelSize::Small).color(color);
        let hint = match (&self.refusal, &missing) {
            (Some(refusal), _) => Some(note(refusal.clone(), Color::Error)),
            (None, Some(missing)) => Some(note(missing.into(), Color::Muted)),
            _ => None,
        };
        let has_extras = self.rows.iter().any(|row| row.is_extra);
        let label = if self.shows_extras {
            "Fewer Options"
        } else {
            "More Options"
        };
        let help = self.operation.hint;
        let help = help.map(|help| div().pb_1().child(note(help.into(), Color::Muted)));
        v_flex()
            .w_full()
            .gap_0p5()
            .children(help)
            .child(shown)
            .children(hint)
            .when(self.offers_component && self.refusal.is_some(), |shown| {
                shown.child(
                    div().debug_selector(|| "gather-bodies".into()).child(
                        Button::new("gather-bodies", "Make It a Component")
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::GatherBodies))),
                    ),
                )
            })
            .when(has_extras, |shown| {
                shown.child(
                    Button::new("form-extras", label)
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.shows_extras = !this.shows_extras;
                            cx.notify();
                        })),
                )
            })
            .child(
                h_flex()
                    .pt_1()
                    .gap_1()
                    .child(
                        Button::new("form-submit", self.operation.title)
                            .style(ButtonStyle::Filled)
                            .disabled(missing.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    )
                    .child(
                        Button::new("form-cancel", "Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Cancelled))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reads_points_from_a_table() {
        let points = points_in("x,y\n0, 1\n\n2.5;-3\n4 5 6\n").unwrap();
        assert_eq!(points, [[0., 1.], [2.5, -3.], [4., 5.]]);
        let error = points_in("0,1\n2,three").unwrap_err();
        assert_eq!(error.to_string(), "Line 2 does not start with two numbers.");
        assert!(points_in("1,2").is_err());
    }

    #[test]
    fn test_dots_in_a_name_lead_into_objects() {
        let mut parameters = Map::new();
        insert(&mut parameters, "size.a", json!(3)).unwrap();
        insert(&mut parameters, "size.z", json!(4)).unwrap();
        insert(&mut parameters, "kind", json!("fillet")).unwrap();
        let expected = json!({ "size": { "a": 3, "z": 4 }, "kind": "fillet" });
        assert_eq!(Value::Object(parameters.clone()), expected);
        assert!(insert(&mut parameters, "kind.a", json!(1)).is_err());
    }
}
