#![expect(clippy::result_large_err)]
use dap::DapRegistry;
use editor::Editor;
use gpui::{
    BackgroundExecutor, Entity, Subscription, TestAppContext, VisualTestContext, WindowHandle,
};
use project::{
    FakeFs, Fs as _, Project, debugger::session::OutputToken, task_inventory::TaskContexts,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use task::{
    BuildTaskDefinition, DebugRequest, DebugScenario, LaunchRequest, SharedTaskContext,
    TaskContext, VariableName, ZedDebugConfig,
};
use text::Point;
use util::path;
use workspace::{
    MultiWorkspace, notifications::simple_message_notification::MessageNotification,
    workspace_error::ErrorSeverity,
};

use crate::NewProcessMode;
use crate::debugger_panel::DebugPanel;
use crate::new_process_modal::NewProcessModal;
use crate::tests::{active_debug_session_panel, init_test, init_test_workspace};

#[gpui::test]
async fn test_debug_session_substitutes_variables_and_relativizes_paths(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/project"),
        json!({
            "main.rs": "fn main() {}"
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    let workspace = init_test_workspace(&project, cx).await;
    let cx = &mut VisualTestContext::from_window(*workspace, cx);

    let test_variables = vec![(
        VariableName::WorktreeRoot,
        path!("/test/worktree/path").to_string(),
    )]
    .into_iter()
    .collect();

    let task_context: SharedTaskContext = TaskContext {
        cwd: None,
        task_variables: test_variables,
        project_env: Default::default(),
    }
    .into();

    let home_dir = paths::home_dir();

    let test_cases: Vec<(&'static str, &'static str)> = vec![
        // Absolute path - should not be relativized
        (
            path!("/absolute/path/to/program"),
            path!("/absolute/path/to/program"),
        ),
        // Relative path - should be prefixed with worktree root
        (
            format!(".{0}src{0}program", std::path::MAIN_SEPARATOR).leak(),
            path!("/test/worktree/path/src/program"),
        ),
        // Home directory path - should be expanded to full home directory path
        (
            format!("~{0}src{0}program", std::path::MAIN_SEPARATOR).leak(),
            home_dir
                .join("src")
                .join("program")
                .to_string_lossy()
                .to_string()
                .leak(),
        ),
        // Path with $ZED_WORKTREE_ROOT - should be substituted without double appending
        (
            format!(
                "$ZED_WORKTREE_ROOT{0}src{0}program",
                std::path::MAIN_SEPARATOR
            )
            .leak(),
            path!("/test/worktree/path/src/program"),
        ),
    ];

    let called_launch = Arc::new(AtomicBool::new(false));

    for (input_path, expected_path) in test_cases {
        let _subscription = project::debugger::test::intercept_debug_sessions(cx, {
            let called_launch = called_launch.clone();
            move |client| {
                client.on_request::<dap::requests::Launch, _>({
                    let called_launch = called_launch.clone();

                    move |_, args| {
                        let config = args.raw.as_object().unwrap();

                        assert_eq!(
                            config["program"].as_str().unwrap(),
                            expected_path,
                            "Program path was not correctly substituted for input: {}",
                            input_path
                        );

                        assert_eq!(
                            config["cwd"].as_str().unwrap(),
                            expected_path,
                            "CWD path was not correctly substituted for input: {}",
                            input_path
                        );

                        let expected_other_field = if input_path.contains("$ZED_WORKTREE_ROOT") {
                            input_path.replace("$ZED_WORKTREE_ROOT", path!("/test/worktree/path"))
                        } else {
                            input_path.to_string()
                        };

                        assert_eq!(
                            config["otherField"].as_str().unwrap(),
                            &expected_other_field,
                            "Other field was incorrectly modified for input: {}",
                            input_path
                        );

                        called_launch.store(true, Ordering::SeqCst);

                        Ok(())
                    }
                });
            }
        });

        let scenario = DebugScenario {
            adapter: "fake-adapter".into(),
            label: "test-debug-session".into(),
            build: None,
            config: json!({
                "request": "launch",
                "program": input_path,
                "cwd": input_path,
                "otherField": input_path
            }),
            tcp_connection: None,
        };

        workspace
            .update(cx, |multi, window, cx| {
                multi.workspace().update(cx, |workspace, cx| {
                    workspace.start_debug_session(
                        scenario,
                        task_context.clone(),
                        None,
                        None,
                        window,
                        cx,
                    );
                })
            })
            .unwrap();

        cx.run_until_parked();

        assert!(called_launch.load(Ordering::SeqCst));
        called_launch.store(false, Ordering::SeqCst);
    }
}

#[gpui::test]
async fn test_vscode_background_pre_launch_task_warns_and_launches(cx: &mut TestAppContext) {
    let files = vscode_pre_launch_task_files("fake-adapter", "launch", "watch");
    let (workspace, launched) = start_debug_scenario_with_build_task(files, "watch", cx).await;

    assert!(launched, "expected the adapter to receive a Launch request");
    active_debug_session_panel(workspace, cx).read_with(cx, |session, cx| {
        let running = session.running_state().read(cx);
        assert!(running.debug_terminal.read(cx).terminal.is_none());
    });
    assert_pre_launch_warning(
        workspace,
        "Skipped pre-launch task \"watch\": background tasks are not supported, starting the debugger without it.",
        cx,
    );
}

#[gpui::test]
async fn test_vscode_missing_pre_launch_task_warns_and_launches(cx: &mut TestAppContext) {
    let files = vscode_pre_launch_task_files("fake-adapter", "launch", "missing build");
    let (workspace, launched) =
        start_debug_scenario_with_build_task(files, "missing build", cx).await;

    assert!(launched, "expected the adapter to receive a Launch request");
    assert_pre_launch_warning(
        workspace,
        "Could not find pre-launch task \"missing build\", starting the debugger without it.",
        cx,
    );
}

#[gpui::test]
async fn test_vscode_pre_launch_task_ignores_other_vscode_directories(cx: &mut TestAppContext) {
    let files = json!({
        "a": {
            ".vscode": {
                "launch.json": r#"{"configurations": [{
                    "name": "Debug app", "type": "fake-adapter", "request": "launch",
                    "preLaunchTask": "build"
                }]}"#,
                "tasks.json": r#"{"tasks": [
                    {"label": "build", "type": "process", "command": "echo UNSUPPORTED_A"}
                ]}"#,
            },
        },
        "b": {
            ".vscode": {
                "tasks.json": r#"{"tasks": [
                    {"label": "build", "type": "shell", "command": "echo WRONG_B"}
                ]}"#,
            },
        },
    });
    let (workspace, launched) = start_debug_scenario_with_build_task(files, "build", cx).await;

    assert!(launched, "expected the adapter to receive a Launch request");
    active_debug_session_panel(workspace, cx).read_with(cx, |debug_session, cx| {
        let running = debug_session.running_state().read(cx);
        assert!(running.debug_terminal.read(cx).terminal.is_none());
        let session = debug_session.session(cx);
        let session = session.read(cx);
        let (output, _) = session.output(OutputToken(0));
        let output = output
            .map(|event| event.output.as_str())
            .collect::<Vec<_>>();
        assert!(!session.is_terminated(), "session terminated: {output:?}");
        assert!(
            output.iter().all(|line| !line.starts_with("error: ")),
            "session reported a fatal error: {output:?}"
        );
    });
    assert_pre_launch_warning(
        workspace,
        "Could not find pre-launch task \"build\", starting the debugger without it.",
        cx,
    );
}

