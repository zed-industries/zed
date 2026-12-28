//! Runs against the patched Kelvin. Build it with `tooling/kelvin/build`;
//! `script/zee test` passes its path in `ZEE_KELVIN`. Without it these tests
//! are skipped, so that the crate can be tested on a machine without Kelvin.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use engineering_engine::{EngineSession, EngineStatus, Recovery, SaveMode, kelvin::Kelvin};
use gpui::{AppContext as _, Entity, TestAppContext};
use serde_json::json;

const BOARD: &str = r#"(kicad_pcb
	(version 20241229)
	(generator "pcbnew")
	(generator_version "9.0")
	(general (thickness 1.6))
	(paper "A4")
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
	(net 0 "")
	(segment (start 10 10) (end 20 10) (width 0.2) (layer "F.Cu") (net 0) (uuid "00000000-0000-4000-8000-000000000001"))
)
"#;

struct Design {
    folder: tempfile::TempDir,
}

impl Design {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("a.kicad_pcb"), BOARD).unwrap();
        std::fs::write(folder.path().join("a.kicad_pro"), "{}").unwrap();
        Self { folder }
    }

    fn project(&self) -> Arc<Path> {
        self.folder.path().join("a.kicad_pro").into()
    }

    fn board(&self) -> String {
        std::fs::read_to_string(self.folder.path().join("a.kicad_pcb")).unwrap()
    }
}

fn executable() -> Option<PathBuf> {
    let executable = std::env::var_os("ZEE_KELVIN").map(PathBuf::from);
    if executable.is_none() {
        eprintln!("skipped: ZEE_KELVIN is not set");
    }
    executable
}

async fn wait_for(
    session: &Entity<EngineSession>,
    cx: &mut TestAppContext,
    is_expected: impl Fn(&EngineStatus) -> bool,
) {
    for _ in 0..500 {
        cx.run_until_parked();
        if session.read_with(cx, |session, _| is_expected(session.status())) {
            return;
        }
        // The engine is a real process, so the test clock cannot stand in.
        std::thread::sleep(Duration::from_millis(20));
    }
    let status = session.read_with(cx, |session, _| session.status().clone());
    panic!("the engine stayed {status:?}");
}

async fn open(
    executable: &Path,
    project: Arc<Path>,
    cx: &mut TestAppContext,
) -> Entity<EngineSession> {
    cx.executor().allow_parking();
    let adapter = Arc::new(Kelvin::new(executable.to_path_buf()));
    let session = cx.new(|cx| EngineSession::new(adapter, project, cx));
    wait_for(&session, cx, |status| *status != EngineStatus::Starting).await;
    session.read_with(cx, |session, _| {
        assert_eq!(session.status(), &EngineStatus::Ready)
    });
    session
}

fn retitle(
    session: &Entity<EngineSession>,
    title: &str,
    cx: &mut TestAppContext,
) -> gpui::Task<anyhow::Result<serde_json::Value>> {
    let arguments = json!({ "title": title });
    session.update(cx, |session, cx| {
        session.run("board_set_page_settings", arguments, cx)
    })
}

fn save(
    session: &Entity<EngineSession>,
    cx: &mut TestAppContext,
) -> gpui::Task<anyhow::Result<engineering_engine::SaveOutcome>> {
    session.update(cx, |session, cx| session.save(SaveMode::Unfinished, cx))
}

