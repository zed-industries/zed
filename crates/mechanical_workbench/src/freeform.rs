//! Freeform shapes: a person pulls at the points of a coarse cage, and a smooth
//! shape follows. The engine calls them Forms, and T-splines if the cage belongs
//! to a finished step.

use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use engineering_workbench::{
    FieldEditor, MenuChoice, Tool, ToolButton,
    camera::{Camera, Ray, Segment, Vector, add, cross, dot, normalized, scaled, subtract},
    editable_value,
};
use gpui::{Action, Pixels, Point, Task, Window};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use ui::{Checkbox, ToggleState, prelude::*};

use crate::{
    PartCanvas,
    drawing::rounded,
    part::Part,
    smooth_shape::{Ends, Shape, edges_of, ends},
    step_inspector::row,
};

/// How near the pointer has to be to take a point or an edge, in pixels.
const REACH: f32 = 8.;
/// How far the mark of a point reaches to each side, in pixels.
const MARK: f32 = 3.5;
const AXES: [Vector; 3] = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
const AXIS_NAMES: [&str; 3] = ["X", "Y", "Z"];
const SHARP: f64 = 10.;
const SOFT: f64 = 2.;
const RESULTS: [(&str, &str); 5] = [
    ("new", "New Body"),
    ("join", "Join"),
    ("cut", "Cut"),
    ("intersect", "Intersect"),
    ("new_component", "New Component"),
];

/// The kind of the step that a finished form becomes.
pub const FORM_STEP: &str = "FormFeature";

/// The tools that open the editor. None of them changes the design yet.
pub const OPENERS: [&str; 6] = [
    "form.prototype.create",
    "form.pipe",
    "form.extrude",
    "form.surface",
    "form.edit_face",
    "form.blend.import",
];
/// Their cages are the points of a surface, which Zee does not work out.
const SURFACE_OPENERS: [&str; 2] = ["form.surface", "form.edit_face"];

/// Changes the freeform shape that is being edited.
#[derive(Clone, Debug, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = mechanical_workbench)]
#[serde(deny_unknown_fields)]
pub struct Sculpt {
    pub edit: SculptEdit,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SculptEdit {
    /// Pulls new faces out of the selected ones.
    Extrude,
    /// Adds a ring of edges across the selected edge.
    InsertLoop,
    /// Closes the opening of the selected edge.
    FillHole,
    /// Joins two openings.
    Bridge,
    /// Evens out the selected points.
    Smooth,
    /// Deletes the selected faces.
    Delete,
    /// Keeps the shape as a step of the part.
    Finish,
    /// Drops the changes to the shape.
    Discard,
}

/// The reply to SolidCraft's `form.prototype` commands.
#[derive(Debug, Default, Deserialize)]
struct FormState {
    active: bool,
    #[serde(default)]
    points: Vec<Vector>,
    #[serde(default)]
    faces: Vec<Vec<usize>>,
    #[serde(default)]
    edge_creases: Vec<EdgeCrease>,
    #[serde(default)]
    vertex_creases: Vec<PointCrease>,
    /// Set if single faces were divided, so that the rest is not plain.
    hierarchy: Option<Value>,
    profile: Option<Value>,
    symmetry: Option<usize>,
    editing_feature: Option<u64>,
    #[serde(default)]
    undo: usize,
    #[serde(default)]
    redo: usize,
}

#[derive(Debug, Deserialize)]
struct EdgeCrease {
    edge: Ends,
    sharpness: f32,
}

#[derive(Debug, Deserialize)]
struct PointCrease {
    vertex: usize,
    sharpness: f32,
}

/// The reply to SolidCraft's `surface.tspline.net`.
#[derive(Debug, Deserialize)]
struct Net {
    points: Vec<Vector>,
    lines: Vec<Ends>,
    /// Points outside of the surface, which only steer its rim.
    #[serde(default)]
    frame: HashSet<usize>,
    /// Points that another body holds.
    #[serde(default)]
    locked: Vec<bool>,
}

#[derive(Default)]
pub struct Freeform {
    cage: Option<Cage>,
    /// Whether the tool that opened the form works on a surface.
    is_on_surface: bool,
    result: Option<&'static str>,
    is_finishing: bool,
    editing: Option<FieldEditor>,
    /// Changes go one after another, so each waits for the one before.
    task: Option<Task<()>>,
}

enum Source {
    Form(FormState),
    /// A finished step, which each change changes right away.
    Step(SharedString),
}

struct Cage {
    source: Source,
    shape: Shape,
    lines: Vec<Ends>,
    /// Points that cannot be moved.
    fixed: HashSet<usize>,
    selected: BTreeSet<usize>,
    pull: Option<Pull>,
    hides_part: bool,
    /// The part together with the smooth shape.
    shown: Option<Arc<Part>>,
}

/// Points that a person moves.
struct Pull {
    from: Point<Pixels>,
    start: Vec<(usize, Vector)>,
    offset: Vector,
    /// What was pressed, to select it if the mouse does not move.
    pressed: Vec<usize>,
    extends: bool,
}

fn middle_of(points: impl Iterator<Item = Vector>) -> Option<Vector> {
    let points: Vec<_> = points.collect();
    let sum = points.iter().fold([0.; 3], |sum, point| add(sum, *point));
    (!points.is_empty()).then(|| scaled(sum, 1. / points.len() as f32))
}

fn exact(point: Vector) -> [f64; 3] {
    point.map(|side| rounded(side.into()))
}

/// How far along the line of sight it meets a triangle.
fn depth_in([one, two, three]: [Vector; 3], ray: Ray) -> Option<f32> {
    let (along, across) = (subtract(two, one), subtract(three, one));
    let normal = cross(ray.direction, across);
    let scale = dot(along, normal);
    if scale.abs() < 1e-9 {
        return None;
    }
    let from = subtract(ray.origin, one);
    let first = dot(from, normal) / scale;
    let other = cross(from, along);
    let second = dot(ray.direction, other) / scale;
    let is_inside = first >= 0. && second >= 0. && first + second <= 1.;
    is_inside.then(|| dot(across, other) / scale)
}

impl Cage {
    fn of_form(state: FormState, is_on_surface: bool) -> Self {
        let sharp_edges = state.edge_creases.iter();
        let sharp_points = state.vertex_creases.iter();
        let shape = Shape {
            points: state.points.clone(),
            faces: state.faces.clone(),
            sharp_edges: sharp_edges
                .map(|crease| (ends(crease.edge[0], crease.edge[1]), crease.sharpness))
                .collect(),
            sharp_points: sharp_points
                .map(|crease| (crease.vertex, crease.sharpness))
                .collect(),
        };
        let mut lines: Vec<_> = shape.faces.iter().flat_map(|face| edges_of(face)).collect();
        lines.sort_unstable();
        lines.dedup();
        let is_new = state.editing_feature.is_none();
        let on_surface = is_on_surface
            || state
                .profile
                .as_ref()
                .is_some_and(|profile| !profile["chart"].is_null());
        Self {
            hides_part: !is_new && !on_surface,
            source: Source::Form(state),
            shape,
            lines,
            fixed: HashSet::new(),
            selected: BTreeSet::new(),
            pull: None,
            shown: None,
        }
    }