#[gpui::test]
async fn test_vscode_rerun_preserves_launch_source(cx: &mut TestAppContext) {
    let launch_config = |stop_on_entry| {
        json!({
            "version": "0.2.0",
            "configurations": [{
                "name": "Debug app",
                "type": "fake-adapter",
                "request": "launch",
                "stopOnEntry": stop_on_entry,
                "preLaunchTask": "missing build"
            }]
        })
        .to_string()
    };
    let files = json!({ ".vscode": { "launch.json": launch_config(false) } });
    let StartedDebugScenario {
        fs,
        project,
        workspace,
        launches,
        launch_subscription: _subscription,
    } = start_debug_scenario_from_inventory(files, DebugScenarioCheck::PickerOpened, cx).await;

    assert_eq!(
        launches.load(Ordering::SeqCst),
        1,
        "the picker should start the original session"
    );
    let warning =
        "Could not find pre-launch task \"missing build\", starting the debugger without it.";
    assert_pre_launch_warning(workspace, warning, cx);
    let original_running = active_debug_session_panel(workspace, cx)
        .read_with(cx, |session, _| session.running_state().clone());

    fs.save(
        path!("/project/.vscode/launch.json").as_ref(),
        &launch_config(true).into(),
        Default::default(),
    )
    .await
    .expect("update stopOnEntry in launch.json");
    cx.run_until_parked();
    let updated = debug_app_scenario(&project, cx)
        .await
        .expect("scenario reloaded from launch.json");
    assert_eq!(updated.config.get("stopOnEntry"), Some(&json!(true)));

    workspace
        .update(cx, |_, window, cx| {
            original_running.update(cx, |running, cx| running.rerun_session(window, cx));
        })
        .expect("test workspace");
    cx.run_until_parked();

    let rerun = workspace
        .read_with(cx, |multi, cx| {
            let panel = multi.workspace().read(cx).panel::<DebugPanel>(cx)?;
            let newest = panel
                .read(cx)
                .sessions()
                .max_by_key(|session| session.read(cx).session_id(cx))?;
            Some(newest.read(cx).session(cx))
        })
        .expect("test workspace")
        .expect("rerun session");
    rerun.read_with(cx, |session, _| {
        let (output, _) = session.output(OutputToken(0));
        let output = output
            .map(|event| event.output.as_str())
            .collect::<Vec<_>>();
        let terminated = session.is_terminated();
        assert_eq!(
            launches.load(Ordering::SeqCst),
            2,
            "expected VS Code Launch #2; terminated: {terminated}, output: {output:?}",
        );
        assert!(!terminated, "rerun session terminated: {output:?}");
        assert!(
            output
                .iter()
                .all(|line| !line.contains("Couldn't find task template")),
            "rerun reported a fatal task error: {output:?}",
        );
    });
    assert_pre_launch_warning(workspace, warning, cx);
}

