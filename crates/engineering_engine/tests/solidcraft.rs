//! Runs against the pinned SolidCraft. Get it with `tooling/solidcraft/fetch`;
//! `script/zee test` passes its path in `ZEE_SOLIDCRAFT`. Without it these
//! tests are skipped.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use engineering_engine::{
    EngineSession, EngineStatus, SaveMode,
    solidcraft::{
        MATERIAL_DEFINITION, SolidCraft, create_assembly, create_part, material_definition,
    },
};
use engineering_materials::{Library, Material, Property};
use gpui::{AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};

struct Part {
    _folder: tempfile::TempDir,
    file: PathBuf,
    session: Entity<EngineSession>,
}

impl Part {
    async fn new(cx: &mut TestAppContext) -> Option<Self> {
        let Some(executable) = std::env::var_os("ZEE_SOLIDCRAFT").map(PathBuf::from) else {
            eprintln!("skipped: ZEE_SOLIDCRAFT is not set");
            return None;
        };
        cx.executor().allow_parking();
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().canonicalize().unwrap().join("part.sc");
        let engine = SolidCraft::new(executable, file.clone());
        engine.create_design(&cx.executor()).await.unwrap();
        assert!(engine.create_design(&cx.executor()).await.is_err());
        let project: Arc<Path> = file.clone().into();
        let session = cx.new(|cx| EngineSession::new(Arc::new(engine), project, cx));
        let part = Self {
            _folder: folder,
            file,
            session,
        };
        part.wait_for(cx, |status| *status != EngineStatus::Starting);
        part.session.read_with(cx, |session, _| {
            assert_eq!(session.status(), &EngineStatus::Ready)
        });
        Some(part)
    }