    fn of_step(step: SharedString, net: Net) -> Self {
        let locked = net.locked.iter().enumerate();
        let locked = locked.filter_map(|(index, is_locked)| is_locked.then_some(index));
        Self {
            source: Source::Step(step),
            shape: Shape {
                points: net.points,
                ..Shape::default()
            },
            lines: net.lines,
            fixed: net.frame.into_iter().chain(locked).collect(),
            selected: BTreeSet::new(),
            pull: None,
            hides_part: false,
            shown: None,
        }
    }

    fn form(&self) -> Option<&FormState> {
        match &self.source {
            Source::Form(state) => Some(state),
            Source::Step(_) => None,
        }
    }

    fn point(&self, index: usize) -> Vector {
        self.shape.points.get(index).copied().unwrap_or_default()
    }

    fn is_free(&self, point: &usize) -> bool {
        !self.fixed.contains(point)
    }

    fn selected_faces(&self) -> Vec<usize> {
        let faces = self.shape.faces.iter().enumerate();
        let selected = faces.filter(|(_, face)| face.iter().all(|it| self.selected.contains(it)));
        selected.map(|(index, _)| index).collect()
    }

    fn selected_edges(&self) -> Vec<Ends> {
        let lines = self.lines.iter().copied();
        lines
            .filter(|line| line.iter().all(|end| self.selected.contains(end)))
            .collect()
    }

    /// The openings that a selected edge belongs to, each with all its edges.
    fn selected_openings(&self) -> Vec<Vec<Ends>> {
        let mut open = self.shape.open_edges();
        let mut openings = Vec::new();
        while let Some(edge) = open.pop() {
            let mut opening = vec![edge];
            let mut reached = 0;
            while let Some(edge) = opening.get(reached).copied() {
                reached += 1;
                let meets = |other: &Ends| other.iter().any(|end| edge.contains(end));
                opening.extend(open.extract_if(.., |other| meets(other)));
            }
            openings.push(opening);
        }
        let selected: HashSet<_> = self.selected_edges().into_iter().collect();
        for opening in &mut openings {
            // The engine joins where the picked edges are.
            opening.sort_by_key(|edge| !selected.contains(edge));
        }
        openings.retain(|opening| opening.first().is_some_and(|edge| selected.contains(edge)));
        openings
    }

    fn middle(&self) -> Option<Vector> {
        middle_of(self.selected.iter().map(|index| self.point(*index)))
    }