#[gpui::test]
async fn test_vscode_rerun_last_session_preserves_launch_source(cx: &mut TestAppContext) {
    assert_vscode_missing_pre_launch_task_relaunches(cx, |workspace, cx| {
        cx.dispatch_action(*workspace, crate::Rerun);
    })
    .await;
}

#[gpui::test]
async fn test_vscode_recent_picker_entry_preserves_launch_source(cx: &mut TestAppContext) {
    assert_vscode_missing_pre_launch_task_relaunches(cx, |workspace, cx| {
        cx.dispatch_action(*workspace, crate::Start);
        cx.dispatch_action(*workspace, menu::SelectFirst);
        workspace
            .read_with(cx, |multi, cx| {
                let modal = multi
                    .active_modal::<NewProcessModal>(cx)
                    .expect("the reopened debugger picker");
                assert!(modal.read(cx).debug_picker_selected_is_recent(cx));
            })
            .expect("test workspace");
        cx.dispatch_action(*workspace, menu::Confirm);
    })
    .await;
}

async fn assert_vscode_missing_pre_launch_task_relaunches(
    cx: &mut TestAppContext,
    relaunch: impl Fn(WindowHandle<MultiWorkspace>, &mut TestAppContext),
) {
    let mut files = vscode_pre_launch_task_files("fake-adapter", "launch", "missing build");
    files[".zed"] = json!({});
    let launch_config = files[".vscode"]["launch.json"]
        .as_str()
        .expect("launch.json fixture");
    let edited_launch_config = format!("{launch_config}\n");
    let StartedDebugScenario {
        fs,
        workspace,
        launches,
        launch_subscription: _subscription,
        ..
    } = start_debug_scenario_from_inventory(
        files,
        DebugScenarioCheck::BuildTask("missing build"),
        cx,
    )
    .await;
    assert_eq!(
        launches.load(Ordering::SeqCst),
        1,
        "expected the original Launch request"
    );
    let original_session = active_debug_session_panel(workspace, cx);
    let warning =
        "Could not find pre-launch task \"missing build\", starting the debugger without it.";
    assert_pre_launch_warning(workspace, warning, cx);

    relaunch(workspace, cx);
    cx.run_until_parked();

    assert_eq!(
        launches.load(Ordering::SeqCst),
        2,
        "expected a new Launch request"
    );
    let relaunched_session = active_debug_session_panel(workspace, cx);
    assert_ne!(relaunched_session.entity_id(), original_session.entity_id());
    relaunched_session.read_with(cx, |debug_session, cx| {
        let session = debug_session.session(cx);
        let session = session.read(cx);
        let (output, _) = session.output(OutputToken(0));
        let output = output
            .map(|event| event.output.as_str())
            .collect::<Vec<_>>();
        assert!(!session.is_terminated(), "session terminated: {output:?}");
        assert!(
            output.iter().all(|line| !line.starts_with("error: ")),
            "session reported a fatal error: {output:?}"
        );
    });
    assert_pre_launch_warning(workspace, warning, cx);

    fs.save(
        path!("/project/.zed/debug.json").as_ref(),
        &json!([{
            "label": "Debug app",
            "adapter": "fake-adapter",
            "request": "launch",
            "build": "missing build"
        }])
        .to_string()
        .into(),
        Default::default(),
    )
    .await
    .expect("add debug.json");
    cx.run_until_parked();
    fs.save(
        path!("/project/.vscode/launch.json").as_ref(),
        &edited_launch_config.into(),
        Default::default(),
    )
    .await
    .expect("save hidden launch.json");
    cx.run_until_parked();

    relaunch(workspace, cx);
    cx.run_until_parked();

    assert_eq!(
        launches.load(Ordering::SeqCst),
        2,
        "a missing Zed build task should stop the relaunch"
    );
    assert_ne!(
        active_debug_session_panel(workspace, cx).entity_id(),
        relaunched_session.entity_id(),
    );
    assert_debug_session_failed(
        workspace,
        "Couldn't find task template for ByName(\"missing build\")",
        cx,
    );
    workspace
        .read_with(cx, |multi, cx| {
            assert!(
                multi.workspace().read(cx).notification_ids().is_empty(),
                "a failed relaunch should not show a pre-launch warning"
            );
        })
        .expect("test workspace");
}

