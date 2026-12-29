//! Shows the solid parts that a mechanism becomes, and creates them.

use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use engineering_engine::solidcraft::create_part;
use engineering_workbench::{
    Applied, Design, FieldEditor, LiveCanvas as _, applied_line, editable_value,
};
use gpui::{BackgroundExecutor, Entity, Task, Window};
use serde_json::json;
use ui::prelude::*;
use workspace::WorkbenchKind;

use crate::{
    MechanismCanvas,
    mechanism_canvas::ApplyTo3D,
    solid::{Plan, Sizes, SolidSource, plan},
};

const SIZE_NAMES: [&str; 3] = ["Frame Thickness", "Link Width", "Pin Diameter"];

/// Solid parts that a person looks at before they are created.
pub struct Preview {
    source: SolidSource,
    pub sizes: Sizes,
    /// The parts, or why there are none.
    plan: Result<Arc<Plan>, SharedString>,
    editing: Option<FieldEditor>,
    is_creating: bool,
}

impl Preview {
    fn new(source: SolidSource) -> Self {
        let sizes = Sizes::default();
        Self {
            plan: planned(&source, sizes),
            source,
            sizes,
            editing: None,
            is_creating: false,
        }
    }

    pub fn is_typing(&self) -> bool {
        self.editing.is_some()
    }

    fn sizes(&mut self) -> [&mut f64; 3] {
        let Sizes {
            frame_thickness,
            width,
            pin,
        } = &mut self.sizes;
        [frame_thickness, width, pin]
    }
}

fn planned(source: &SolidSource, sizes: Sizes) -> Result<Arc<Plan>, SharedString> {
    match plan(source, sizes) {
        Ok(plan) => Ok(Arc::new(plan)),
        Err(error) => Err(error.to_string().into()),
    }
}

async fn create(plan: Arc<Plan>, file: PathBuf, executor: BackgroundExecutor) -> Result<()> {
    create_part(plan.commands(), true, &file, &executor).await
}