    /// The points of what is nearest to a person at a place of the canvas.
    fn hit(
        &self,
        position: Point<Pixels>,
        camera: &Camera,
        canvas: gpui::Size<Pixels>,
    ) -> Vec<usize> {
        let back = camera.back();
        let flat = |point: Vector| {
            let shown = camera.shown_at(point, canvas) - position;
            [shown.x.as_f32(), shown.y.as_f32()]
        };
        let nearer = |one: f32, other: f32| other.total_cmp(&one);
        let points = (0..self.shape.points.len()).filter(|index| self.is_free(index));
        let point = points
            .filter(|index| {
                let [x, y] = flat(self.point(*index));
                x.hypot(y) <= REACH
            })
            .min_by(|one, other| {
                nearer(dot(self.point(*one), back), dot(self.point(*other), back))
            });
        if let Some(point) = point {
            return vec![point];
        }
        let line = self
            .lines
            .iter()
            .filter(|line| line.iter().all(|end| self.is_free(end)))
            .filter_map(|line| {
                let [start, end] = line.map(|end| self.point(end));
                let (from, to) = (flat(start), flat(end));
                let along = [to[0] - from[0], to[1] - from[1]];
                let length = along[0] * along[0] + along[1] * along[1];
                let share = -(from[0] * along[0] + from[1] * along[1]) / length.max(1e-6);
                let share = share.clamp(0., 1.);
                let far = (from[0] + share * along[0]).hypot(from[1] + share * along[1]);
                let place = add(start, scaled(subtract(end, start), share));
                (far <= REACH * 0.75).then(|| (line, dot(place, back)))
            })
            .min_by(|(_, one), (_, other)| nearer(*one, *other));
        if let Some((line, _)) = line {
            return line.to_vec();
        }
        let ray = camera.ray(position, canvas);
        let faces = self.shape.faces.iter().filter_map(|face| {
            let (first, others) = face.split_first()?;
            let triangles = others.windows(2).filter_map(|pair| match pair {
                [two, three] => {
                    let corners = [*first, *two, *three].map(|corner| self.point(corner));
                    depth_in(corners, ray)
                }
                _ => None,
            });
            Some((face, triangles.min_by(f32::total_cmp)?))
        });
        let face = faces.min_by(|(_, one), (_, other)| one.total_cmp(other));
        face.map(|(face, _)| face.clone()).unwrap_or_default()
    }

    fn select(&mut self, points: &[usize], extends: bool) {
        if !extends {
            self.selected.clear();
        }
        let are_selected = points.iter().all(|point| self.selected.contains(point));
        for point in points {
            if are_selected {
                self.selected.remove(point);
            } else {
                self.selected.insert(*point);
            }
        }
    }

    fn start_pull(&mut self, from: Point<Pixels>, pressed: Vec<usize>, extends: bool) {
        self.pull = Some(Pull {
            from,
            start: Vec::new(),
            offset: [0.; 3],
            pressed,
            extends,
        });
    }

    fn pull_to(&mut self, offset: Vector) {
        let Some(mut pull) = self.pull.take() else {
            return;
        };
        if pull.start.is_empty() {
            let is_selected = pull.pressed.iter().all(|it| self.selected.contains(it));
            if !is_selected {
                self.select(&pull.pressed, pull.extends);
            }
            let moved = self.selected.iter().filter(|index| self.is_free(index));
            pull.start = moved.map(|index| (*index, self.point(*index))).collect();
        }
        pull.offset = offset;
        for (index, start) in &pull.start {
            if let Some(point) = self.shape.points.get_mut(*index) {
                *point = add(*start, offset);
            }
        }
        self.pull = Some(pull);
        self.shown = None;
    }

    /// How far to pull new faces out, and which way.
    fn extrusion(&self, faces: &[usize]) -> Vector {
        let mut normal = [0.; 3];
        let (mut length, mut count) = (0., 0.);
        for face in faces.iter().filter_map(|face| self.shape.faces.get(*face)) {
            let corners: Vec<_> = face.iter().map(|corner| self.point(*corner)).collect();
            if let [one, two, three, ..] = corners.as_slice() {
                let sides = [subtract(*two, *one), subtract(*three, *one)];
                normal = add(normal, cross(sides[0], sides[1]));
            }
            for [start, end] in edges_of(face) {
                let edge = subtract(self.point(end), self.point(start));
                length += dot(edge, edge).sqrt();
                count += 1.;
            }
        }
        scaled(normalized(normal), length / f32::max(count, 1.) / 2.)
    }

    fn marks(&self, camera: &Camera) -> [Vec<Segment>; 3] {
        let line = |line: &Ends| Segment {
            start: self.point(line[0]),
            end: self.point(line[1]),
        };
        let shown = self.lines.iter();
        let shown = shown.filter(|line| line.iter().all(|end| self.is_free(end)));
        let mut selected: Vec<_> = self.selected_edges().iter().map(line).collect();
        let mut plain = Vec::new();
        let reach = MARK / camera.scale;
        let (right, up) = (scaled(camera.right, reach), scaled(camera.up, reach));
        for index in (0..self.shape.points.len()).filter(|index| self.is_free(index)) {
            let point = self.point(index);
            let corners = [
                add(point, add(right, up)),
                add(point, subtract(right, up)),
                subtract(point, add(right, up)),
                add(point, subtract(up, right)),
            ];
            let sides = corners.iter().zip(corners.iter().cycle().skip(1));
            let sides = sides.map(|(start, end)| Segment {
                start: *start,
                end: *end,
            });
            if self.selected.contains(&index) {
                selected.extend(sides);
            } else {
                plain.extend(sides);
            }
        }
        [shown.map(line).collect(), plain, selected]
    }
}

impl PartCanvas {
    /// Whether a person edits a form, which the part does not have yet.
    pub(crate) fn is_sculpting(&self) -> bool {
        let cage = self.freeform.cage.as_ref();
        cage.is_some_and(|cage| cage.form().is_some())
    }