#[gpui::test]
async fn test_zed_missing_debug_build_task_fails_without_launching(cx: &mut TestAppContext) {
    let (workspace, launched) = start_debug_scenario_with_build_task(
        json!({
            ".zed": {
                "debug.json": json!([{
                    "label": "Debug app",
                    "adapter": "fake-adapter",
                    "request": "launch",
                    "build": "missing build"
                }]).to_string(),
            },
        }),
        "missing build",
        cx,
    )
    .await;

    assert!(!launched, "a missing Zed build task should stop the launch");
    assert_debug_session_failed(
        workspace,
        "Couldn't find task template for ByName(\"missing build\")",
        cx,
    );
}

#[gpui::test]
async fn test_vscode_missing_pre_launch_task_with_invalid_request_fails_without_warning(
    cx: &mut TestAppContext,
) {
    let files = vscode_pre_launch_task_files("node", "invalid", "missing build");
    let (workspace, launched) =
        start_debug_scenario_with_build_task(files, "missing build", cx).await;

    assert!(!launched, "an invalid configuration should stop the launch");
    assert_debug_session_failed(
        workspace,
        "Could not find pre-launch task \"missing build\". The debug adapter rejected the configuration: missing or invalid `request` field",
        cx,
    );
    workspace
        .read_with(cx, |multi, cx| {
            assert!(
                multi.workspace().read(cx).notification_ids().is_empty(),
                "a failed launch should report the error without a pre-launch warning"
            );
        })
        .expect("test workspace");
}

fn vscode_pre_launch_task_files(adapter: &str, request: &str, task_label: &str) -> Value {
    json!({
        ".vscode": {
            "tasks.json": json!({
                "version": "2.0.0",
                "tasks": [{
                    "label": "watch",
                    "type": "shell",
                    "command": "echo watching",
                    "isBackground": true
                }]
            }).to_string(),
            "launch.json": json!({
                "version": "0.2.0",
                "configurations": [{
                    "name": "Debug app",
                    "type": adapter,
                    "request": request,
                    "preLaunchTask": task_label
                }]
            }).to_string(),
        },
    })
}