    fn wait_for(&self, cx: &mut TestAppContext, is_expected: impl Fn(&EngineStatus) -> bool) {
        for _ in 0..500 {
            cx.run_until_parked();
            if self
                .session
                .read_with(cx, |session, _| is_expected(session.status()))
            {
                return;
            }
            // The engine is a real process, so the test clock cannot stand in.
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the engine did not get to the expected status");
    }

    async fn run(&self, command: &str, arguments: Value, cx: &mut TestAppContext) -> Value {
        let reply = self
            .session
            .update(cx, |session, cx| session.run(command, arguments, cx));
        reply.await.unwrap()
    }

    async fn draw_box(&self, cx: &mut TestAppContext) {
        self.run("sketch.create", json!({ "plane": "XY" }), cx)
            .await;
        let corners = json!({ "p0": [0, 0], "p1": [60, 40] });
        self.run("sketch.rectangle.two_point", corners, cx).await;
        self.run("sketch.finish", json!({}), cx).await;
        self.run("solid.extrude", json!({ "distance": 20 }), cx)
            .await;
    }

    async fn volume(&self, cx: &mut TestAppContext) -> f64 {
        let measured = self
            .session
            .update(cx, |session, cx| session.query("measure", json!({}), cx));
        let measured = measured.await.unwrap();
        measured["total"]["volume_mm3"].as_f64().unwrap()
    }
}

fn length(distance: u32) -> Value {
    json!({ "feature": "Extrude1", "set": { "extent": { "distance": distance.to_string() } } })
}

#[gpui::test]
async fn test_builds_edits_and_saves_a_part(cx: &mut TestAppContext) {
    let Some(part) = Part::new(cx).await else {
        return;
    };
    part.session.read_with(cx, |session, _| {
        let state = session.state();
        assert_eq!(state.history.as_ref().unwrap().steps, []);
        assert!(state.unavailable.contains_key("sketch.finish"));
        assert!(!session.has_unsaved_changes());
        let extrude = session
            .commands()
            .iter()
            .find(|c| c.name == "solid.extrude");
        assert_eq!(extrude.unwrap().title, "Extrude");
        assert_eq!(extrude.unwrap().group, "CREATE");
    });
    part.draw_box(cx).await;
    assert_eq!(part.volume(cx).await, 48_000.);
    part.run("timeline.edit", length(35), cx).await;
    assert_eq!(part.volume(cx).await, 84_000.);
    part.run("undo", json!({}), cx).await;
    assert_eq!(part.volume(cx).await, 48_000.);
    part.run("redo", json!({}), cx).await;

    let refused = part.session.update(cx, |session, cx| {
        session.run("solid.extrude", json!({ "distance": 0 }), cx)
    });
    assert!(refused.await.is_err());
    // A batch is one undo step, or nothing at all.
    let commands = json!({ "commands": [
        { "command": "timeline.edit", "params": length(50) },
        { "command": "solid.extrude", "params": { "distance": 0 } },
    ] });
    let refused = part
        .session
        .update(cx, |session, cx| session.run("batch", commands, cx));
    assert!(refused.await.is_err());
    assert_eq!(part.volume(cx).await, 84_000.);

    let save = |cx: &mut TestAppContext| {
        part.session
            .update(cx, |session, cx| session.save(SaveMode::Unfinished, cx))
    };
    save(cx).await.unwrap();
    part.session.read_with(cx, |session, _| {
        assert!(!session.has_unsaved_changes());
        assert_eq!(session.state().changed_on_disk, [""; 0]);
    });

    part.run("timeline.edit", length(10), cx).await;
    std::fs::write(&part.file, "someone else's").unwrap();
    assert!(save(cx).await.is_err());
    assert_eq!(std::fs::read(&part.file).unwrap(), b"someone else's");
    part.session.read_with(cx, |session, _| {
        assert_eq!(session.state().changed_on_disk, ["part.sc"])
    });
}

#[gpui::test]
async fn test_playback_and_previews_leave_the_design_as_it_is(cx: &mut TestAppContext) {
    let Some(part) = Part::new(cx).await else {
        return;
    };
    // What follows the text about the sketches is the size of the bodies.
    let size = |scene: &[u8]| {
        let (length, rest) = scene.split_at(4);
        Ok(rest.len() - u32::from_le_bytes(length.try_into()?) as usize)
    };
    let scene = part
        .session
        .update(cx, |session, cx| session.scene(Value::Null, size, cx));
    assert_eq!(scene.await.unwrap(), 0);

    part.draw_box(cx).await;
    part.run("timeline.edit", length(35), cx).await;
    part.run("undo", json!({}), cx).await;
    let state = part
        .session
        .read_with(cx, |session, _| session.state().clone());

    let scenes = part
        .session
        .update(cx, |session, cx| session.history_scenes(size, cx));
    let scenes = scenes.await.unwrap();
    assert_eq!(scenes.len(), 3);
    assert_eq!(scenes[..2], [0, 0]);
    assert!(scenes[2] > 0);

    // One preview is watched. The next loses its audience while it is under
    // way, and an edit arrives at the same time.
    let preview = |distance, cx: &mut TestAppContext| {
        part.session.update(cx, |session, cx| {
            session.preview("timeline.edit", length(distance), size, cx)
        })
    };
    assert!(preview(50, cx).await.unwrap() > 0);
    assert_eq!(part.volume(cx).await, 48_000.);
    let check = part
        .session
        .update(cx, |session, cx| session.check_disk(cx));
    check.await.unwrap();
    part.session.read_with(cx, |session, _| {
        assert_eq!(session.state().undo_depth, state.undo_depth);
        assert_eq!(session.state().redo_depth, 1);
        assert_eq!(session.state().history, state.history);
    });

    drop(preview(70, cx));
    let edit = part.run("timeline.edit", length(25), cx);
    edit.await;
    assert_eq!(part.volume(cx).await, 60_000.);

    let rolled = part
        .session
        .update(cx, |session, cx| session.roll_history(1, cx));
    rolled.await.unwrap();
    part.session.read_with(cx, |session, _| {
        assert_eq!(session.state().history.as_ref().unwrap().position, 1)
    });
}

#[gpui::test]
async fn test_planes_are_found_without_changing_the_design(cx: &mut TestAppContext) {
    let Some(part) = Part::new(cx).await else {
        return;
    };
    part.draw_box(cx).await;
    let offset = json!({ "base": "XY", "offset": 30 });
    part.run("construct.plane.offset", offset, cx).await;
    part.run("timeline.edit", length(35), cx).await;
    part.run("undo", json!({}), cx).await;
    let design = |scene: &[u8]| {
        let (length, rest) = scene.split_at(4);
        let length = u32::from_le_bytes(length.try_into()?) as usize;
        Ok(serde_json::from_slice::<Value>(&rest[..length])?)
    };
    for _ in 0..2 {
        let scene = part
            .session
            .update(cx, |session, cx| session.scene(Value::Null, design, cx));
        let scene = scene.await.unwrap();
        assert_eq!(scene["planes"][0]["name"], "Plane1");
        assert_eq!(scene["planes"][0]["plane"]["origin"][2], 30.);
        assert_eq!(scene["sketches"].as_array().unwrap().len(), 1);
    }
    // The step that was undone can still be done again.
    part.run("redo", json!({}), cx).await;
    assert_eq!(part.volume(cx).await, 84_000.);
}

#[gpui::test]
async fn test_exchanges_files_with_other_folders(cx: &mut TestAppContext) {
    let Some(part) = Part::new(cx).await else {
        return;
    };
    part.draw_box(cx).await;
    let elsewhere = tempfile::tempdir().unwrap();
    let file = elsewhere.path().join("box.step");
    let path = json!({ "path": file });
    let exported = part.session.update(cx, |session, cx| {
        session.query("file.export", path.clone(), cx)
    });
    exported.await.unwrap();
    assert!(std::fs::metadata(&file).unwrap().len() > 1000);

    part.run("file.insert_step", path, cx).await;
    assert_eq!(part.volume(cx).await, 96_000.);
    let missing = json!({ "path": elsewhere.path().join("none.step") });
    let refused = part.session.update(cx, |session, cx| {
        session.run("file.insert_step", missing, cx)
    });
    assert!(refused.await.is_err());
}

#[gpui::test]
async fn test_puts_two_files_beside_each_other(cx: &mut TestAppContext) {
    if std::env::var_os("ZEE_SOLIDCRAFT").is_none() {
        eprintln!("skipped: ZEE_SOLIDCRAFT is not set");
        return;
    }
    cx.executor().allow_parking();
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let executor = cx.executor();
    let file = |name: &str| root.join(name);
    for (name, length) in [("a.sc", 40), ("b.sc", 20)] {
        let command = json!({ "command": "solid.box", "params": {
            "length": length, "width": 10, "height": 5, "corner": [0, 0, 0],
        } });
        create_part(vec![command], false, &file(name), &executor)
            .await
            .unwrap();
    }
    let assembly = file("a-assembly.sc");
    let parts = [file("a.sc"), file("b.sc")];
    let parts = [parts[0].as_path(), parts[1].as_path()];
    create_assembly(parts, &assembly, &root, &executor)
        .await
        .unwrap();
    // It never replaces a file.
    assert!(
        create_assembly(parts, &assembly, &root, &executor)
            .await
            .is_err()
    );

    let engine = SolidCraft::locate(assembly.clone());
    let project: Arc<Path> = assembly.clone().into();
    let session = cx.new(|cx| EngineSession::new(Arc::new(engine), project, cx));
    let part = Part {
        _folder: folder,
        file: assembly,
        session,
    };
    part.wait_for(cx, |status| *status == EngineStatus::Ready);
    let measured = part
        .session
        .update(cx, |session, cx| session.query("measure", json!({}), cx));
    let measured = measured.await.unwrap();
    let mut sides: Vec<_> = measured["bodies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|body| {
            let end = |name: &str| body["bbox"][name][0].as_f64().unwrap().round();
            (end("min"), end("max"))
        })
        .collect();
    sides.sort_by(|one, other| one.0.total_cmp(&other.0));
    let gap = sides[1].0 - sides[0].1;
    assert_eq!((sides[0], gap), ((0., 40.), 10.));
}