    pub(crate) fn is_cage_typing(&self) -> bool {
        self.freeform.editing.is_some()
    }

    /// Tells a person why another tool does not start. Returns whether that is so.
    pub(crate) fn refuses_while_sculpting(&self, cx: &mut Context<Self>) -> bool {
        if self.is_sculpting() {
            self.design.update(cx, |design, cx| {
                design.show_notice("Finish the freeform shape first, or discard it.", cx)
            });
        }
        self.is_sculpting()
    }

    /// Shows the shape that a tool has opened.
    pub(crate) fn open_cage(&mut self, opener: Option<&str>, cx: &mut Context<Self>) {
        self.freeform = Freeform {
            is_on_surface: opener.is_some_and(|opener| SURFACE_OPENERS.contains(&opener)),
            task: self.freeform.task.take(),
            ..Freeform::default()
        };
        self.tools.selection.clear();
        self.run_form("form.prototype.inspect", json!({}), cx);
    }

    pub(crate) fn edit_form(&mut self, step: &str, cx: &mut Context<Self>) {
        self.freeform = Freeform::default();
        self.tools.selection.clear();
        let feature = json!({ "feature": step.parse::<u64>().unwrap_or_default() });
        let opened = self
            .design
            .update(cx, |design, cx| design.change("form.edit", feature, cx));
        cx.spawn(async move |this, cx| {
            if opened.await.is_none() {
                return;
            }
            if let Err(error) = this.update(cx, |this, cx| this.open_cage(None, cx)) {
                log::debug!("the design closed before its form opened: {error}");
            }
        })
        .detach();
    }