async fn start_debug_scenario_with_build_task(
    files: Value,
    task_label: &str,
    cx: &mut TestAppContext,
) -> (WindowHandle<MultiWorkspace>, bool) {
    let started =
        start_debug_scenario_from_inventory(files, DebugScenarioCheck::BuildTask(task_label), cx)
            .await;
    (
        started.workspace,
        started.launches.load(Ordering::SeqCst) > 0,
    )
}

async fn debug_app_scenario(
    project: &Entity<Project>,
    cx: &mut TestAppContext,
) -> Option<DebugScenario> {
    let (worktree_id, inventory) = project.read_with(cx, |project, cx| {
        let worktree = project.visible_worktrees(cx).next().expect("test worktree");
        let inventory = project
            .task_store()
            .read(cx)
            .task_inventory()
            .expect("project task inventory");
        (worktree.read(cx).id(), inventory.clone())
    });
    let (_, scenarios) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(
                &TaskContexts {
                    active_worktree_context: Some((worktree_id, TaskContext::default())),
                    ..Default::default()
                },
                Vec::new(),
                Vec::new(),
                false,
                cx,
            )
        })
        .await;
    scenarios
        .into_iter()
        .find(|(_, scenario)| scenario.label == "Debug app")
        .map(|(_, scenario)| scenario)
}

fn intercept_debug_launch(
    cx: &mut TestAppContext,
    on_launch: impl Fn() + Clone + Send + 'static,
) -> Subscription {
    project::debugger::test::intercept_debug_sessions(cx, move |client| {
        client.on_request::<dap::requests::Launch, _>({
            let on_launch = on_launch.clone();
            move |_, _| {
                on_launch();
                Ok(())
            }
        });
    })
}

struct StartedDebugScenario {
    fs: Arc<FakeFs>,
    project: Entity<Project>,
    workspace: WindowHandle<MultiWorkspace>,
    launches: Arc<AtomicUsize>,
    launch_subscription: Subscription,
}

enum DebugScenarioCheck<'a> {
    BuildTask(&'a str),
    PickerOpened,
}

async fn start_debug_scenario_from_inventory(
    files: Value,
    check: DebugScenarioCheck<'_>,
    cx: &mut TestAppContext,
) -> StartedDebugScenario {
    init_test(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), files).await;
    let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
    let workspace = init_test_workspace(&project, cx).await;
    cx.run_until_parked();

    if let DebugScenarioCheck::BuildTask(task_label) = check {
        let scenario = debug_app_scenario(&project, cx)
            .await
            .expect("debug scenario loaded from the project");
        assert_eq!(
            scenario.build,
            Some(BuildTaskDefinition::ByName(task_label.into()))
        );
    }

    let launches = Arc::new(AtomicUsize::new(0));
    let launch_subscription = intercept_debug_launch(cx, {
        let launches = launches.clone();
        move || {
            launches.fetch_add(1, Ordering::SeqCst);
        }
    });
    workspace
        .update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                NewProcessModal::show(workspace, window, NewProcessMode::Debug, None, cx);
            });
        })
        .expect("test workspace");
    cx.run_until_parked();
    if matches!(check, DebugScenarioCheck::PickerOpened) {
        let modal = workspace
            .read_with(cx, |multi, cx| multi.active_modal::<NewProcessModal>(cx))
            .expect("test workspace");
        assert!(modal.is_some(), "the new process modal should open");
    }
    cx.simulate_input(*workspace, "debug");
    cx.dispatch_action(*workspace, menu::Confirm);

    StartedDebugScenario {
        fs,
        project,
        workspace,
        launches,
        launch_subscription,
    }
}