#[gpui::test]
async fn test_joins_the_corner_of_two_bends(cx: &mut TestAppContext) {
    let Some(part) = Part::new(cx).await else {
        return;
    };
    part.run("sketch.create", json!({ "plane": "XY" }), cx)
        .await;
    let corners = json!({ "p0": [0, 0], "p1": [60, 40] });
    part.run("sketch.rectangle.two_point", corners, cx).await;
    part.run("sketch.finish", json!({}), cx).await;
    part.run("sheet.flange", json!({}), cx).await;
    let walls = json!({ "edges": [[30, 0, 2], [0, 20, 2]], "height": 15, "distance": 15 });
    part.run("sheet.flange", walls, cx).await;
    let before = part.volume(cx).await;
    // The first edge is on the outside of its bend, and the second one inside.
    let edge = |point: [f64; 3]| json!({ "body": "Body1", "edges": [point] });
    let corner = json!({
        "covering": edge([32.5, 0., 5.]),
        "covered": edge([5., 22.5, 2.5]),
        "kind": "full_overlap",
    });
    part.run("sheet.corner_join", corner, cx).await;
    assert!(part.volume(cx).await > before + 1.);
    part.run("edit.undo", json!({}), cx).await;

    let edges = part.session.update(cx, |session, cx| {
        session.query("model.edges", json!({ "body": "Body1" }), cx)
    });
    let edges = edges.await.unwrap();
    let edges = edges["edges"].as_array().unwrap();
    let of_wall = |side: &str| -> Vec<[f64; 3]> {
        let of_wall = edges.iter().filter(|edge| {
            let faces = edge["name"].as_str().unwrap().split('|');
            let mut faces = faces.filter(|face| face.starts_with("F3:")).peekable();
            faces.peek().is_some() && faces.all(|face| face.ends_with(side))
        });
        of_wall
            .map(|edge| serde_json::from_value(edge["mid"].clone()).unwrap())
            .collect()
    };
    let (covering, covered) = (of_wall(":l1"), of_wall(":l4"));
    assert!(covering.len() > 8 && covering.len() == covered.len());
    let kinds = [
        json!({ "kind": "butt", "gap": 0.2 }),
        json!({ "kind": "partial_overlap", "overlap": 1 }),
        json!({ "kind": "full_overlap" }),
    ];
    for (index, (covering, covered)) in covering.into_iter().zip(covered).enumerate() {
        let mut corner = kinds[index % kinds.len()].clone();
        corner["covering"] = edge(covering);
        corner["covered"] = edge(covered);
        part.run("sheet.corner_join", corner.clone(), cx).await;
        assert!(part.volume(cx).await > before + 1., "{corner}");
        part.run("edit.undo", json!({}), cx).await;
    }

    let shared = json!({
        "covering": edge([5., 5., 1.25]),
        "covered": edge([0., 4.27, 10.]),
        "kind": "full_overlap",
    });
    let refused = part.session.update(cx, |session, cx| {
        session.run("sheet.corner_join", shared, cx)
    });
    let refused = refused.await.unwrap_err().to_string();
    assert!(refused.contains("belongs to both bends"), "{refused}");
}