    /// Reads the cage again after the design has changed.
    pub(crate) fn load_cage(&mut self, cx: &mut Context<Self>) {
        if self.is_sculpting() {
            self.run_form("form.prototype.inspect", json!({}), cx);
            return;
        }
        let step = self.selected_history_step(cx);
        let step = step.filter(|step| step.kind.to_lowercase().contains("tspline"));
        let (Some(step), Some(session)) = (step, self.session(cx)) else {
            self.freeform.cage = None;
            return;
        };
        let id = step.id;
        let feature = json!({ "feature": id.parse::<u64>().unwrap_or_default() });
        let net = session.update(cx, |session, cx| {
            session.query_as::<Net>("surface.tspline.net", feature, cx)
        });
        self.freeform.task = Some(cx.spawn(async move |this, cx| {
            let net = net.await;
            let shown = this.update(cx, |this, cx| {
                let selected = match this.freeform.cage.take() {
                    Some(cage) if matches!(&cage.source, Source::Step(step) if *step == id) => {
                        cage.selected
                    }
                    _ => BTreeSet::new(),
                };
                match net {
                    Ok(net) => {
                        let mut cage = Cage::of_step(id, net);
                        cage.selected = selected;
                        let count = cage.shape.points.len();
                        cage.selected.retain(|point| *point < count);
                        this.freeform.cage = Some(cage);
                    }
                    Err(error) => log::warn!("could not read the points of a surface: {error:#}"),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its points were read: {error}");
            }
        }));
    }

    /// Changes the open form, which leaves the design as it is.
    fn run_form(&mut self, command: &'static str, arguments: Value, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            self.freeform.cage = None;
            return;
        };
        let before = self.freeform.task.take();
        self.freeform.task = Some(cx.spawn(async move |this, cx| {
            if let Some(before) = before {
                before.await;
            }
            let state = session.update(cx, |session, cx| {
                session.query_as::<FormState>(command, arguments, cx)
            });
            let state = state.await;
            let shown = this.update(cx, |this, cx| {
                match state {
                    Ok(state) => this.show_form(state),
                    Err(error) => {
                        this.design
                            .update(cx, |design, cx| design.show_error(&error, cx));
                        // The points go back to where the engine has them.
                        if command != "form.prototype.inspect" {
                            this.reload_form(cx);
                        }
                    }
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its form was read: {error}");
            }
        }));
    }

    fn reload_form(&mut self, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            let read = this.update(cx, |this, cx| {
                this.run_form("form.prototype.inspect", json!({}), cx)
            });
            if let Err(error) = read {
                log::debug!("the design closed before its form was read again: {error}");
            }
        });
    }

    fn show_form(&mut self, state: FormState) {
        if !state.active {
            self.freeform = Freeform {
                task: self.freeform.task.take(),
                ..Freeform::default()
            };
            return;
        }
        let before = self.freeform.cage.take();
        let is_moving = |cage: &Cage| cage.pull.as_ref().is_some_and(|it| !it.start.is_empty());
        if before.as_ref().is_some_and(is_moving) {
            // The end of the drag brings a newer state.
            self.freeform.cage = before;
            return;
        }
        let mut cage = Cage::of_form(state, self.freeform.is_on_surface);
        if let Some(before) = before.filter(|before| before.form().is_some()) {
            cage.hides_part = before.hides_part;
            let count = cage.shape.points.len();
            // New faces keep the number of the one that they were pulled from.
            let faces = before.selected_faces();
            let is_same = before.shape.faces.len() == cage.shape.faces.len();
            cage.selected = if is_same || faces.is_empty() {
                before.selected.clone()
            } else {
                let faces = faces.iter().filter_map(|it| cage.shape.faces.get(*it));
                faces.flatten().copied().collect()
            };
            cage.selected.retain(|point| *point < count);
            cage.pull = before.pull;
        }
        self.freeform.cage = Some(cage);
    }

    /// The part with the smooth shape in it, while a person edits one.
    pub(crate) fn sculpted_part(&mut self) -> Option<Arc<Part>> {
        let part = self.part.clone()?;
        let is_on_surface = self.freeform.is_on_surface;
        let cage = self.freeform.cage.as_mut()?;
        let state = cage.form()?;
        if let Some(shown) = &cage.shown {
            return Some(shown.clone());
        }
        let is_curved = |profile: &Value| !profile["chart"].is_null();
        let is_on_surface = is_on_surface || state.profile.as_ref().is_some_and(is_curved);
        let shape = if is_on_surface {
            None
        } else if state.hierarchy.is_some() {
            Some(cage.shape.clone())
        } else {
            Some(cage.shape.smooth())
        };
        let (vertices, indices) = shape.map(|shape| shape.triangles()).unwrap_or_default();
        let shown = Arc::new(part.with_shape(!cage.hides_part, &vertices, &indices));
        cage.shown = Some(shown.clone());
        Some(shown)
    }

    /// The lines of the cage, its points, and what is selected of both.
    pub(crate) fn cage_marks(&self, camera: &Camera) -> [Vec<Segment>; 3] {
        let cage = self.freeform.cage.as_ref();
        cage.map(|cage| cage.marks(camera)).unwrap_or_default()
    }

    /// Where the arrows start that move the selected points, and how far they
    /// have moved.
    pub(crate) fn cage_anchor(&self) -> Option<(Vector, Vector)> {
        let cage = self.freeform.cage.as_ref()?;
        let middle = cage.middle()?;
        let offset = cage.pull.as_ref().map_or([0.; 3], |pull| pull.offset);
        Some((subtract(middle, offset), offset))
    }

    pub(crate) fn start_cage_arrow(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let can_change = self.design.update(cx, |design, cx| design.begin_change(cx));
        if let Some(cage) = self.freeform.cage.as_mut().filter(|_| can_change) {
            cage.start_pull(position, Vec::new(), true);
        }
    }

    pub(crate) fn move_cage(&mut self, offset: Vector, cx: &mut Context<Self>) {
        if let Some(cage) = &mut self.freeform.cage {
            cage.pull_to(offset);
            cx.notify();
        }
    }

    pub(crate) fn press_cage(
        &mut self,
        position: Point<Pixels>,
        extends: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(camera), false) = (self.camera, self.freeform.is_finishing) else {
            return false;
        };
        let (origin, size) = (self.bounds.origin, self.bounds.size);
        let Some(cage) = &mut self.freeform.cage else {
            return false;
        };
        let hit = cage.hit(position - origin, &camera, size);
        if hit.is_empty() {
            return false;
        }
        cage.start_pull(position, hit, extends);
        cx.notify();
        true
    }

    /// Follows the mouse in the plane of the screen. Returns whether it moves
    /// points.
    pub(crate) fn drag_cage(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        let (Some(camera), Some(cage)) = (self.camera, &mut self.freeform.cage) else {
            return false;
        };
        let Some(pull) = &cage.pull else {
            return false;
        };
        let moved = position - pull.from;
        let (x, y) = (moved.x.as_f32(), moved.y.as_f32());
        if pull.start.is_empty() && x.hypot(y) < crate::part_canvas::DRAG_THRESHOLD {
            return true;
        }
        let right = scaled(camera.right, x / camera.scale);
        cage.pull_to(add(right, scaled(camera.up, -y / camera.scale)));
        cx.notify();
        true
    }

    /// Ends a drag, or selects what was clicked.
    pub(crate) fn release_cage(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(cage) = &mut self.freeform.cage else {
            return false;
        };
        let Some(pull) = cage.pull.take() else {
            return false;
        };
        cx.notify();
        if pull.start.is_empty() {
            cage.select(&pull.pressed, pull.extends);
            return true;
        }
        self.send_points(pull.start, cx);
        true
    }