#[track_caller]
fn assert_pre_launch_warning(
    workspace: WindowHandle<MultiWorkspace>,
    message: &str,
    cx: &mut TestAppContext,
) {
    let warning_is_shown = |cx: &mut TestAppContext| {
        workspace
            .read_with(cx, |multi, cx| {
                multi
                    .workspace()
                    .read(cx)
                    .notification_views()
                    .into_iter()
                    .filter_map(|view| view.downcast::<MessageNotification>().ok())
                    .any(|notification| {
                        notification
                            .read(cx)
                            .copied_text()
                            .is_some_and(|text| text.as_ref() == message)
                    })
            })
            .expect("test workspace")
    };
    assert!(warning_is_shown(cx), "missing warning: {message}");

    // Notification views don't expose severity, but warnings have a distinct dismissal delay.
    let warning_duration = ErrorSeverity::Warning
        .auto_dismiss_delay()
        .expect("warnings auto-dismiss");
    let tick = Duration::from_millis(1);
    cx.executor().advance_clock(warning_duration - tick);
    assert!(warning_is_shown(cx), "warning dismissed too early");
    cx.executor().advance_clock(tick);
    assert!(!warning_is_shown(cx), "warning did not auto-dismiss");
}

#[track_caller]
fn assert_debug_session_failed(
    workspace: WindowHandle<MultiWorkspace>,
    expected_error: &str,
    cx: &mut TestAppContext,
) {
    active_debug_session_panel(workspace, cx).read_with(cx, |debug_session, cx| {
        let session = debug_session.session(cx);
        let session = session.read(cx);
        assert!(session.is_terminated());
        assert!(session.adapter_client().is_none());
        let (output, _) = session.output(OutputToken(0));
        let output = output
            .map(|event| event.output.as_str())
            .collect::<Vec<_>>();
        assert!(
            output
                .iter()
                .any(|line| line.starts_with("error: ") && line.contains(expected_error)),
            "expected session error {expected_error:?}, got {output:?}"
        );
    });
}

#[gpui::test]
async fn test_save_debug_scenario_to_file(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/project"),
        json!({
            "main.rs": "fn main() {}"
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
    let workspace = init_test_workspace(&project, cx).await;
    let cx = &mut VisualTestContext::from_window(*workspace, cx);

    workspace
        .update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                NewProcessModal::show(workspace, window, NewProcessMode::Debug, None, cx);
            });
        })
        .unwrap();

    cx.run_until_parked();

    let modal = workspace
        .update(cx, |workspace, _, cx| {
            workspace.active_modal::<NewProcessModal>(cx)
        })
        .unwrap()
        .expect("Modal should be active");

    modal.update_in(cx, |modal, window, cx| {
        modal.set_configure("/project/main", "/project", false, window, cx);
        modal.save_debug_scenario(window, cx);
    });

    cx.executor().run_until_parked();

    let editor = workspace
        .update(cx, |workspace, _window, cx| {
            workspace.active_item_as::<Editor>(cx).unwrap()
        })
        .unwrap();

    let debug_json_content = fs
        .load(path!("/project/.zed/debug.json").as_ref())
        .await
        .expect("debug.json should exist")
        .lines()
        .filter(|line| !line.starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");

    let expected_content = indoc::indoc! {r#"
        [
          {
            "adapter": "fake-adapter",
            "label": "main (fake-adapter)",
            "request": "launch",
            "program": "/project/main",
            "cwd": "/project",
            "args": [],
            "env": {}
          }
        ]"#};

    pretty_assertions::assert_eq!(expected_content, debug_json_content);

    editor.update(cx, |editor, cx| {
        assert_eq!(
            editor
                .selections
                .newest::<Point>(&editor.display_snapshot(cx))
                .head(),
            Point::new(5, 2)
        )
    });

    modal.update_in(cx, |modal, window, cx| {
        modal.set_configure("/project/other", "/project", true, window, cx);
        modal.save_debug_scenario(window, cx);
    });

    cx.executor().run_until_parked();

    let expected_content = indoc::indoc! {r#"
        [
          {
            "adapter": "fake-adapter",
            "label": "main (fake-adapter)",
            "request": "launch",
            "program": "/project/main",
            "cwd": "/project",
            "args": [],
            "env": {}
          },
          {
            "adapter": "fake-adapter",
            "label": "other (fake-adapter)",
            "request": "launch",
            "program": "/project/other",
            "cwd": "/project",
            "args": [],
            "env": {}
          }
        ]"#};

    let debug_json_content = fs
        .load(path!("/project/.zed/debug.json").as_ref())
        .await
        .expect("debug.json should exist")
        .lines()
        .filter(|line| !line.starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    pretty_assertions::assert_eq!(expected_content, debug_json_content);
}

#[gpui::test]
async fn test_debug_modal_subtitles_with_multiple_worktrees(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor.clone());

    fs.insert_tree(
        path!("/workspace1"),
        json!({
            ".zed": {
                "debug.json": r#"[
                    {
                        "adapter": "fake-adapter",
                        "label": "Debug App 1",
                        "request": "launch",
                        "program": "./app1",
                        "cwd": "."
                    },
                    {
                        "adapter": "fake-adapter",
                        "label": "Debug Tests 1",
                        "request": "launch",
                        "program": "./test1",
                        "cwd": "."
                    }
                ]"#
            },
            "main.rs": "fn main() {}"
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/workspace1").as_ref()], cx).await;

    let workspace = init_test_workspace(&project, cx).await;
    let cx = &mut VisualTestContext::from_window(*workspace, cx);

    workspace
        .update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                NewProcessModal::show(workspace, window, NewProcessMode::Debug, None, cx);
            });
        })
        .unwrap();

    cx.run_until_parked();

    let modal = workspace
        .update(cx, |workspace, _, cx| {
            workspace.active_modal::<NewProcessModal>(cx)
        })
        .unwrap()
        .expect("Modal should be active");

    cx.executor().run_until_parked();

    let subtitles = modal.update_in(cx, |modal, _, cx| {
        modal.debug_picker_candidate_subtitles(cx)
    });

    assert_eq!(
        subtitles.as_slice(),
        [path!(".zed/debug.json"), path!(".zed/debug.json")]
    );
}