#[gpui::test]
async fn test_moves_a_body_from_one_surface_to_another(cx: &mut TestAppContext) {
    let Some(part) = Part::new(cx).await else {
        return;
    };
    for (sketch, height) in [("Sketch1", 0), ("Sketch2", 10)] {
        part.run("sketch.create", json!({ "plane": "XZ" }), cx)
            .await;
        let line = json!({ "points": [[-20, height], [20, height]] });
        part.run("sketch.line", line, cx).await;
        part.run("sketch.finish", json!({}), cx).await;
        let surface = json!({ "sketch": sketch, "curves": ["l1"], "distance": 40 });
        part.run("surface.extrude", surface, cx).await;
    }
    let size = json!({
        "length": 20, "width": 10, "height": 4, "corner": [-10, -25, 1], "operation": "new",
    });
    part.run("solid.box", size, cx).await;
    let morph = json!({ "body": "Body3", "base": "Body1", "control": "Body2" });
    part.run("surface.morph", morph, cx).await;
    let scene = part.session.update(cx, |session, cx| {
        session.query("render.scene", json!({}), cx)
    });
    let scene = scene.await.unwrap();
    let lowest_and_highest = |name: &str| {
        let mut bodies = scene["bodies"].as_array().unwrap().iter();
        let bounds = &bodies.find(|body| body["name"] == name).unwrap()["bounds"];
        ["min", "max"].map(|end| bounds[end][2].as_f64().unwrap())
    };
    let [surface, _] = lowest_and_highest("Body2");
    assert!((surface.abs() - 10.).abs() < 1e-3, "{surface}");
    let reached = lowest_and_highest("Body3");
    for (reached, above) in reached.into_iter().zip([1., 5.]) {
        assert!(
            (reached - surface - above).abs() < 0.05,
            "{reached} at {surface}"
        );
    }
}