    /// Tells the engine where points are now, with where they were.
    fn send_points(&mut self, moved: Vec<(usize, Vector)>, cx: &mut Context<Self>) {
        let Some(cage) = &self.freeform.cage else {
            return;
        };
        if moved.is_empty() {
            return;
        }
        let places: Vec<_> = moved
            .iter()
            .map(|(index, _)| exact(cage.point(*index)))
            .collect();
        match &cage.source {
            Source::Form(_) => {
                let vertices: Vec<_> = moved.iter().map(|(index, _)| *index).collect();
                let arguments = json!({ "vertices": vertices, "positions": places });
                self.run_form("form.prototype.set_vertices", arguments, cx);
            }
            Source::Step(step) => {
                let from: Vec<_> = moved.iter().map(|(_, start)| start).collect();
                let feature = step.parse::<u64>().unwrap_or_default();
                let arguments = json!({ "feature": feature, "points": from, "to": places });
                self.change("surface.tspline.move_points", arguments, cx);
            }
        }
    }

    /// Selects nothing. Returns whether something was selected.
    pub(crate) fn clear_cage_selection(&mut self) -> bool {
        let cage = self.freeform.cage.as_mut();
        cage.is_some_and(|cage| !std::mem::take(&mut cage.selected).is_empty())
    }

    pub(crate) fn step_form_history(&mut self, is_undo: bool, cx: &mut Context<Self>) -> bool {
        if !self.is_sculpting() {
            return false;
        }
        let command = if is_undo {
            "form.prototype.undo"
        } else {
            "form.prototype.redo"
        };
        let (can_undo, can_redo) = self.form_history().unwrap_or_default();
        if if is_undo { can_undo } else { can_redo } {
            self.run_form(command, json!({}), cx);
        }
        true
    }

    /// Whether the open form has something to undo, and to redo.
    pub(crate) fn form_history(&self) -> Option<(bool, bool)> {
        let state = self.freeform.cage.as_ref()?.form()?;
        Some((state.undo > 0, state.redo > 0))
    }

    fn change_topology(&mut self, tool: &str, mut arguments: Value, cx: &mut Context<Self>) {
        arguments["tool"] = json!(tool);
        self.run_form("form.prototype.topology", arguments, cx);
    }

    fn crease(&mut self, sharpness: f64, cx: &mut Context<Self>) {
        let Some(cage) = &self.freeform.cage else {
            return;
        };
        let edges = cage.selected_edges();
        let picked = if edges.is_empty() {
            json!({ "vertices": cage.selected })
        } else {
            json!({ "edges": edges })
        };
        if sharpness == 0. {
            self.change_topology("uncrease", picked, cx);
        } else {
            let mut picked = picked;
            picked["distance"] = json!(sharpness);
            self.change_topology("crease", picked, cx);
        }
    }

    /// Why an edit cannot be done with what is selected.
    fn sculpt_refusal(&self, edit: SculptEdit) -> Option<&'static str> {
        let cage = self.freeform.cage.as_ref()?;
        if self.freeform.is_finishing {
            return Some("The shape is being finished");
        }
        match edit {
            SculptEdit::Extrude | SculptEdit::Delete => cage
                .selected_faces()
                .is_empty()
                .then_some("Select a face first"),
            SculptEdit::InsertLoop => {
                (cage.selected_edges().len() != 1).then_some("Select one edge first")
            }
            SculptEdit::FillHole => cage
                .selected_openings()
                .is_empty()
                .then_some("Select an edge of an opening first"),
            SculptEdit::Bridge => (cage.selected_openings().len() != 2)
                .then_some("Select an edge of each of two openings first"),
            SculptEdit::Smooth | SculptEdit::Finish | SculptEdit::Discard => None,
        }
    }

    pub(crate) fn has_forms(&self, cx: &App) -> bool {
        let session = self.session(cx);
        session.is_some_and(|session| {
            let history = session.read(cx).state().history.as_ref();
            let mut steps = history.into_iter().flat_map(|history| &history.steps);
            steps.any(|step| step.kind == FORM_STEP)
        })
    }

    pub(crate) fn sculpt(&mut self, action: &Sculpt, cx: &mut Context<Self>) {
        if !self.is_sculpting() {
            return;
        }
        if let Some(refusal) = self.sculpt_refusal(action.edit) {
            self.design
                .update(cx, |design, cx| design.show_notice(refusal, cx));
            return;
        }
        let Some(cage) = &self.freeform.cage else {
            return;
        };
        match action.edit {
            SculptEdit::Extrude => {
                let faces = cage.selected_faces();
                let way = exact(cage.extrusion(&faces));
                let arguments = json!({ "faces": faces, "displacement": way });
                self.change_topology("extrude_faces", arguments, cx);
            }
            SculptEdit::InsertLoop => {
                let edge = cage.selected_edges().first().copied();
                self.run_form("form.prototype.insert_loop", json!({ "edge": edge }), cx);
            }
            SculptEdit::FillHole => {
                let edges = cage.selected_openings().concat();
                self.change_topology("fill_hole", json!({ "edges": edges }), cx);
            }
            SculptEdit::Bridge => {
                let openings = cage.selected_openings();
                let edges: Vec<_> = openings.iter().filter_map(|it| it.first()).collect();
                self.change_topology("bridge", json!({ "edges": edges }), cx);
            }
            SculptEdit::Smooth => {
                let arguments = json!({ "vertices": cage.selected });
                self.run_form("form.prototype.smooth", arguments, cx);
            }
            SculptEdit::Delete => {
                let arguments = json!({ "faces": cage.selected_faces() });
                self.change_topology("delete_faces", arguments, cx);
            }
            SculptEdit::Finish => self.finish_form(cx),
            SculptEdit::Discard => self.run_form("form.prototype.close", json!({}), cx),
        }
    }

