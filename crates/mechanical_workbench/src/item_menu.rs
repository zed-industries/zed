//! What a right click offers for the things under the pointer, and for the
//! steps of the history.

use engineering_engine::HistoryStep;
use engineering_workbench::{
    MenuChoice, PlacedMenu, ZoomToFit,
    camera::{Camera, Plane, dot, subtract},
};
use gpui::{Pixels, Point, SharedString, Window};
use serde_json::json;
use ui::prelude::*;

use crate::{
    PartCanvas,
    freeform::FORM_STEP,
    layout,
    part::point_on,
    part_canvas::Sketch as StartSketch,
    picking::{Pick, Pickable, PickedItem},
};

const FACE_TOOLS: [&str; 5] = [
    "solid.press_pull",
    "solid.offset_face",
    "solid.hole",
    "solid.shell",
    "face.delete",
];
const EDGE_TOOLS: [&str; 2] = ["solid.fillet", "solid.chamfer"];
/// Further tools that start from an edge.
const EDGE_REFERENCES: [&str; 4] = [
    "construct.axis.edge",
    "construct.plane.at_angle",
    "construct.plane.along_path",
    "construct.point.center",
];
const BODY_TOOLS: [&str; 4] = [
    "solid.move",
    "material.assign",
    "appearance.assign",
    "solid.remove",
];
const CURVE_TOOLS: [&str; 5] = [
    layout::DIMENSION,
    "sketch.construction",
    "sketch.offset",
    "sketch.mirror",
    "sketch.delete",
];

impl PartCanvas {
    /// Selects what is under the pointer, unless it is selected already.
    fn select_for_menu(&mut self, position: Point<Pixels>) {
        let (Some(camera), Some(part)) = (self.camera, self.seen_part()) else {
            return;
        };
        let ray = camera.ray(position - self.bounds.origin, self.bounds.size);
        let reach = self.reach();
        let pick = if part.active_sketch.is_some() {
            part.pick(ray, reach, &[Pickable::SketchPoint, Pickable::Curve])
        } else {
            // A curve behind the part is not what a person points at.
            let curve = part.pick(ray, reach, &[Pickable::Curve]).filter(|pick| {
                let PickedItem::Curve { sketch, at, .. } = &pick.item else {
                    return false;
                };
                let sketch = part.sketches.iter().find(|shown| shown.id == *sketch);
                sketch.is_some_and(|sketch| {
                    let point = point_on(sketch.plane, *at);
                    dot(subtract(point, ray.origin), ray.direction) <= part.sight(ray, reach)
                })
            });
            curve.or_else(|| {
                part.pick(
                    ray,
                    reach,
                    &[Pickable::Edge, Pickable::Face, Pickable::Plane],
                )
            })
        };
        let selection = &mut self.tools.selection;
        match pick {
            Some(pick) if selection.iter().any(|other| other.is_same(&pick)) => {}
            Some(pick) => *selection = vec![pick],
            None => selection.clear(),
        }
    }

