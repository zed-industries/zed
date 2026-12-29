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
    solidcraft::{SolidCraft, create_assembly, create_part},
};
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