    fn finish_form(&mut self, cx: &mut Context<Self>) {
        let mut arguments = json!({});
        let is_new = self
            .freeform
            .cage
            .as_ref()
            .and_then(Cage::form)
            .is_some_and(|state| state.editing_feature.is_none());
        if let Some(result) = self.freeform.result.or(is_new.then_some("new"))
            && !self.freeform.is_on_surface
        {
            arguments["operation"] = json!(result);
        }
        self.freeform.is_finishing = true;
        let before = self.freeform.task.take();
        let design = self.design.clone();
        cx.spawn(async move |this, cx| {
            if let Some(before) = before {
                before.await;
            }
            let finished = design.update(cx, |design, cx| {
                design.change("form.prototype.commit", arguments, cx)
            });
            let reply = finished.await;
            let shown = this.update(cx, |this, cx| {
                this.freeform.is_finishing = false;
                if let Some(reply) = reply {
                    this.freeform = Freeform::default();
                    if let Some(step) = reply["feature"].as_u64() {
                        this._load_step = this.show_step(step.to_string().into(), cx);
                    }
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its form was finished: {error}");
            }
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn sculpt_hint(&self) -> Option<&'static str> {
        if self.freeform.is_finishing {
            return Some("Turning the shape into a solid… This can take some seconds.");
        }
        self.is_sculpting().then_some(
            "Click a point, an edge or a face, with Shift for more, and drag it. Finish the \
             shape to keep it.",
        )
    }

    pub(crate) fn sculpt_toolbar(&self, cx: &Context<Self>) -> Vec<Tool> {
        let button = |id, icon, label: &'static str, edit| {
            let button = ToolButton::new(id, icon, label, Sculpt { edit });
            Tool::Button(button.unavailable(self.sculpt_refusal(edit)))
        };
        let nothing = self
            .freeform
            .cage
            .as_ref()
            .is_none_or(|cage| cage.selected.is_empty());
        let crease = |title: &'static str, sharpness| -> MenuChoice {
            self.choice(title, cx, move |this, _, cx| this.crease(sharpness, cx))
                .unavailable(nothing.then_some("Select an edge or a point first"))
        };
        let state = self.freeform.cage.as_ref().and_then(Cage::form);
        let symmetry = state.and_then(|state| state.symmetry);
        let mirror = |title: &'static str, axis: Option<usize>| {
            self.choice(title, cx, move |this, _, cx| {
                this.run_form("form.prototype.symmetry", json!({ "axis": axis }), cx)
            })
            .on(symmetry == axis)
        };
        vec![
            button(
                "sculpt-finish",
                IconName::Check,
                "Finish Shape",
                SculptEdit::Finish,
            ),
            button(
                "sculpt-discard",
                IconName::Close,
                "Discard Changes to Shape",
                SculptEdit::Discard,
            ),
            Tool::Separator,
            button(
                "sculpt-extrude",
                IconName::Extrude,
                "Extrude Faces",
                SculptEdit::Extrude,
            ),
            button(
                "sculpt-loop",
                IconName::SquarePlus,
                "Insert Edge Loop",
                SculptEdit::InsertLoop,
            ),
            button(
                "sculpt-bridge",
                IconName::Link,
                "Bridge Openings",
                SculptEdit::Bridge,
            ),
            button(
                "sculpt-fill",
                IconName::Rectangle,
                "Fill Hole",
                SculptEdit::FillHole,
            ),
            button(
                "sculpt-smooth",
                IconName::SketchSpline,
                "Even Out Points",
                SculptEdit::Smooth,
            ),
            button(
                "sculpt-delete",
                IconName::Trash,
                "Delete Faces",
                SculptEdit::Delete,
            ),
            Tool::Separator,
            Tool::Menu {
                id: "sculpt-crease",
                label: "Crease".into(),
                choices: vec![
                    crease("Sharp", SHARP),
                    crease("Soft", SOFT),
                    crease("None", 0.),
                ],
            },
            Tool::Menu {
                id: "sculpt-symmetry",
                label: "Symmetry".into(),
                choices: vec![
                    mirror("Off", None),
                    mirror("Left and Right", Some(0)),
                    mirror("Front and Back", Some(1)),
                    mirror("Top and Bottom", Some(2)),
                ],
            },
        ]
    }

    fn edit_place(&mut self, axis: usize, window: &mut Window, cx: &mut Context<Self>) {
        let middle = self.freeform.cage.as_ref().and_then(Cage::middle);
        let Some(side) = middle.and_then(|middle| middle.get(axis).copied()) else {
            return;
        };
        let text = rounded(side.into()).to_string();
        let editing = FieldEditor::open(axis, text, window, cx, Self::commit_place);
        self.freeform.editing = Some(editing);
        cx.notify();
    }

    fn commit_place(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.freeform.editing.take() else {
            return;
        };
        cx.notify();
        let (Ok(side), Some(axis)) = (
            editing.text(cx).trim().parse::<f32>(),
            AXES.get(editing.index),
        ) else {
            return;
        };
        let middle = self.freeform.cage.as_ref().and_then(Cage::middle);
        let Some(middle) = middle.filter(|_| side.is_finite()) else {
            return;
        };
        let distance = side - dot(middle, *axis);
        if distance.abs() < 1e-4 {
            return;
        }
        self.start_cage_arrow(Point::default(), cx);
        self.move_cage(scaled(*axis, distance), cx);
        self.release_cage(cx);
    }

    fn cancel_place(&mut self, cx: &mut Context<Self>) {
        self.freeform.editing = None;
        cx.notify();
    }

    pub(crate) fn render_cage(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let cage = self.freeform.cage.as_ref()?;
        let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
        let title = match &cage.source {
            Source::Form(_) => "Freeform Shape",
            Source::Step(_) => "Control Points",
        };
        let mut panel = v_flex().w_full().gap_1().child(Label::new(title));
        match (cage.middle(), cage.selected.len()) {
            (Some(middle), count) => {
                let selected = if count == 1 {
                    "1 point selected".into()
                } else {
                    format!("{count} points selected, with their middle at")
                };
                panel = panel.child(small(selected.into()).color(Color::Muted));
                for (index, name) in AXIS_NAMES.into_iter().enumerate() {
                    let editing = self.freeform.editing.as_ref();
                    let value = match editing.filter(|editing| editing.index == index) {
                        Some(editing) => editing.render(cx, Self::commit_place, Self::cancel_place),
                        None => {
                            let side = middle.get(index).copied().unwrap_or_default();
                            let text = format!("{} mm", rounded(side.into()));
                            let edit = cx.listener(move |this, _, window, cx| {
                                this.edit_place(index, window, cx)
                            });
                            div()
                                .debug_selector(|| format!("cage-place-{index}"))
                                .child(
                                    editable_value(("cage-place", index), small(text.into()), cx)
                                        .on_click(edit),
                                )
                                .into_any_element()
                        }
                    };
                    panel = panel.child(row(name, value, cx));
                }
            }
            (None, _) => {
                panel = panel.child(
                    small("Click a point or an edge on the canvas to move it.".into())
                        .color(Color::Muted),
                )
            }
        }
        let Source::Form(state) = &cage.source else {
            return Some(panel.child(ui::Divider::horizontal()).into_any_element());
        };
        if self.freeform.is_on_surface {
            panel = panel.child(
                small("The surface follows its points when you finish.".into()).color(Color::Muted),
            );
        } else {
            let chosen = self
                .freeform
                .result
                .or(state.editing_feature.is_none().then_some("new"));
            panel = panel.child(small("Result".into()));
            for (result, title) in RESULTS {
                let is_chosen = ToggleState::from(chosen == Some(result));
                panel = panel.child(
                    Checkbox::new(SharedString::from(format!("sculpt-{result}")), is_chosen)
                        .label(title)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.freeform.result = Some(result);
                            cx.notify();
                        })),
                );
            }
        }
        let shows_part = ToggleState::from(!cage.hides_part);
        let others = Checkbox::new("sculpt-others", shows_part)
            .label("Show the Rest of the Part")
            .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                if let Some(cage) = &mut this.freeform.cage {
                    cage.hides_part = !state.selected();
                    cage.shown = None;
                }
                cx.notify();
            }));
        Some(
            panel
                .child(ui::Divider::horizontal())
                .child(others)
                .into_any_element(),
        )
    }

    #[cfg(test)]
    pub(crate) fn cage_counts(&self) -> Option<[usize; 3]> {
        let cage = self.freeform.cage.as_ref()?;
        let shape = &cage.shape;
        Some([shape.points.len(), shape.faces.len(), cage.selected.len()])
    }

    #[cfg(test)]
    pub(crate) fn select_cage_point(&mut self, index: usize) {
        self.freeform.cage.as_mut().unwrap().select(&[index], false);
    }

    /// Selects the point nearest to a place.
    #[cfg(test)]
    pub(crate) fn select_cage_place(&mut self, place: Vector) -> usize {
        let cage = self.freeform.cage.as_ref().unwrap();
        let far = |index: &usize| {
            let offset = subtract(cage.point(*index), place);
            dot(offset, offset)
        };
        let points = 0..cage.shape.points.len();
        let nearest = points.min_by(|one, other| far(one).total_cmp(&far(other)));
        let nearest = nearest.unwrap();
        self.select_cage_point(nearest);
        nearest
    }

    #[cfg(test)]
    pub(crate) fn cage_point(&self, index: usize) -> Vector {
        self.freeform.cage.as_ref().unwrap().point(index)
    }
}

pub fn axis(index: usize) -> Vector {
    AXES.get(index).copied().unwrap_or_default()
}