#[gpui::test]
async fn test_dap_adapter_config_conversion_and_validation(cx: &mut TestAppContext) {
    init_test(cx);

    let mut expected_adapters = vec![
        "CodeLLDB",
        "Debugpy",
        "JavaScript",
        "Delve",
        "GDB",
        "fake-adapter",
    ];

    let adapter_names = cx.update(|cx| {
        let registry = DapRegistry::global(cx);
        registry.enumerate_adapters::<Vec<_>>()
    });

    let zed_config = ZedDebugConfig {
        label: "test_debug_session".into(),
        adapter: "test_adapter".into(),
        request: DebugRequest::Launch(LaunchRequest {
            program: "test_program".into(),
            cwd: None,
            args: vec![],
            env: Default::default(),
        }),
        stop_on_entry: Some(true),
    };

    for adapter_name in adapter_names {
        let adapter_str = adapter_name.to_string();
        if let Some(pos) = expected_adapters.iter().position(|&x| x == adapter_str) {
            expected_adapters.remove(pos);
        }

        let adapter = cx
            .update(|cx| {
                let registry = DapRegistry::global(cx);
                registry.adapter(adapter_name.as_ref())
            })
            .unwrap_or_else(|| panic!("Adapter {} should exist", adapter_name));

        let mut adapter_specific_config = zed_config.clone();
        adapter_specific_config.adapter = adapter_name.to_string().into();

        let debug_scenario = adapter
            .config_from_zed_format(adapter_specific_config)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "Adapter {} should successfully convert from Zed format",
                    adapter_name
                )
            });

        assert!(
            debug_scenario.config.is_object(),
            "Adapter {} should produce a JSON object for config",
            adapter_name
        );

        let request_type = adapter
            .request_kind(&debug_scenario.config)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "Adapter {} should validate the config successfully",
                    adapter_name
                )
            });

        match request_type {
            dap::StartDebuggingRequestArgumentsRequest::Launch => {}
            dap::StartDebuggingRequestArgumentsRequest::Attach => {
                panic!(
                    "Expected Launch request but got Attach for adapter {}",
                    adapter_name
                );
            }
        }
    }

    assert!(
        expected_adapters.is_empty(),
        "The following expected adapters were not found in the registry: {:?}",
        expected_adapters
    );
}