    pub(crate) fn open_item_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.part.is_none() || self.is_playing() {
            return;
        }
        let groups = if self.tools.is_in_use() {
            vec![self.tool_choices(cx), self.view_choices(cx)]
        } else {
            self.select_for_menu(position);
            self.item_choices(cx)
        };
        let focus_handle = self.focus_handle.clone();
        let menu = PlacedMenu::open(
            groups,
            position,
            focus_handle,
            window,
            cx,
            |this: &mut Self| this.item_menu = None,
        );
        self.item_menu = Some(menu);
        cx.notify();
    }

    /// A tool of the toolbar, for the selection or for the bodies it is on.
    fn tool_choice(
        &self,
        command: &'static str,
        selection: Option<Vec<Pick>>,
        cx: &Context<Self>,
    ) -> Option<MenuChoice> {
        let operation = layout::operation(command)?;
        let choice = self.choice(operation.title, cx, move |this, window, cx| {
            if let Some(selection) = &selection {
                this.tools.selection = selection.clone();
            }
            this.run_tool(command, window, cx);
        });
        Some(choice.unavailable(self.unavailable(operation, cx)))
    }

    fn tool_choices(&self, cx: &Context<Self>) -> Vec<MenuChoice> {
        let mut choices = Vec::new();
        if self.tools.can_confirm() {
            choices.push(self.choice("Accept", cx, |this, window, cx| {
                this.confirm(&menu::Confirm, window, cx)
            }));
        }
        choices.push(self.choice("Cancel", cx, |this, window, cx| {
            this.close_form(window, cx);
            this.tools.drawing = None;
            cx.notify();
        }));
        choices
    }

    fn item_choices(&self, cx: &Context<Self>) -> Vec<Vec<MenuChoice>> {
        let tools = |commands: &[&'static str]| -> Vec<MenuChoice> {
            let choices = commands.iter();
            choices
                .filter_map(|command| self.tool_choice(command, None, cx))
                .collect()
        };
        let selected = self.tools.selection.last().map(|pick| pick.item.clone());
        let mut groups = Vec::new();
        if self.active_plane().is_some() {
            if selected.is_some() {
                groups.push(tools(&CURVE_TOOLS));
            }
            groups.push(vec![
                self.choice("Finish Sketch", cx, |this, _, cx| {
                    this.change("sketch.finish", json!({}), cx)
                }),
                self.choice("Extrude", cx, |this, window, cx| {
                    this.run_tool(layout::EXTRUDE, window, cx)
                })
                .unavailable(self.refusal(layout::EXTRUDE, cx)),
            ]);
            groups.push(self.view_choices(cx));
            return groups;
        }
        let start_sketch = |label: SharedString| {
            self.choice(label, cx, |this, window, cx| {
                this.start_sketch(&StartSketch, window, cx)
            })
            .unavailable(self.refusal("sketch.create", cx))
        };
        match selected {
            Some(PickedItem::Face { is_flat, .. }) => {
                let sketch = start_sketch("Sketch on Face".into());
                groups.push(vec![if is_flat {
                    sketch
                } else {
                    sketch.unavailable(Some("Only a flat face can hold a sketch"))
                }]);
                groups.push(tools(&FACE_TOOLS));
            }
            Some(PickedItem::Edge { .. }) => {
                groups.push(tools(&EDGE_TOOLS));
                groups.push(tools(&EDGE_REFERENCES));
            }
            Some(PickedItem::Plane(name)) => {
                groups.push(vec![
                    start_sketch(format!("Sketch on {name}").into()),
                    self.choice(format!("Hide {name}"), cx, move |this, _, cx| {
                        this.show_items(false, std::slice::from_ref(&name), cx)
                    }),
                ]);
            }
            Some(PickedItem::Curve {
                sketch,
                sketch_name,
                ..
            }) => {
                let hidden = sketch_name.clone();
                groups.push(vec![
                    self.choice(format!("Edit {sketch_name}"), cx, move |this, _, cx| {
                        this.change("sketch.edit", json!({ "sketch": sketch }), cx)
                    }),
                    self.choice("Extrude", cx, move |this, window, cx| {
                        this.start_named(layout::EXTRUDE, "sketch", &sketch_name, window, cx)
                    }),
                    self.choice(format!("Hide {hidden}"), cx, move |this, _, cx| {
                        this.show_items(false, std::slice::from_ref(&hidden), cx)
                    }),
                ]);
            }
            _ => {
                groups.push(vec![
                    start_sketch("Sketch on Ground Plane".into()),
                    self.choice("Find a Tool…", cx, |this, window, cx| {
                        this.find_tool(window, cx)
                    }),
                ]);
            }
        }
        groups.extend(self.body_choices(cx));
        if let Some(component) = self.selected_component() {
            groups.extend(self.component_choices(&component, cx));
        }
        groups.push(self.view_choices(cx));
        groups
    }

    /// The name of the innermost component that the selection is on, as the
    /// panel lists it.
    fn selected_component(&self) -> Option<SharedString> {
        let part = self.seen_part()?;
        let body = part.body_of(self.tools.selection.last()?)?;
        let listed = self.components.occurrence_names();
        let mut within = part.bodies.get(body)?.within.iter().rev();
        within.find(|name| listed.contains(name)).cloned()
    }

    /// What can be done with the bodies that the selection is on.
    fn body_choices(&self, cx: &Context<Self>) -> Option<Vec<MenuChoice>> {
        let part = self.seen_part()?;
        let mut bodies: Vec<usize> = Vec::new();
        for pick in &self.tools.selection {
            if let Some(body) = part.body_of(pick)
                && !bodies.contains(&body)
            {
                bodies.push(body);
            }
        }
        let picks: Vec<_> = bodies
            .iter()
            .filter_map(|body| part.body_pick(*body))
            .collect();
        let names: Vec<_> = bodies
            .iter()
            .filter_map(|body| Some(part.bodies.get(*body)?.name.clone()))
            .collect();
        let shown: SharedString = match names.as_slice() {
            [] => return None,
            [name] => name.clone(),
            names => format!("{} Bodies", names.len()).into(),
        };
        let (hidden, isolated) = (names.clone(), names.clone());
        let mut choices = vec![
            self.choice(format!("Hide {shown}"), cx, move |this, _, cx| {
                this.show_items(false, &hidden, cx)
            }),
            self.choice(format!("Show Only {shown}"), cx, move |this, _, cx| {
                let names: Vec<_> = isolated.iter().map(|name| name.as_ref()).collect();
                let isolate = json!({ "visible": true, "items": names, "isolate": true });
                this.change("browser.visibility", isolate, cx);
            }),
        ];
        let first = if names.len() == 1 {
            "body.rename"
        } else {
            "solid.combine"
        };
        choices.extend(
            [first]
                .into_iter()
                .chain(BODY_TOOLS)
                .filter_map(|command| self.tool_choice(command, Some(picks.clone()), cx)),
        );
        Some(choices)
    }

    pub(crate) fn show_items(
        &mut self,
        is_visible: bool,
        names: &[SharedString],
        cx: &mut Context<Self>,
    ) {
        let names: Vec<_> = names.iter().map(|name| name.as_ref()).collect();
        let items = json!({ "visible": is_visible, "items": names });
        self.change("browser.visibility", items, cx);
    }

    fn view_choices(&self, cx: &Context<Self>) -> Vec<MenuChoice> {
        let facing = self.active_plane().or_else(|| self.selected_flat_plane());
        let mut choices = Vec::new();
        if let Some(plane) = facing {
            choices.push(self.choice("Look Straight At", cx, move |this, _, cx| {
                this.look_at(plane, cx)
            }));
        }
        choices.push(self.choice("Zoom to Fit", cx, |this, window, cx| {
            this.zoom_to_fit(&ZoomToFit, window, cx)
        }));
        let has_bodies = self.has_bodies();
        choices.push(
            self.choice("Section View", cx, |this, _, cx| this.toggle_section(cx))
                .on(self.section.is_some())
                .unavailable((!has_bodies).then_some("There is no body to cut")),
        );
        choices.extend(self.layer_choices(cx));
        if !self.tools.is_in_use() {
            choices.push(self.choice("Show All Bodies", cx, |this, _, cx| {
                // The engine's own Show All brings back every used sketch too.
                let bodies = json!({ "visible": true, "folder": "bodies" });
                this.change("browser.visibility", bodies, cx);
            }));
            choices.push(self.choice("Show All Planes", cx, |this, _, cx| {
                let planes = json!({ "visible": true, "folder": "construction" });
                this.change("browser.visibility", planes, cx);
            }));
        }
        choices
    }

    fn selected_flat_plane(&self) -> Option<Plane> {
        let part = self.seen_part()?;
        match &self.tools.selection.last()?.item {
            PickedItem::Face {
                index,
                point,
                is_flat: true,
                snap: None,
                ..
            } => part.plane_of(*index, *point),
            PickedItem::Plane(name) => {
                let named = part.planes.iter().find(|plane| plane.name == *name)?;
                Some(named.plane)
            }
            _ => None,
        }
    }

    fn look_at(&mut self, plane: Plane, cx: &mut Context<Self>) {
        if let Some(camera) = &mut self.camera {
            *camera = Camera::facing(plane, camera.scale);
            cx.notify();
        }
    }

    pub(crate) fn choices_for_step(
        &self,
        step: &HistoryStep,
        cx: &Context<Self>,
    ) -> Vec<Vec<MenuChoice>> {
        let mut change = Vec::new();
        if step.kind == "Sketch" {
            let name = step.name.clone();
            change.push(self.choice("Edit Sketch", cx, move |this, _, cx| {
                this.change("sketch.edit", json!({ "sketch": name.as_ref() }), cx)
            }));
            let name = step.name.clone();
            change.push(self.choice("Extrude", cx, move |this, window, cx| {
                this.start_named(layout::EXTRUDE, "sketch", &name, window, cx)
            }));
        }
        if step.kind == FORM_STEP {
            let id = step.id.clone();
            change.push(self.choice("Edit Freeform Shape", cx, move |this, _, cx| {
                this.edit_form(&id, cx)
            }));
        }
        let selected = step.clone();
        change.push(self.choice("Show Properties", cx, move |this, _, cx| {
            this.close_tools();
            this._load_step = this.show_step(selected.id.clone(), cx);
        }));
        let name = step.name.clone();
        change.push(self.choice("Rename Step", cx, move |this, window, cx| {
            this.start_named("timeline.rename", "feature", &name, window, cx)
        }));
        let is_suppressed = step.is_suppressed;
        let title = if is_suppressed {
            "Turn On Again"
        } else {
            "Suppress"
        };
        let (suppressed, deleted) = (step.name.clone(), step.name.clone());
        let turn = self.choice(title, cx, move |this, _, cx| {
            let feature = json!({ "feature": suppressed.as_ref(), "suppressed": !is_suppressed });
            this.change("timeline.suppress", feature, cx);
        });
        let delete = self.choice("Delete", cx, move |this, _, cx| {
            let features = json!({ "features": [deleted.as_ref()] });
            this.change("timeline.delete", features, cx);
        });
        vec![change, vec![turn, delete]]
    }
}