impl MechanismCanvas {
    pub(crate) fn preview_solid(&mut self, _: &ApplyTo3D, _: &mut Window, cx: &mut Context<Self>) {
        if self.preview.take().is_some() {
            cx.notify();
            return;
        }
        let Some(session) = self.session(cx) else {
            return;
        };
        let source = session.update(cx, |session, cx| {
            session.query_as::<SolidSource>("solid_source", json!({}), cx)
        });
        cx.spawn(async move |this, cx| {
            let source = source.await;
            let shown = this.update(cx, |this, cx| {
                match source {
                    Ok(source) => this.preview = Some(Preview::new(source)),
                    Err(error) => this.show_error(&error, cx),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the mechanism closed before its parts were shown: {error}");
            }
        })
        .detach();
    }

    /// Plans the parts again after the mechanism changed.
    pub(crate) fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        let is_waiting = |preview: &Preview| !preview.is_creating;
        if !self.preview.as_ref().is_some_and(is_waiting) {
            return;
        }
        let Some(session) = self.session(cx) else {
            return;
        };
        let source = session.update(cx, |session, cx| {
            session.query_as::<SolidSource>("solid_source", json!({}), cx)
        });
        cx.spawn(async move |this, cx| {
            let source = source.await;
            let shown = this.update(cx, |this, cx| {
                let preview = this.preview.as_mut();
                match (source, preview.filter(|preview| is_waiting(preview))) {
                    (Ok(source), Some(preview)) => {
                        preview.plan = planned(&source, preview.sizes);
                        preview.source = source;
                    }
                    (Ok(_), None) => {}
                    (Err(error), _) => this.show_error(&error, cx),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the mechanism closed before its parts were shown: {error}");
            }
        })
        .detach();
    }

    fn edit_size(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_size(cx);
        if let Some(preview) = &mut self.preview
            && !preview.is_creating
        {
            let text = preview.sizes()[index].to_string();
            let editor = FieldEditor::open(index, text, window, cx, Self::commit_size);
            preview.editing = Some(editor);
            cx.notify();
        }
    }

    fn commit_size(&mut self, cx: &mut Context<Self>) {
        let Some(preview) = &mut self.preview else {
            return;
        };
        let Some(editor) = preview.editing.take() else {
            return;
        };
        let text = editor.text(cx);
        let number = text.trim().trim_end_matches("mm").trim().parse::<f64>();
        if let Ok(number) = number {
            *preview.sizes()[editor.index] = number;
            preview.plan = planned(&preview.source, preview.sizes);
        }
        cx.notify();
    }

    fn cancel_size(&mut self, cx: &mut Context<Self>) {
        if let Some(preview) = &mut self.preview {
            preview.editing = None;
        }
        cx.notify();
    }

    pub(crate) fn render_preview(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let preview = self.preview.as_mut()?;
        let sizes = preview.sizes().map(|size| *size);
        let preview = self.preview.as_ref()?;
        let mut list = v_flex().w_full().gap_0p5();
        for (index, (name, size)) in SIZE_NAMES.into_iter().zip(sizes).enumerate() {
            let editing = preview.editing.as_ref();
            let field = match editing.filter(|editor| editor.index == index) {
                Some(editor) => editor.render(cx, Self::commit_size, Self::cancel_size),
                None => editable_value(("solid-size", index), small(format!("{size} mm")), cx)
                    .debug_selector(|| format!("solid-size-{index}"))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.edit_size(index, window, cx)),
                    )
                    .into_any_element(),
            };
            list = list.child(applied_line(name.into(), field));
        }
        let plan = match &preview.plan {
            Ok(plan) => plan,
            Err(problem) => {
                let list = list.child(small(problem.clone()).color(Color::Error));
                return Some(self.render_apply_card(list, false, false, cx));
            }
        };
        list = list.child(Label::new(format!("{} parts", plan.parts.len())).mt_2());
        for part in &plan.parts {
            let thickness = part.thickness;
            let layer = match part.layer {
                0 => format!("{thickness} mm, at the back"),
                layer => format!("{thickness} mm, layer {layer}"),
            };
            let layer = small(layer).color(Color::Muted);
            list = list.child(applied_line(part.name.clone().into(), layer));
        }
        list = list.child(small(match (plan.joints.len(), plan.motion.is_some()) {
            (1, false) => "1 joint".to_owned(),
            (1, true) => "1 joint, and the motion of the motor".to_owned(),
            (count, false) => format!("{count} joints"),
            (count, true) => format!("{count} joints, and the motion of the motor"),
        }));
        for warning in &plan.warnings {
            list = list.child(small(warning.clone()).color(Color::Warning));
        }
        if !plan.left_out.is_empty() {
            list = list.child(Label::new("Left out").mt_2());
        }
        for (name, reason) in &plan.left_out {
            let reason = small(*reason).color(Color::Muted);
            list = list.child(applied_line(name.clone().into(), reason));
        }
        Some(self.render_apply_card(list, preview.is_creating, true, cx))
    }
}

impl Applied for MechanismCanvas {
    const TITLE: &'static str = "Apply to 3D";
    const NOTE: &'static str =
        "This creates a new part file with a solid for each link. The mechanism stays as it is.";
    const CREATE: &'static str = "Create Parts…";

    fn kind(&self) -> WorkbenchKind {
        WorkbenchKind::MechanicalCad
    }

    fn design(&self) -> &Entity<Design> {
        &self.live().design
    }

    fn create_at(&mut self, path: PathBuf, cx: &mut Context<Self>) -> Task<Result<Vec<PathBuf>>> {
        self.commit_size(cx);
        let plan = match self.preview.as_mut() {
            Some(preview) => match &preview.plan {
                Ok(plan) => {
                    preview.is_creating = true;
                    plan.clone()
                }
                Err(problem) => return Task::ready(Err(anyhow::anyhow!("{problem}"))),
            },
            None => return Task::ready(Err(anyhow::anyhow!("There are no parts to create."))),
        };
        cx.notify();
        let file = path.with_extension("sc");
        let executor = cx.background_executor().clone();
        let created = cx.background_spawn(create(plan, file.clone(), executor));
        cx.spawn(async move |this, cx| {
            let created = created.await;
            this.update(cx, |this, cx| {
                if created.is_ok() {
                    this.preview = None;
                } else if let Some(preview) = &mut this.preview {
                    preview.is_creating = false;
                }
                cx.notify();
            })?;
            created.map(|()| vec![file])
        })
    }