#[gpui::test]
async fn test_designs_keep_the_properties_of_materials(cx: &mut TestAppContext) {
    let Some(part) = Part::new(cx).await else {
        return;
    };
    part.draw_box(cx).await;
    let assign = async |material: &Material, cx: &mut TestAppContext| {
        let arguments = json!({
            "bodies": ["Body1"],
            "material": material.name,
            MATERIAL_DEFINITION: material_definition(material).unwrap(),
        });
        let assigned = part.session.update(cx, |session, cx| {
            session.run("material.assign", arguments, cx)
        });
        assigned
            .await
            .map_err(|error| format!("{}: {error:#}", material.name))
    };
    let mut library = Library::supplied_only().unwrap();
    for material in library.supplied() {
        assign(material, cx).await.unwrap();
    }

    let name = library.add(Some("Aluminum 6061-T6")).unwrap();
    assign(library.find(&name).unwrap(), cx).await.unwrap();
    let steps = async |cx: &mut TestAppContext| {
        let history = part.session.update(cx, |session, cx| {
            session.query("inspect_design", json!({}), cx)
        });
        history.await.unwrap()["revision"].as_u64().unwrap()
    };
    // The same material again is only assigned, and not described anew.
    let before = steps(cx).await;
    assign(library.find(&name).unwrap(), cx).await.unwrap();
    let assigned = steps(cx).await - before;
    let edit = |material: &mut Material| material.set(Property::Conductivity, Some(150.));
    library.edit(&name, edit).unwrap();
    let before = steps(cx).await;
    assign(library.find(&name).unwrap(), cx).await.unwrap();
    assert!(steps(cx).await - before > assigned);
    let kept = part.session.update(cx, |session, cx| {
        session.query("material.inspect", json!({ "material": name }), cx)
    });
    let kept = kept.await.unwrap()["physical_card"].to_string();
    assert!(kept.contains("150.0"), "{kept}");

    let mut steel = Material::new("Steel");
    assert!(material_definition(&steel).is_err());
    steel.set(Property::Density, Some(7850.)).unwrap();
    steel.set(Property::PoissonRatio, Some(0.5)).unwrap();
    steel.set(Property::YoungModulus, Some(0.01)).unwrap();
    let refused = assign(&steel, cx).await.unwrap_err();
    assert!(refused.contains("Give yours another name"), "{refused}");
    steel.name = "Rubber".into();
    assign(&steel, cx).await.unwrap();
}