#[gpui::test]
async fn test_never_loses_what_something_else_wrote(cx: &mut TestAppContext) {
    let Some(executable) = executable() else {
        return;
    };
    let design = Design::new();
    let session = open(&executable, design.project(), cx).await;
    let write = |title: &str| {
        let title = format!(r#"(paper "A4") (title_block (title "{title}"))"#);
        let content = BOARD.replace(r#"(paper "A4")"#, &title);
        std::fs::write(design.folder.path().join("a.kicad_pcb"), content).unwrap();
    };
    let check_disk =
        |cx: &mut TestAppContext| session.update(cx, |session, cx| session.check_disk(cx));
    let version =
        |cx: &mut TestAppContext| session.read_with(cx, |session, _| session.design_version());

    let first = version(cx);
    check_disk(cx).await.unwrap();
    assert_eq!(version(cx), first);
    write("theirs");
    check_disk(cx).await.unwrap();
    assert!(version(cx) > first);
    session.read_with(cx, |session, _| {
        assert!(session.state().changed_on_disk.is_empty())
    });

    retitle(&session, "mine", cx).await.unwrap();
    write("theirs again");
    check_disk(cx).await.unwrap();
    session.read_with(cx, |session, _| {
        assert_eq!(session.state().changed_on_disk, ["a.kicad_pcb"]);
        assert!(session.has_unsaved_changes());
    });
    assert!(save(&session, cx).await.is_err());
    assert!(design.board().contains("theirs again"));

    let edited = version(cx);
    session
        .update(cx, |session, cx| session.discard_changes(cx))
        .await
        .unwrap();
    assert!(version(cx) > edited);
    session.read_with(cx, |session, _| {
        assert!(!session.has_unsaved_changes());
        assert!(session.state().changed_on_disk.is_empty());
    });
}

#[gpui::test]
async fn test_creates_a_project_and_never_replaces_one(cx: &mut TestAppContext) {
    let Some(executable) = executable() else {
        return;
    };
    cx.executor().allow_parking();
    let folder = tempfile::tempdir().unwrap();
    let kelvin = Kelvin::new(executable.clone());
    let executor = cx.executor();
    let blinky = folder.path().join("blinky");
    let project = kelvin.create_project(&blinky, &executor).await.unwrap();
    assert_eq!(project, blinky.join("blinky.kicad_pro"));
    let board = blinky.join("blinky.kicad_pcb");
    let content = std::fs::read(&board).unwrap();
    assert!(blinky.join("blinky.kicad_sch").is_file());
    assert!(kelvin.create_project(&blinky, &executor).await.is_err());
    assert_eq!(std::fs::read(&board).unwrap(), content);

    let session = open(&executable, project.into(), cx).await;
    session.read_with(cx, |session, _| {
        let documents = &session.state().documents;
        assert_eq!(documents.len(), 2);
        assert!(documents.iter().all(|document| document.item_count == 0));
    });
}

#[gpui::test]
async fn test_edits_undoes_and_saves(cx: &mut TestAppContext) {
    let Some(executable) = executable() else {
        return;
    };
    let design = Design::new();
    let session = open(&executable, design.project(), cx).await;
    session.read_with(cx, |session, _| {
        assert!(session.commands().len() > 700);
        assert_eq!(session.state().documents[0].path, "a.kicad_pcb");
    });

    retitle(&session, "first", cx).await.unwrap();
    session.read_with(cx, |session, _| {
        assert!(session.state().documents[0].is_modified);
        assert_eq!(session.state().undo_depth, 1);
    });
    session
        .update(cx, |session, cx| session.run("undo", json!({}), cx))
        .await
        .unwrap();
    session.read_with(cx, |session, _| {
        assert_eq!(session.state().undo_depth, 0);
        assert_eq!(session.state().redo_depth, 1);
    });

    retitle(&session, "second", cx).await.unwrap();
    save(&session, cx).await.unwrap();
    assert!(design.board().contains("second"));
    session.read_with(cx, |session, _| assert!(!session.has_unsaved_changes()));
}

#[gpui::test]
async fn test_draws_the_board(cx: &mut TestAppContext) {
    let Some(executable) = executable() else {
        return;
    };
    let design = Design::new();
    let session = open(&executable, design.project(), cx).await;
    let scene = session
        .update(cx, |session, cx| {
            session.query("scene", json!({ "view": "board" }), cx)
        })
        .await
        .unwrap();
    let items = scene["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["id"] == "00000000-0000-4000-8000-000000000001")
    );
}

#[gpui::test]
async fn test_recovers_work_after_the_engine_is_killed(cx: &mut TestAppContext) {
    let Some(executable) = executable() else {
        return;
    };
    let design = Design::new();
    let session = open(&executable, design.project(), cx).await;
    retitle(&session, "left behind", cx).await.unwrap();
    // A thread writes the recovery copy, and no reply waits for it.
    let mut is_kept = false;
    for _ in 0..500 {
        let state = session
            .update(cx, |session, cx| {
                session.query("recovery_state", json!({}), cx)
            })
            .await
            .unwrap();
        if state["kept_revision"] == 1 {
            is_kept = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(is_kept, "the engine kept no recovery copy");

    let process = session.read_with(cx, |session, _| session.process_id().unwrap());
    smol::process::Command::new("kill")
        .args(["-9", &process.to_string()])
        .status()
        .await
        .unwrap();
    wait_for(&session, cx, |status| {
        matches!(status, EngineStatus::Failed(_))
    })
    .await;
    assert!(!design.board().contains("left behind"));

    session.update(cx, |session, cx| session.restart(cx));
    wait_for(&session, cx, |status| *status == EngineStatus::Ready).await;
    session.read_with(cx, |session, _| {
        assert_eq!(session.state().recoverable, ["a.kicad_pcb"])
    });
    session
        .update(cx, |session, cx| session.recover(Recovery::Restore, cx))
        .await
        .unwrap();
    session.read_with(cx, |session, _| {
        assert!(session.state().recoverable.is_empty());
        assert!(session.has_unsaved_changes());
    });
    save(&session, cx).await.unwrap();
    assert!(design.board().contains("left behind"));
}

#[gpui::test]
async fn test_names_the_pages_of_each_sheet_file(cx: &mut TestAppContext) {
    let Some(executable) = executable() else {
        return;
    };
    cx.executor().allow_parking();
    const ROOT: &str = "00000000-0000-4000-8000-00000000000a";
    let sheet = |number: u32| {
        format!(
            r#"(sheet (at {number}0 10) (size 5 5) (uuid "00000000-0000-4000-8000-00000000001{number}")
	(property "Sheetname" "part{number}" (at 10 9 0)) (property "Sheetfile" "part.kicad_sch" (at 10 16 0))
	(instances (project "a" (path "/{ROOT}" (page "{number}")))))"#
        )
    };
    let schematic = |uuid: &str, content: &str| {
        format!(
            r#"(kicad_sch (version 20250114) (generator "eeschema") (generator_version "9.0") (uuid "{uuid}") (paper "A4") (lib_symbols) {content})"#
        )
    };
    let folder = tempfile::tempdir().unwrap();
    let write = |name: &str, content: String| {
        std::fs::write(folder.path().join(name), content).unwrap();
    };
    write("a.kicad_pro", "{}".into());
    let sheets = format!(
        r#"{} {} (sheet_instances (path "/" (page "1")))"#,
        sheet(2),
        sheet(3)
    );
    write("a.kicad_sch", schematic(ROOT, &sheets));
    write(
        "part.kicad_sch",
        schematic("00000000-0000-4000-8000-00000000000b", ""),
    );

    let session = open(&executable, folder.path().join("a.kicad_pro").into(), cx).await;
    session.read_with(cx, |session, _| {
        let pages = |path: &str| {
            let document = session
                .state()
                .documents
                .iter()
                .find(|document| document.path == path);
            document.unwrap().pages.clone()
        };
        assert_eq!(pages("a.kicad_sch"), ["1"]);
        assert_eq!(pages("part.kicad_sch"), ["2", "3"]);
    });
}