    fn close_preview(&mut self, cx: &mut Context<Self>) {
        self.preview = None;
        cx.notify();
    }
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}

#[cfg(test)]
mod tests {
    use engineering_engine::{
        Connection, EngineAdapter as _,
        simulator::{MECHANISMS, Simulator},
        solidcraft::SolidCraft,
    };
    use gpui::TestAppContext;
    use serde_json::Value;

    use super::*;

    /// A crank, a coupler with a third joint, a rocker, and a rod that pushes a
    /// slider along a sloping line.
    fn machine() -> Value {
        json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": [0., 0.], "ground": "fixed",
                  "motor": { "link": 7, "speed": 60. } },
                { "id": 2, "name": "B", "at": [0., 30.] },
                { "id": 3, "name": "C", "at": [80., 60.] },
                { "id": 4, "name": "D", "at": [100., 0.], "ground": "fixed",
                  "limits": [10., 170.] },
                { "id": 5, "name": "E", "at": [40., 90.] },
                { "id": 6, "name": "F", "at": [170., 120.], "ground": { "slider": { "angle": 20. } } },
            ],
            "links": [
                { "id": 7, "name": "Crank", "joints": [1, 2] },
                { "id": 8, "name": "Coupler", "joints": [2, 3, 5], "thickness": 6 },
                { "id": 9, "name": "Rocker", "joints": [3, 4], "thickness": 10 },
                { "id": 10, "name": "Rod", "joints": [5, 6] },
            ],
        })
    }

    async fn ask(engine: &SolidCraft, connection: &Connection, name: &str, what: Value) -> Value {
        let reply = engine.run_raw(connection, name, what).await.unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    /// Where a point of a part is now, from its place at the start.
    fn moved(parts: &Value, part: &str, [x, y]: [f64; 2]) -> [f64; 2] {
        let children = parts["components"][0]["children"].as_array().unwrap();
        let name = format!("{part}:1");
        let child = children.iter().find(|child| child["name"] == name).unwrap();
        let entry = |row: usize, column: usize| child["transform"][row][column].as_f64().unwrap();
        [0, 1].map(|axis| x * entry(0, axis) + y * entry(1, axis) + entry(3, axis))
    }

    /// A motor whose gears turn a second wheel, which has a cam that lifts a rod.
    fn cam_gear() -> Value {
        json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": [-60., 0.], "ground": "fixed",
                  "motor": { "link": 7, "speed": 60. } },
                { "id": 2, "name": "B", "at": [-60., 8.] },
                { "id": 3, "name": "C", "at": [0., 0.], "ground": "fixed" },
                { "id": 4, "name": "D", "at": [0., 12.] },
                { "id": 5, "name": "E", "at": [0., 55.], "ground": { "slider": { "angle": 90. } } },
                { "id": 6, "name": "F", "at": [0., 100.], "ground": { "slider": { "angle": 90. } } },
            ],
            "links": [
                { "id": 7, "name": "Pinion", "joints": [1, 2] },
                { "id": 8, "name": "Camshaft", "joints": [3, 4] },
                { "id": 9, "name": "Rod", "joints": [5, 6] },
            ],
            "gears": [
                { "id": 10, "name": "Gears", "joints": [1, 3], "links": [7, 8], "teeth": [20, 40] },
            ],
            "cams": [
                { "id": 11, "name": "Cam", "joint": 3, "link": 8, "follower": 5, "roller": 6.,
                  "lift": 12., "angles": [120., 60., 120.] },
            ],
        })
    }

    #[gpui::test]
    async fn test_solid_gears_and_cams_move_like_the_mechanism(cx: &mut TestAppContext) {
        check_solid_parts(cam_gear(), 720., None, 0.05, cx).await;
    }

    /// Three shafts, where the middle one has a large and a small wheel.
    fn gear_train() -> Value {
        json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": [0., 0.], "ground": "fixed",
                  "motor": { "link": 7, "speed": 60. } },
                { "id": 2, "name": "B", "at": [0., 8.] },
                { "id": 3, "name": "C", "at": [60., 0.], "ground": "fixed" },
                { "id": 4, "name": "D", "at": [60., 20.] },
                { "id": 5, "name": "E", "at": [120., 0.], "ground": "fixed" },
                { "id": 6, "name": "F", "at": [120., 20.] },
            ],
            "links": [
                { "id": 7, "name": "Input", "joints": [1, 2] },
                { "id": 8, "name": "Middle", "joints": [3, 4] },
                { "id": 9, "name": "Output", "joints": [5, 6] },
            ],
            "gears": [
                { "id": 10, "name": "First", "joints": [1, 3], "links": [7, 8], "teeth": [20, 40] },
                { "id": 11, "name": "Second", "joints": [3, 5], "links": [8, 9], "teeth": [20, 40] },
            ],
        })
    }

    #[gpui::test]
    async fn test_a_solid_gear_train_turns_like_the_mechanism(cx: &mut TestAppContext) {
        check_solid_parts(gear_train(), 1440., None, 1e-3, cx).await;
    }

    /// A motor that moves a rack, and one wheel in a ring gear that turns.
    fn rack_and_ring() -> Value {
        json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": [0., 0.], "ground": "fixed",
                  "motor": { "link": 7, "speed": 60. }, "limits": [0., 180.] },
                { "id": 2, "name": "B", "at": [0., 9.] },
                { "id": 3, "name": "C", "at": [-80., -15.], "ground": { "slider": { "angle": 0. } } },
                { "id": 4, "name": "D", "at": [80., -15.], "ground": { "slider": { "angle": 0. } } },
                { "id": 5, "name": "E", "at": [0., 40.], "ground": "fixed" },
                { "id": 6, "name": "F", "at": [0., 25.] },
            ],
            "links": [
                { "id": 7, "name": "Pinion", "joints": [1, 2] },
                { "id": 8, "name": "Bar", "joints": [3, 4] },
                { "id": 9, "name": "Ring", "joints": [5, 6] },
            ],
            "gears": [
                { "id": 10, "name": "Inside", "joints": [1, 5], "links": [7, 9],
                  "teeth": [20, 60], "is_internal": true },
            ],
            "racks": [
                { "id": 11, "name": "Rack", "joint": 1, "link": 7, "bar": 8, "teeth": 20 },
            ],
        })
    }

    #[gpui::test]
    async fn test_a_solid_rack_and_a_ring_gear_move_like_the_mechanism(cx: &mut TestAppContext) {
        check_solid_parts(rack_and_ring(), 180., None, 1e-3, cx).await;
    }

    /// A sun, a planet on a carrier, and a ring gear on the ground.
    fn planetary() -> Value {
        json!({
            "version": 1,
            "has_gravity": false,
            "joints": [
                { "id": 1, "name": "A", "at": [0., 0.], "ground": "fixed",
                  "motor": { "link": 5, "speed": 60. } },
                { "id": 2, "name": "B", "at": [40., 0.] },
                { "id": 3, "name": "C", "at": [40., 10.] },
                { "id": 4, "name": "D", "at": [0., 10.] },
            ],
            "links": [
                { "id": 5, "name": "Sun", "joints": [1, 4] },
                { "id": 6, "name": "Carrier", "joints": [1, 2] },
                { "id": 7, "name": "Planet", "joints": [2, 3] },
            ],
            "gears": [
                { "id": 8, "name": "Inner", "joints": [1, 2], "links": [5, 7], "teeth": [20, 20] },
                { "id": 9, "name": "Outer", "joints": [2, 1], "links": [7, null],
                  "teeth": [20, 60], "is_internal": true },
            ],
        })
    }

    #[gpui::test]
    async fn test_solid_planets_go_around_like_the_mechanism(cx: &mut TestAppContext) {
        check_solid_parts(planetary(), 1440., None, 1e-3, cx).await;
    }

    /// A planet that rolls around a wheel on the ground.
    fn sun_on_the_ground() -> Value {
        json!({
            "version": 1,
            "has_gravity": false,
            "joints": [
                { "id": 1, "name": "A", "at": [0., 0.], "ground": "fixed",
                  "motor": { "link": 5, "speed": 60. } },
                { "id": 2, "name": "B", "at": [45., 0.] },
                { "id": 3, "name": "C", "at": [45., 8.] },
            ],
            "links": [
                { "id": 5, "name": "Carrier", "joints": [1, 2] },
                { "id": 6, "name": "Planet", "joints": [2, 3] },
            ],
            "gears": [
                { "id": 7, "name": "Gears", "joints": [1, 2], "links": [null, 6], "teeth": [30, 15] },
            ],
        })
    }

    #[gpui::test]
    async fn test_a_solid_wheel_on_the_ground_stays(cx: &mut TestAppContext) {
        check_solid_parts(sun_on_the_ground(), 360., None, 1e-3, cx).await;
    }

    #[gpui::test]
    async fn test_the_solid_parts_move_like_the_mechanism(cx: &mut TestAppContext) {
        // The rocker starts at 108.435° from a level line.
        let limits = Some(("D", [-98.435, 61.565]));
        check_solid_parts(machine(), 360., limits, 1e-3, cx).await;
    }

    async fn check_solid_parts(
        design: Value,
        turns: f64,
        limits: Option<(&str, [f64; 2])>,
        tolerance: f64,
        cx: &mut TestAppContext,
    ) {
        let is_set = |name| std::env::var_os(name).is_some();
        if !is_set("ZEE_MECHANISM") || !is_set("ZEE_SOLIDCRAFT") {
            eprintln!("skipped: needs ZEE_MECHANISM and ZEE_SOLIDCRAFT");
            return;
        }
        cx.executor().allow_parking();
        let executor = cx.executor();
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let mechanism = root.join("machine.mechanism");
        std::fs::write(&mechanism, design.to_string()).unwrap();
        let program = std::env::var_os("ZEE_MECHANISM").unwrap();
        let copies = root.join("copies");
        let simulator = Simulator::new(&MECHANISMS, program.into(), mechanism.clone(), copies);
        let connection = simulator.connect(&executor).unwrap();
        simulator.open(&connection, &mechanism).await.unwrap();
        let source = simulator.run_raw(&connection, "solid_source", json!({}));
        let source: SolidSource = serde_json::from_str(&source.await.unwrap()).unwrap();
        let [lowest, highest] = source.motor_range.unwrap();
        assert_eq!(highest - lowest, turns);
        let plan = Arc::new(plan(&source, Sizes::default()).unwrap());
        assert_eq!(plan.warnings, Vec::<String>::new());
        assert!(plan.left_out.is_empty(), "{:?}", plan.left_out);

        let file = root.join("machine.sc");
        create(plan.clone(), file.clone(), executor.clone())
            .await
            .unwrap();
        // What is there already stays as it is.
        assert!(create(plan, file.clone(), executor.clone()).await.is_err());

        let engine = SolidCraft::locate(file.clone());
        let connection = engine.connect(&executor).unwrap();
        engine.open(&connection, &file).await.unwrap();
        let list = ask(&engine, &connection, "joint.list", json!({})).await;
        let list = list["joints"].as_array().unwrap();
        if let Some((name, expected)) = limits {
            let joint = list.iter().find(|joint| joint["name"] == name).unwrap();
            for (side, expected) in expected.into_iter().enumerate() {
                let limit = joint["values"][0]["limits"][side].as_f64().unwrap();
                assert!((limit - expected).abs() < 1e-3, "{joint}");
            }
        }
        let joints = &source.design.joints;
        let turn = source.poses.len() - 1;
        for index in (0..turn).step_by(turn / 12) {
            let angle = lowest + turns * index as f64 / turn as f64;
            let drive = json!({ "joint": "A", "value": angle });
            ask(&engine, &connection, "joint.drive", drive).await;
            let hits = ask(&engine, &connection, "inspect.interference", json!({})).await;
            assert_eq!(hits["count"], 0, "at {angle}°: {hits}");
            let parts = ask(&engine, &connection, "component.list", json!({})).await;
            for link in &source.design.links {
                for (joint, expected) in joints.iter().zip(&source.poses[index]) {
                    if link.joints.contains(&joint.id) {
                        let [x, y] = moved(&parts, &link.name, joint.at);
                        let gap = (x - expected[0]).hypot(y - expected[1]);
                        let place = format!("{} of {} at {angle}°", joint.name, link.name);
                        assert!(gap < tolerance, "{place} is off by {gap} mm");
                    }
                }
            }
        }
    }
}
