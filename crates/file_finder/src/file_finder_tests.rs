use std::{future::IntoFuture, path::Path, time::Duration};

use super::*;
use editor::{Editor, SelectionEffects};
use gpui::{Entity, TestAppContext, VisualTestContext};
use menu::{Cancel, Confirm, SelectNext, SelectPrevious};
use pretty_assertions::{assert_eq, assert_matches};
use project::{FS_WATCH_LATENCY, RemoveOptions};
use remote::RemoteClient;
use remote_server::{HeadlessAppState, HeadlessProject};
use serde_json::json;
use settings::{SettingsStore, SplicingVec};
use util::{path, rel_path::rel_path};
use workspace::{
    AppState, CloseActiveItem, Item, MultiWorkspace, OpenOptions, OpenVisible, ToggleFileFinder,
    Workspace, invalid_item_view::InvalidItemView, open_paths,
};

#[ctor::ctor(unsafe)]
fn init_logger() {
    zlog::init_test();
}

#[test]
fn test_path_elision() {
    #[track_caller]
    fn check(path: &str, budget: usize, matches: impl IntoIterator<Item = usize>, expected: &str) {
        let mut path = path.to_owned();
        let slice = PathComponentSlice::new(&path);
        let matches = Vec::from_iter(matches);
        if let Some(range) = slice.elision_range(budget - 1, &matches) {
            path.replace_range(range, "…");
        }
        assert_eq!(path, expected);
    }

    // Simple cases, mostly to check that different path shapes are handled gracefully.
    check("p/a/b/c/d/", 6, [], "p/…/d/");
    check("p/a/b/c/d/", 1, [2, 4, 6], "p/a/b/c/d/");
    check("p/a/b/c/d/", 10, [2, 6], "p/a/…/c/d/");
    check("p/a/b/c/d/", 8, [6], "p/…/c/d/");

    check("p/a/b/c/d", 5, [], "p/…/d");
    check("p/a/b/c/d", 9, [2, 4, 6], "p/a/b/c/d");
    check("p/a/b/c/d", 9, [2, 6], "p/a/…/c/d");
    check("p/a/b/c/d", 7, [6], "p/…/c/d");

    check("/p/a/b/c/d/", 7, [], "/p/…/d/");
    check("/p/a/b/c/d/", 11, [3, 5, 7], "/p/a/b/c/d/");
    check("/p/a/b/c/d/", 11, [3, 7], "/p/a/…/c/d/");
    check("/p/a/b/c/d/", 9, [7], "/p/…/c/d/");

    // If the budget can't be met, no elision is done.
    check(
        "project/dir/child/grandchild",
        5,
        [],
        "project/dir/child/grandchild",
    );

    // The longest unmatched segment is picked for elision.
    check(
        "project/one/two/X/three/sub",
        21,
        [16],
        "project/…/X/three/sub",
    );

    // Elision stops when the budget is met, even though there are more components in the chosen segment.
    // It proceeds from the end of the unmatched segment that is closer to the midpoint of the path.
    check(
        "project/one/two/three/X/sub",
        21,
        [22],
        "project/…/three/X/sub",
    )
}

#[test]
fn test_custom_project_search_ordering_in_file_finder() {
    let mut file_finder_sorted_output = vec![
        ProjectPanelOrdMatch(PathMatch {
            score: 0.5,
            positions: Vec::new(),
            worktree_id: 0,
            path: rel_path("b0.5").into(),
            path_prefix: rel_path("").into(),
            distance_to_relative_ancestor: 0,
            is_dir: false,
        }),
        ProjectPanelOrdMatch(PathMatch {
            score: 1.0,
            positions: Vec::new(),
            worktree_id: 0,
            path: rel_path("c1.0").into(),
            path_prefix: rel_path("").into(),
            distance_to_relative_ancestor: 0,
            is_dir: false,
        }),
        ProjectPanelOrdMatch(PathMatch {
            score: 1.0,
            positions: Vec::new(),
            worktree_id: 0,
            path: rel_path("a1.0").into(),
            path_prefix: rel_path("").into(),
            distance_to_relative_ancestor: 0,
            is_dir: false,
        }),
        ProjectPanelOrdMatch(PathMatch {
            score: 0.5,
            positions: Vec::new(),
            worktree_id: 0,
            path: rel_path("a0.5").into(),
            path_prefix: rel_path("").into(),
            distance_to_relative_ancestor: 0,
            is_dir: false,
        }),
        ProjectPanelOrdMatch(PathMatch {
            score: 1.0,
            positions: Vec::new(),
            worktree_id: 0,
            path: rel_path("b1.0").into(),
            path_prefix: rel_path("").into(),
            distance_to_relative_ancestor: 0,
            is_dir: false,
        }),
    ];
    file_finder_sorted_output.sort_by(|a, b| b.cmp(a));

    assert_eq!(
        file_finder_sorted_output,
        vec![
            ProjectPanelOrdMatch(PathMatch {
                score: 1.0,
                positions: Vec::new(),
                worktree_id: 0,
                path: rel_path("a1.0").into(),
                path_prefix: rel_path("").into(),
                distance_to_relative_ancestor: 0,
                is_dir: false,
            }),
            ProjectPanelOrdMatch(PathMatch {
                score: 1.0,
                positions: Vec::new(),
                worktree_id: 0,
                path: rel_path("b1.0").into(),
                path_prefix: rel_path("").into(),
                distance_to_relative_ancestor: 0,
                is_dir: false,
            }),
            ProjectPanelOrdMatch(PathMatch {
                score: 1.0,
                positions: Vec::new(),
                worktree_id: 0,
                path: rel_path("c1.0").into(),
                path_prefix: rel_path("").into(),
                distance_to_relative_ancestor: 0,
                is_dir: false,
            }),
            ProjectPanelOrdMatch(PathMatch {
                score: 0.5,
                positions: Vec::new(),
                worktree_id: 0,
                path: rel_path("a0.5").into(),
                path_prefix: rel_path("").into(),
                distance_to_relative_ancestor: 0,
                is_dir: false,
            }),
            ProjectPanelOrdMatch(PathMatch {
                score: 0.5,
                positions: Vec::new(),
                worktree_id: 0,
                path: rel_path("b0.5").into(),
                path_prefix: rel_path("").into(),
                distance_to_relative_ancestor: 0,
                is_dir: false,
            }),
        ]
    );
}

#[gpui::test]
async fn test_matching_paths(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "banana": "",
                    "bandana": "",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    simulate_input(cx, "bna");
    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 3);
    });
    cx.dispatch_action(SelectNext);
    cx.dispatch_action(Confirm);
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(active_editor.read(cx).title(cx), "bandana");
    });

    for bandana_query in [
        "bandana",
        "./bandana",
        ".\\bandana",
        util::path!("a/bandana"),
        "b/bandana",
        "b\\bandana",
        " bandana",
        "bandana ",
        " bandana ",
        " ndan ",
        " band ",
        "a bandana",
        "bandana:",
    ] {
        picker
            .update_in(cx, |picker, window, cx| {
                picker
                    .delegate
                    .update_matches(bandana_query.to_string(), window, cx)
            })
            .await;
        picker.update(cx, |picker, _| {
            assert_eq!(
                picker.delegate.matches.len(),
                // existence of CreateNew option depends on whether path already exists
                if bandana_query == util::path!("a/bandana") {
                    1
                } else {
                    2
                },
                "Wrong number of matches for bandana query '{bandana_query}'. Matches: {:?}",
                picker.delegate.matches
            );
        });
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(Confirm);
        cx.read(|cx| {
            let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
            assert_eq!(
                active_editor.read(cx).title(cx),
                "bandana",
                "Wrong match for bandana query '{bandana_query}'"
            );
        });
    }
}

#[gpui::test]
async fn test_matching_paths_with_colon(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "foo:bar.rs": "",
                    "foo.rs": "",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, _, cx) = build_find_picker(project, cx);

    // 'foo:' matches both files
    simulate_input(cx, "foo:");
    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 3);
        assert_match_at_position(picker, 0, "foo.rs");
        assert_match_at_position(picker, 1, "foo:bar.rs");
    });

    // 'foo:b' matches one of the files
    simulate_input(cx, "b");
    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 2);
        assert_match_at_position(picker, 0, "foo:bar.rs");
    });

    cx.dispatch_action(editor::actions::Backspace);

    // 'foo:1' matches both files, specifying which row to jump to
    simulate_input(cx, "1");
    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 3);
        assert_match_at_position(picker, 0, "foo.rs");
        assert_match_at_position(picker, 1, "foo:bar.rs");
    });
}

#[gpui::test]
async fn test_unicode_paths(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "İg": " ",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    simulate_input(cx, "g");
    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 2);
        assert_match_at_position(picker, 1, "g");
    });
    cx.dispatch_action(Confirm);
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(active_editor.read(cx).title(cx), "İg");
    });
}

#[gpui::test]
async fn test_absolute_paths(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "file1.txt": "",
                    "b": {
                        "file2.txt": "",
                    },
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    let matching_abs_path = path!("/root/a/b/file2.txt").to_string();
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .update_matches(matching_abs_path, window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        assert_eq!(
            collect_search_matches(picker).search_paths_only(),
            vec![rel_path("a/b/file2.txt").into()],
            "Matching abs path should be the only match"
        )
    });
    cx.dispatch_action(SelectNext);
    cx.dispatch_action(Confirm);
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(active_editor.read(cx).title(cx), "file2.txt");
    });

    let mismatching_abs_path = path!("/root/a/b/file1.txt").to_string();
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .update_matches(mismatching_abs_path, window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        assert_eq!(
            collect_search_matches(picker).search_paths_only(),
            Vec::new(),
            "Mismatching abs path should produce no matches"
        )
    });
}

#[gpui::test]
async fn test_exact_excluded_paths(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_exclusions = Some(SplicingVec::from(vec![
                    "**/docs".to_string(),
                    "**/.DS_Store".to_string(),
                    "**/a".to_string(),
                    "**/b".to_string(),
                ]));
            });
        });
    });
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "docs": { "spec.json": "first\nsecond\nthird" },
                ".DS_Store": "metadata",
                "a": { "config.json": "excluded" },
                "config.json": "root",
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, workspace, cx) = build_find_picker(project.clone(), cx);

    for query in [
        "spec.json",
        "docs/sp",
        "docs/missing.json",
        "./b/config.json",
        ".\\b/config.json",
        "a/missing.json",
    ] {
        assert_eq!(
            search_file_paths(&picker, query, cx).await,
            vec![None],
            "query: {query}"
        );
    }
    for query in ["docs/", "a/", "b/"] {
        assert_eq!(search_file_paths(&picker, query, cx).await, Vec::new());
    }
    for (query, expected_path) in [
        (path!("/root/docs/spec.json"), path!("/root/docs/spec.json")),
        (path!("/root/.DS_Store"), path!("/root/.DS_Store")),
        ("docs/spec.json", path!("/root/docs/spec.json")),
        ("./docs/spec.json", path!("/root/docs/spec.json")),
        (".\\docs/spec.json", path!("/root/docs/spec.json")),
        ("a/config.json", path!("/root/a/config.json")),
        ("./a/config.json", path!("/root/a/config.json")),
        ("b/config.json", path!("/root/config.json")),
        ("b\\config.json", path!("/root/config.json")),
        ("docs/spec.json:2:3", path!("/root/docs/spec.json")),
    ] {
        assert_eq!(
            search_file_paths(&picker, query, cx).await,
            vec![Some(PathBuf::from(expected_path))],
            "query: {query}"
        );
    }
    cx.dispatch_action(Confirm);
    cx.read(|cx| {
        let editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(editor.read(cx).text(cx), "first\nsecond\nthird");
        let worktree = project.read(cx).visible_worktrees(cx).next().unwrap();
        assert!(
            worktree
                .read(cx)
                .entry_for_path(rel_path("docs/spec.json"))
                .is_none()
        );
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/other"),
            json!({
                "docs": { "spec.json": "other" },
            }),
        )
        .await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/other"), true, cx)
        })
        .await
        .unwrap();
    let picker = open_file_picker(&workspace, cx);
    assert_eq!(
        search_file_paths(&picker, "other/docs/spec.json", cx).await,
        vec![Some(PathBuf::from(path!("/other/docs/spec.json")))]
    );
}

#[cfg(target_os = "windows")]
#[gpui::test]
async fn test_windows_local_absolute_path_outside_project(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    bind_default_keymap(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            r"C:\",
            json!({ "project": {}, "outside": { "external.log": "first\nsecond" } }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), [Path::new(r"C:\project")], cx).await;
    let (picker, workspace, cx) = build_find_picker(project, cx);
    assert_eq!(
        search_file_paths(&picker, r"C:\outside\external.log:2:3", cx).await,
        vec![Some(PathBuf::from(r"C:\outside\external.log"))]
    );
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("a Windows local absolute path should still open");
    editor.update(cx, |editor, cx| {
        assert_eq!(editor.text(cx), "first\nsecond");
        assert_eq!(
            editor
                .selections
                .newest::<Point>(&editor.display_snapshot(cx))
                .head(),
            Point::new(1, 2)
        );
    });
}

#[gpui::test]
async fn test_remote_unix_absolute_path_outside_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| release_channel::init("0.0.0".parse().unwrap(), cx));
    server_cx.update(|cx| release_channel::init("0.0.0".parse().unwrap(), cx));
    let app_state = init_test(cx);
    bind_default_keymap(cx);
    let server_app_state = init_test(server_cx);
    let external_path = "/tmp/file-finder-external.log";
    server_app_state
        .fs
        .as_fake()
        .insert_tree(
            "/tmp",
            json!({ "file-finder-external.log": "external log\nsecond line" }),
        )
        .await;

    let (options, session, _) = RemoteClient::fake_server(cx, server_cx);
    cx.update(|cx| remote::MockConnection::set_path_style(&options, PathStyle::Unix, cx));
    server_cx.update(HeadlessProject::init);
    let _headless_project = server_cx.new(|cx| {
        HeadlessProject::new(
            HeadlessAppState {
                session,
                fs: server_app_state.fs.clone(),
                http_client: server_app_state.client.http_client(),
                managed_resources: server_app_state.managed_resources.clone(),
                languages: server_app_state.languages.clone(),
                extension_host_proxy: Arc::default(),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    let remote = RemoteClient::connect_mock(options, cx).await;
    let project = cx.update(|cx| {
        Project::init(&app_state.client, cx);
        Project::remote(
            remote,
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            false,
            cx,
        )
    });
    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        let workspace =
            cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx));
        window.focus(&workspace.read(cx).focus_handle(cx), cx);
        MultiWorkspace::new(workspace, window, cx)
    });
    let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
    let picker = open_file_picker(&workspace, cx);
    assert_eq!(
        search_file_paths(&picker, external_path, cx).await,
        vec![Some(PathBuf::from(external_path))]
    );
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("the external remote file should open in the existing workspace");
    editor.read_with(cx, |editor, cx| {
        assert_eq!(editor.text(cx), "external log\nsecond line")
    });
}

#[gpui::test]
async fn test_absolute_paths_outside_project(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    bind_default_keymap(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "project": {},
                "outside": { ".DS_Store": "metadata", "文件.txt": "first\nsecond" },
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), [path!("/root/project").as_ref()], cx).await;
    let (picker, workspace, cx) = build_find_picker(project.clone(), cx);

    for query in [path!("/root/outside/missing.txt"), path!("/root/outside")] {
        assert_eq!(search_file_paths(&picker, query, cx).await, Vec::new());
    }
    let positioned_path = format!("{}:2:3", path!("/root/outside/文件.txt"));
    for (query, expected_path) in [
        (
            path!("/root/outside/.DS_Store"),
            path!("/root/outside/.DS_Store"),
        ),
        (positioned_path.as_str(), path!("/root/outside/文件.txt")),
    ] {
        assert_eq!(
            search_file_paths(&picker, query, cx).await,
            vec![Some(PathBuf::from(expected_path))]
        );
        cx.read(|cx| assert_eq!(project.read(cx).visible_worktrees(cx).count(), 1));
    }
    cx.simulate_keystrokes("enter");
    cx.read(|cx| assert!(workspace.read(cx).active_modal::<FileFinder>(cx).is_none()));
    cx.update(|_, cx| {
        let editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        editor.update(cx, |editor, cx| {
            assert_eq!(editor.text(cx), "first\nsecond");
            assert_eq!(
                editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx))
                    .head(),
                Point::new(1, 2)
            );
        });
    });

    let picker = open_file_picker(&workspace, cx);
    assert_eq!(
        search_file_paths(&picker, "", cx).await,
        vec![Some(PathBuf::from(path!("/root/outside/文件.txt")))]
    );
    for query in [
        path!("/root/outside/.DS_Store"),
        path!("/root/outside/文件.txt"),
    ] {
        let paths = search_file_paths(&picker, query, cx).await;
        let index = paths
            .iter()
            .position(|path| path.as_deref() == Some(Path::new(query)))
            .unwrap();
        picker.update_in(cx, |picker, window, cx| {
            let (name, _) = picker.delegate.labels_for_match(
                picker.delegate.matches.get(index).unwrap(),
                window,
                cx,
            );
            assert_eq!(
                name.text(),
                Path::new(query).file_name().unwrap().to_str().unwrap()
            );
            picker.delegate.toggle_item_selected(index, window, cx);
        });
    }
    for query in [".DS_Store", "文件.txt"] {
        assert_eq!(
            search_file_paths(&picker, query, cx)
                .await
                .into_iter()
                .flatten()
                .collect::<Vec<_>>(),
            vec![
                PathBuf::from(path!("/root/outside/.DS_Store")),
                PathBuf::from(path!("/root/outside/文件.txt"))
            ]
        );
    }
    cx.dispatch_action(pane::SplitRight::default());
    cx.read(|cx| {
        let workspace = workspace.read(cx);
        assert_eq!(workspace.panes().len(), 2);
        assert_eq!(
            workspace
                .active_item_as::<Editor>(cx)
                .unwrap()
                .read(cx)
                .title(cx),
            "文件.txt"
        );
        let mut titles = workspace
            .active_pane()
            .read(cx)
            .items()
            .map(|item| item.downcast::<Editor>().unwrap().read(cx).title(cx))
            .collect::<Vec<_>>();
        titles.sort();
        assert_eq!(titles, vec![".DS_Store", "文件.txt"]);
    });

    let picker = open_file_picker(&workspace, cx);
    search_file_paths(&picker, ".DS_Store", cx).await;
    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.toggle_item_selected(0, window, cx);
    });
    assert_eq!(
        search_file_paths(&picker, path!("/root/outside/.DS_Store"), cx).await,
        vec![Some(PathBuf::from(path!("/root/outside/.DS_Store")))]
    );
}

#[gpui::test]
async fn test_binary_absolute_path_history(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    bind_default_keymap(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "main.rs": "fn main() {}",
                    "binary.dat": "\0".repeat(1024),
                },
                "outside": { ".DS_Store": "\0".repeat(1024) },
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), [path!("/root/project").as_ref()], cx).await;
    let (picker, workspace, cx) = build_find_picker(project.clone(), cx);
    let project_file = path!("/root/project/main.rs");
    assert_eq!(
        search_file_paths(&picker, "main.rs", cx).await,
        vec![Some(PathBuf::from(project_file))]
    );
    cx.simulate_keystrokes("enter");
    drop(picker);
    let picker = open_file_picker(&workspace, cx);
    let absolute_path = path!("/root/outside/.DS_Store");
    let query = format!("{absolute_path}\n");
    assert_eq!(
        search_file_paths(&picker, &query, cx).await,
        vec![Some(PathBuf::from(absolute_path))]
    );
    cx.simulate_keystrokes("enter");
    cx.condition(&workspace, |workspace, cx| {
        workspace.active_modal::<FileFinder>(cx).is_none()
    })
    .await;
    drop(picker);
    let (item, external_worktree_id) = cx.read(|cx| {
        let workspace = workspace.read(cx);
        let item = workspace.active_item_as::<InvalidItemView>(cx).unwrap();
        assert_eq!(
            item.read(cx).error.as_ref(),
            "Binary files are not supported"
        );
        (
            item.downgrade(),
            item.read(cx).active_project_path(cx).unwrap().worktree_id,
        )
    });
    let picker = open_file_picker(&workspace, cx);
    assert_eq!(
        search_file_paths(&picker, "", cx).await,
        vec![
            Some(PathBuf::from(absolute_path)),
            Some(PathBuf::from(project_file)),
        ]
    );
    assert_eq!(
        search_file_paths(&picker, "main.rs", cx).await,
        vec![Some(PathBuf::from(project_file))]
    );
    cx.simulate_keystrokes("escape");
    drop(picker);
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.activate_item(0, true, true, window, cx);
            });
            workspace.clear_navigation_history(window, cx);
            workspace.active_pane().update(cx, |pane, cx| {
                pane.close_item_by_id(item.entity_id(), pane::SaveIntent::Close, window, cx)
            })
        })
        .await
        .unwrap();
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(item.upgrade().is_none());
        assert!(
            project
                .read(cx)
                .worktree_for_id(external_worktree_id, cx)
                .is_none()
        );
    });
    let picker = open_file_picker(&workspace, cx);
    assert_eq!(
        search_file_paths(&picker, "", cx).await,
        vec![
            Some(PathBuf::from(project_file)),
            Some(PathBuf::from(absolute_path)),
        ]
    );
    picker.update_in(cx, |picker, window, cx| {
        picker.set_selected_index(1, None, false, window, cx);
    });
    cx.dispatch_action(pane::SplitRight::default());
    cx.run_until_parked();
    cx.read(|cx| {
        let workspace = workspace.read(cx);
        assert_eq!(workspace.panes().len(), 2);
        let reopened = workspace.active_item_as::<InvalidItemView>(cx).unwrap();
        assert_ne!(reopened.entity_id(), item.entity_id());
        assert_eq!(
            reopened.read(cx).error.as_ref(),
            "Binary files are not supported"
        );
    });
    drop(picker);
    let picker = open_file_picker(&workspace, cx);
    let deleted_path = path!("/root/project/binary.dat");
    assert_eq!(
        search_file_paths(&picker, deleted_path, cx).await,
        vec![Some(PathBuf::from(deleted_path))]
    );
    cx.simulate_keystrokes("enter");
    drop(picker);
    app_state
        .fs
        .remove_file(Path::new(deleted_path), RemoveOptions::default())
        .await
        .unwrap();
    advance_worktree_update_refresh(cx);
    cx.dispatch_action(CloseActiveItem::default());
    cx.read(|cx| {
        let mut history = workspace
            .read(cx)
            .recent_navigation_history(None, cx)
            .into_iter()
            .map(|(path, absolute_path)| {
                absolute_path.or_else(|| project.read(cx).absolute_path(&path, cx))
            })
            .collect::<Vec<_>>();
        history.sort();
        assert_eq!(
            history,
            vec![
                Some(PathBuf::from(absolute_path)),
                Some(PathBuf::from(project_file)),
            ]
        );
    });
}

#[gpui::test]
async fn test_complex_path(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "其他": {
                    "S数据表格": {
                        "task.xlsx": "some content",
                    },
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    simulate_input(cx, "t");
    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 2);
        assert_eq!(
            collect_search_matches(picker).search_paths_only(),
            vec![rel_path("其他/S数据表格/task.xlsx").into()],
        )
    });
    cx.dispatch_action(Confirm);
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(active_editor.read(cx).title(cx), "task.xlsx");
    });
}

#[gpui::test]
async fn test_tail_proximity_bonus_prefers_later_match(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "zzz": { "zed": { "Cargo.toml": "" } },
                "zed": { "zzz": { "Cargo.toml": "" } },
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, _, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .update_matches("zed cargo".to_string(), window, cx)
        })
        .await;

    picker.update(cx, |picker, _| {
        assert_eq!(
            collect_search_matches(picker).search_paths_only(),
            vec![
                rel_path("zzz/zed/Cargo.toml").into(),
                rel_path("zed/zzz/Cargo.toml").into(),
            ],
        );
    });
}

#[gpui::test]
async fn test_row_column_numbers_query_inside_file(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    let first_file_name = "first.rs";
    let first_file_contents = "// First Rust file";
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    first_file_name: first_file_contents,
                    "second.rs": "// Second Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    let file_query = &first_file_name[..3];
    let file_row = 1;
    let file_column = 3;
    assert!(file_column <= first_file_contents.len());
    let query_inside_file = format!("{file_query}:{file_row}:{file_column}");
    picker
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(query_inside_file.to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        // The CreateNew fallback is now keyed on the parsed path (without the
        // `:row:column` suffix), so its file_name matches `file_query`.
        assert_match_at_position(finder, 1, file_query);
        let finder = &finder.delegate;
        assert_eq!(finder.matches.len(), 2);
        let latest_search_query = finder
            .latest_search_query
            .as_ref()
            .expect("Finder should have a query after the update_matches call");
        assert_eq!(latest_search_query.raw_query, query_inside_file);
        assert_eq!(latest_search_query.file_query_end, Some(file_query.len()));
        assert_eq!(latest_search_query.path_position.row, Some(file_row));
        assert_eq!(
            latest_search_query.path_position.column,
            Some(file_column as u32)
        );
    });

    cx.dispatch_action(Confirm);

    let editor = cx.update(|_, cx| workspace.read(cx).active_item_as::<Editor>(cx).unwrap());
    cx.executor().advance_clock(Duration::from_secs(2));

    editor.update(cx, |editor, cx| {
            let all_selections = editor.selections.all_adjusted(&editor.display_snapshot(cx));
            assert_eq!(
                all_selections.len(),
                1,
                "Expected to have 1 selection (caret) after file finder confirm, but got: {all_selections:?}"
            );
            let caret_selection = all_selections.into_iter().next().unwrap();
            assert_eq!(caret_selection.start, caret_selection.end,
                "Caret selection should have its start and end at the same position");
            assert_eq!(file_row, caret_selection.start.row + 1,
                "Query inside file should get caret with the same focus row");
            assert_eq!(file_column, caret_selection.start.column as usize + 1,
                "Query inside file should get caret with the same focus column");
        });
}

#[gpui::test]
async fn test_row_column_numbers_query_inside_unicode_file(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    let first_file_name = "first.rs";
    let first_file_contents = "aéøbcdef";
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    first_file_name: first_file_contents,
                    "second.rs": "// Second Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    let file_query = &first_file_name[..3];
    let file_row = 1;
    let file_column = 5;
    let query_inside_file = format!("{file_query}:{file_row}:{file_column}");
    picker
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(query_inside_file.to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        // The CreateNew fallback is now keyed on the parsed path (without the
        // `:row:column` suffix), so its file_name matches `file_query`.
        assert_match_at_position(finder, 1, file_query);
        let finder = &finder.delegate;
        assert_eq!(finder.matches.len(), 2);
        let latest_search_query = finder
            .latest_search_query
            .as_ref()
            .expect("Finder should have a query after the update_matches call");
        assert_eq!(latest_search_query.raw_query, query_inside_file);
        assert_eq!(latest_search_query.file_query_end, Some(file_query.len()));
        assert_eq!(latest_search_query.path_position.row, Some(file_row));
        assert_eq!(latest_search_query.path_position.column, Some(file_column));
    });

    cx.dispatch_action(Confirm);

    let editor = cx.update(|_, cx| workspace.read(cx).active_item_as::<Editor>(cx).unwrap());
    cx.executor().advance_clock(Duration::from_secs(2));

    let expected_column = first_file_contents
        .chars()
        .take(file_column as usize - 1)
        .map(|character| character.len_utf8())
        .sum::<usize>();

    editor.update(cx, |editor, cx| {
        let all_selections = editor.selections.all_adjusted(&editor.display_snapshot(cx));
        assert_eq!(
            all_selections.len(),
            1,
            "Expected to have 1 selection (caret) after file finder confirm, but got: {all_selections:?}"
        );
        let caret_selection = all_selections.into_iter().next().unwrap();
        assert_eq!(
            caret_selection.start, caret_selection.end,
            "Caret selection should have its start and end at the same position"
        );
        assert_eq!(
            file_row,
            caret_selection.start.row + 1,
            "Query inside file should get caret with the same focus row"
        );
        assert_eq!(
            expected_column,
            caret_selection.start.column as usize,
            "Query inside file should map user-visible columns to byte offsets for Unicode text"
        );
    });
}

#[gpui::test]
async fn test_row_column_numbers_query_outside_file(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    let first_file_name = "first.rs";
    let first_file_contents = "// First Rust file";
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    first_file_name: first_file_contents,
                    "second.rs": "// Second Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    let file_query = &first_file_name[..3];
    let file_row = 200;
    let file_column = 300;
    assert!(file_column > first_file_contents.len());
    let query_outside_file = format!("{file_query}:{file_row}:{file_column}");
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .update_matches(query_outside_file.to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        // The CreateNew fallback is now keyed on the parsed path (without the
        // `:row:column` suffix), so its file_name matches `file_query`.
        assert_match_at_position(finder, 1, file_query);
        let delegate = &finder.delegate;
        assert_eq!(delegate.matches.len(), 2);
        let latest_search_query = delegate
            .latest_search_query
            .as_ref()
            .expect("Finder should have a query after the update_matches call");
        assert_eq!(latest_search_query.raw_query, query_outside_file);
        assert_eq!(latest_search_query.file_query_end, Some(file_query.len()));
        assert_eq!(latest_search_query.path_position.row, Some(file_row));
        assert_eq!(
            latest_search_query.path_position.column,
            Some(file_column as u32)
        );
    });

    cx.dispatch_action(Confirm);

    let editor = cx.update(|_, cx| workspace.read(cx).active_item_as::<Editor>(cx).unwrap());
    cx.executor().advance_clock(Duration::from_secs(2));

    editor.update(cx, |editor, cx| {
            let all_selections = editor.selections.all_adjusted(&editor.display_snapshot(cx));
            assert_eq!(
                all_selections.len(),
                1,
                "Expected to have 1 selection (caret) after file finder confirm, but got: {all_selections:?}"
            );
            let caret_selection = all_selections.into_iter().next().unwrap();
            assert_eq!(caret_selection.start, caret_selection.end,
                "Caret selection should have its start and end at the same position");
            assert_eq!(0, caret_selection.start.row,
                "Excessive rows (as in query outside file borders) should get trimmed to last file row");
            assert_eq!(first_file_contents.len(), caret_selection.start.column as usize,
                "Excessive columns (as in query outside file borders) should get trimmed to selected row's last column");
        });
}

#[test]
fn test_line_range_query_parsing() {
    let query = parse_file_search_query("fs/smb/server/connection.c:428-440");

    assert_eq!(query.raw_query, "fs/smb/server/connection.c:428-440");
    assert_eq!(
        query.file_query_end,
        Some("fs/smb/server/connection.c".len())
    );
    assert_eq!(query.path_query(), "fs/smb/server/connection.c");
    assert_eq!(query.path_position.row, Some(428));
    assert_eq!(query.path_position.column, None);
    assert_eq!(query.line_range, Some(428..=440));
}

#[test]
fn test_parse_search_query() {
    // Test trailing colon stripping.
    let query = parse_file_search_query("content.rs:2:");
    assert_eq!(query.raw_query, "content.rs:2");
    assert_eq!(query.path_query(), "content.rs");
    assert_eq!(query.path_position.row, Some(2));
    assert_eq!(query.path_position.column, None);
    assert_eq!(query.line_range, None);

    // Test multiple trailing colons are also stripped.
    let query = parse_file_search_query("content.rs:2:::");
    assert_eq!(query.raw_query, "content.rs:2");
    assert_eq!(query.path_query(), "content.rs");
    assert_eq!(query.path_position.row, Some(2));
    assert_eq!(query.path_position.column, None);
    assert_eq!(query.line_range, None);

    // Test trailing colon after an incomplete range is stripped.
    let query = parse_file_search_query("content.rs:2-:");
    assert_eq!(query.raw_query, "content.rs:2-");
    assert_eq!(query.path_query(), "content.rs");
    assert_eq!(query.path_position.row, Some(2));
    assert_eq!(query.path_position.column, None);
    assert_eq!(query.line_range, None);

    // Test trailing colon after a complete range is stripped, range is preserved.
    let query = parse_file_search_query("content.rs:2-4:");
    assert_eq!(query.raw_query, "content.rs:2-4");
    assert_eq!(query.path_query(), "content.rs");
    assert_eq!(query.path_position.row, Some(2));
    assert_eq!(query.path_position.column, None);
    assert_eq!(query.line_range, Some(2..=4));

    // Test multiple trailing colons after a complete range are all stripped.
    let query = parse_file_search_query("content.rs:2-4:::");
    assert_eq!(query.raw_query, "content.rs:2-4");
    assert_eq!(query.path_query(), "content.rs");
    assert_eq!(query.path_position.row, Some(2));
    assert_eq!(query.path_position.column, None);
    assert_eq!(query.line_range, Some(2..=4));

    // Test invalid end should fall back to using the start as a single row.
    let query = parse_file_search_query("content.rs:5-x");
    assert_eq!(query.raw_query, "content.rs:5-x");
    assert_eq!(query.path_query(), "content.rs");
    assert_eq!(query.path_position.row, Some(5));
    assert_eq!(query.path_position.column, None);
    assert_eq!(query.line_range, None);

    // Test reversed range (end < start) should fall back to using the start as a single row.
    let query = parse_file_search_query("content.rs:10-5");
    assert_eq!(query.raw_query, "content.rs:10-5");
    assert_eq!(query.path_query(), "content.rs");
    assert_eq!(query.path_position.row, Some(10));
    assert_eq!(query.path_position.column, None);
    assert_eq!(query.line_range, None);
}

#[gpui::test]
async fn test_line_range_query_selects_lines(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    let first_file_contents = "line 1\nline 2\nline 3\nline 4\nline 5";
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": first_file_contents,
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    let query = "test/first.rs:2-4";
    picker
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(query.to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 1);
        assert_match_at_position(finder, 0, "first.rs");

        let latest_search_query = finder
            .delegate
            .latest_search_query
            .as_ref()
            .expect("Finder should have a query after the update_matches call");
        assert_eq!(latest_search_query.raw_query, query);
        assert_eq!(
            latest_search_query.file_query_end,
            Some("test/first.rs".len())
        );
        assert_eq!(latest_search_query.path_position.row, Some(2));
        assert_eq!(latest_search_query.path_position.column, None);
        assert_eq!(latest_search_query.line_range, Some(2..=4));
    });

    cx.dispatch_action(Confirm);

    let editor = cx.update(|_, cx| workspace.read(cx).active_item_as::<Editor>(cx).unwrap());
    cx.executor().advance_clock(Duration::from_secs(2));

    editor.update(cx, |editor, cx| {
        let all_selections = editor.selections.all_adjusted(&editor.display_snapshot(cx));
        assert_eq!(
            all_selections.len(),
            1,
            "Expected to have 1 selection after file finder confirm, but got: {all_selections:?}"
        );
        let selection = all_selections.into_iter().next().unwrap();
        assert_eq!(selection.start.row, 1);
        assert_eq!(selection.start.column, 0);
        assert_eq!(selection.end.row, 4);
        assert_eq!(selection.end.column, 0);
    });
}

#[gpui::test]
async fn test_line_range_query_outside_file_clamps_to_eof(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    let first_file_contents = "line 1\nline 2";
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": first_file_contents,
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    let query = "test/first.rs:200-300";
    picker
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(query.to_string(), window, cx)
        })
        .await;

    cx.dispatch_action(Confirm);

    let editor = cx.update(|_, cx| workspace.read(cx).active_item_as::<Editor>(cx).unwrap());
    cx.executor().advance_clock(Duration::from_secs(2));

    editor.update(cx, |editor, cx| {
        let all_selections = editor.selections.all_adjusted(&editor.display_snapshot(cx));
        assert_eq!(
            all_selections.len(),
            1,
            "Expected to have 1 selection after file finder confirm, but got: {all_selections:?}"
        );
        let selection = all_selections.into_iter().next().unwrap();
        assert_eq!(selection.start, selection.end);
        assert_eq!(selection.start.row, 1);
        assert_eq!(selection.start.column, "line 2".len() as u32);
    });
}

// Regression test for https://github.com/zed-industries/zed/issues/55551.
//
// Typing `path:line` for an already-open file must keep the file selected
// rather than offering to create one or skipping past it to a fuzzy neighbor.
#[gpui::test]
async fn test_path_with_position_when_target_file_is_open(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "default.json": "line 1\nline 2\nline 3\n",
                "seed.default.json": "",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (_, workspace, cx) = build_find_picker(project, cx);
    open_queried_buffer("default", 2, "default.json", &workspace, cx).await;

    // Type the query character by character. Appending `:3` keeps
    // `path_query()` the same, so the previously-buggy code preserved the
    // skipped-to selection (`seed.default.json`) instead of re-evaluating.
    let picker = open_file_picker(&workspace, cx);
    cx.simulate_input("default.json:3");
    picker.update(cx, |finder, _| {
        assert!(
            finder
                .delegate
                .matches
                .matches
                .iter()
                .all(|m| !matches!(m, Match::CreateNew(_))),
            "`Create file:` row should not be offered for an existing file"
        );
        assert_match_selection(finder, 0, "default.json");
    });
}

#[gpui::test]
async fn test_matching_cancellation(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/dir",
            json!({
                "hello": "",
                "goodbye": "",
                "halogen-light": "",
                "happiness": "",
                "height": "",
                "hi": "",
                "hiccup": "",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), ["/dir".as_ref()], cx).await;

    let (picker, _, cx) = build_find_picker(project, cx);

    let query = test_path_position("hi");
    picker
        .update_in(cx, |picker, window, cx| {
            picker.delegate.spawn_search(query.clone(), window, cx)
        })
        .await;

    picker.update(cx, |picker, _cx| {
        // CreateNew option not shown in this case since file already exists
        assert_eq!(picker.delegate.matches.len(), 5);
    });

    picker.update_in(cx, |picker, window, cx| {
        let matches = collect_search_matches(picker).search_matches_only();
        let delegate = &mut picker.delegate;

        // Simulate a search being cancelled after the time limit,
        // returning only a subset of the matches that would have been found.
        drop(delegate.spawn_search(query.clone(), window, cx));
        delegate.set_search_matches(
            delegate.latest_search_id,
            true, // did-cancel
            query.clone(),
            vec![
                ProjectPanelOrdMatch(matches[1].clone()),
                ProjectPanelOrdMatch(matches[3].clone()),
            ],
            cx,
        );

        // Simulate another cancellation.
        drop(delegate.spawn_search(query.clone(), window, cx));
        delegate.set_search_matches(
            delegate.latest_search_id,
            true, // did-cancel
            query.clone(),
            vec![
                ProjectPanelOrdMatch(matches[0].clone()),
                ProjectPanelOrdMatch(matches[2].clone()),
                ProjectPanelOrdMatch(matches[3].clone()),
            ],
            cx,
        );

        assert_eq!(
            collect_search_matches(picker)
                .search_matches_only()
                .as_slice(),
            &matches[0..4]
        );
    });
}

#[gpui::test]
async fn test_ignored_root_with_file_inclusions(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_inclusions = Some(SplicingVec::from(vec![
                    "**/height_1".to_string(),
                    "height_demo/**/hi_bonjour".to_string(),
                ]));
            });
        })
    });
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/ancestor",
            json!({
                ".gitignore": "ignored-root",
                "ignored-root": {
                    "happiness": "",
                    "height": "",
                    "hi": "",
                    "hiccup": "",
                },
                "tracked-root": {
                    ".gitignore": "height*",
                    "happiness": "",
                    "height": "",
                    "heights": {
                        "height_1": "",
                        "height_2": "",
                    },
                    "height_demo": {
                        "test_1": {
                            "hi_bonjour": "hi_bonjour",
                            "hi": "hello",
                        },
                        "hihi": "bye",
                        "test_2": {
                            "hoi": "nl"
                        }
                    },
                    "height_include": {
                        "height_1_include": "",
                        "height_2_include": "",
                    },
                    "hi": "",
                    "hiccup": "",
                },
            }),
        )
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [
            Path::new(path!("/ancestor/tracked-root")),
            Path::new(path!("/ancestor/ignored-root")),
        ],
        cx,
    )
    .await;
    let (picker, _workspace, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("hi"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(
            matches.search,
            vec![
                rel_path("ignored-root/hi").into(),
                rel_path("tracked-root/hi").into(),
                rel_path("ignored-root/hiccup").into(),
                rel_path("tracked-root/hiccup").into(),
                rel_path("tracked-root/height_demo/test_1/hi_bonjour").into(),
                rel_path("ignored-root/height").into(),
                rel_path("tracked-root/heights/height_1").into(),
                rel_path("ignored-root/happiness").into(),
                rel_path("tracked-root/happiness").into(),
            ],
            "All ignored files that were indexed are found for default ignored mode"
        );
    });
}

#[gpui::test]
async fn test_ignored_root_with_file_inclusions_repro(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_inclusions =
                    Some(SplicingVec::from(vec!["**/.env".to_string()]));
            });
        })
    });
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                ".gitignore": "node_modules",
                "node_modules": {
                    "package.json": "// package.json",
                    ".env": "BAR=FOO"
                },
                ".env": "FOO=BAR"
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [Path::new(path!("/src"))], cx).await;
    let (picker, _workspace, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("json"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(
            matches.search,
            vec![],
            "All ignored files that were indexed are found for default ignored mode"
        );
    });
}

#[gpui::test]
async fn test_toggle_action_include_ignored_param(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let cases = [
        (None, Some(true), Some(true)),
        (None, Some(false), Some(false)),
        (None, None, None),
        (Some(true), Some(false), Some(false)),
        (Some(false), Some(true), Some(true)),
        (Some(true), None, Some(true)),
    ];
    for (setting, action_param, expected) in cases {
        cx.update(|_, cx| {
            let settings = *FileFinderSettings::get_global(cx);
            FileFinderSettings::override_global(
                FileFinderSettings {
                    include_ignored: setting,
                    ..settings
                },
                cx,
            );
        });
        cx.dispatch_action(ToggleFileFinder {
            separate_history: false,
            include_ignored: action_param,
        });
        let picker = active_file_picker(&workspace, cx);
        picker.update(cx, |picker, _| {
            assert_eq!(
                picker.delegate.include_ignored, expected,
                "setting: {setting:?}, action param: {action_param:?}"
            );
        });
        cx.dispatch_action(menu::Cancel);
    }
}

#[gpui::test]
async fn test_file_finder_exclusions(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_finder_exclusions =
                    Some(SplicingVec::from(vec!["deps".to_string()]));
            });
        });
    });
    let files = |prefix: &str| {
        (0..10)
            .map(|index| (format!("{prefix}_{index}.rs"), json!("")))
            .collect::<serde_json::Map<_, _>>()
    };
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "deps": files("dependency"),
                "src": files("source"),
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, _workspace, cx) = build_find_picker(project, cx);

    let source_matches = (0..10)
        .map(|index| format!("root/src/source_{index}.rs"))
        .collect::<Vec<_>>();
    let all_matches = (0..10)
        .map(|index| format!("root/deps/dependency_{index}.rs"))
        .chain(source_matches.iter().cloned())
        .collect::<Vec<_>>();
    let assert_matches = |picker: &Entity<Picker<FileFinderDelegate>>,
                          expected_matches: &[String],
                          cx: &mut VisualTestContext| {
        picker.update(cx, |picker, _| {
            let mut matches = collect_search_matches(picker)
                .search
                .into_iter()
                .map(|path| path.as_unix_str().to_string())
                .collect::<Vec<_>>();
            matches.sort();
            assert_eq!(matches, expected_matches);
        });
    };

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("rs"), window, cx)
        })
        .await;
    assert_matches(&picker, &source_matches, cx);

    cx.dispatch_action(ToggleIncludeIgnored);
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("rs"), window, cx)
        })
        .await;
    assert_matches(&picker, &all_matches, cx);
}

#[gpui::test]
async fn test_file_finder_exclusions_in_ignored_root(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_finder_exclusions =
                    Some(SplicingVec::from(vec!["dependency.rs".to_string()]));
            });
        });
    });
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/ancestor"),
            json!({
                ".gitignore": "ignored-root",
                "ignored-root": {
                    "dependency.rs": "",
                    "source.rs": "",
                },
            }),
        )
        .await;
    let project = Project::test(
        app_state.fs.clone(),
        [Path::new(path!("/ancestor/ignored-root"))],
        cx,
    )
    .await;
    let (picker, _workspace, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("rs"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        assert_eq!(
            collect_search_matches(picker).search,
            vec![rel_path("ignored-root/source.rs").into()],
            "Exclusions still apply when ignored files are only included because the root is ignored"
        );
    });
}

#[gpui::test]
async fn test_ignored_root(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/ancestor",
            json!({
                ".gitignore": "ignored-root",
                "ignored-root": {
                    "happiness": "",
                    "height": "",
                    "hi": "",
                    "hiccup": "",
                },
                "tracked-root": {
                    ".gitignore": "height*",
                    "happiness": "",
                    "height": "",
                    "heights": {
                        "height_1": "",
                        "height_2": "",
                    },
                    "hi": "",
                    "hiccup": "",
                },
            }),
        )
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [
            Path::new(path!("/ancestor/tracked-root")),
            Path::new(path!("/ancestor/ignored-root")),
        ],
        cx,
    )
    .await;
    let (picker, workspace, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("hi"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(
            matches.search,
            vec![
                rel_path("ignored-root/hi").into(),
                rel_path("tracked-root/hi").into(),
                rel_path("ignored-root/hiccup").into(),
                rel_path("tracked-root/hiccup").into(),
                rel_path("ignored-root/height").into(),
                rel_path("ignored-root/happiness").into(),
                rel_path("tracked-root/happiness").into(),
            ],
            "All ignored files that were indexed are found for default ignored mode"
        );
    });
    cx.dispatch_action(ToggleIncludeIgnored);
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("hi"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(
            matches.search,
            vec![
                rel_path("ignored-root/hi").into(),
                rel_path("tracked-root/hi").into(),
                rel_path("ignored-root/hiccup").into(),
                rel_path("tracked-root/hiccup").into(),
                rel_path("ignored-root/height").into(),
                rel_path("tracked-root/height").into(),
                rel_path("ignored-root/happiness").into(),
                rel_path("tracked-root/happiness").into(),
            ],
            "All ignored files should be found, for the toggled on ignored mode"
        );
    });

    picker
        .update_in(cx, |picker, window, cx| {
            picker.delegate.include_ignored = Some(false);
            picker
                .delegate
                .spawn_search(test_path_position("hi"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(
            matches.search,
            vec![
                rel_path("tracked-root/hi").into(),
                rel_path("tracked-root/hiccup").into(),
                rel_path("tracked-root/happiness").into(),
            ],
            "Only non-ignored files should be found for the turned off ignored mode"
        );
    });

    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/ancestor/tracked-root/heights/height_1")),
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..OpenOptions::default()
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.close_active_item(&CloseActiveItem::default(), window, cx)
            })
        })
        .await
        .unwrap();
    cx.run_until_parked();

    picker
        .update_in(cx, |picker, window, cx| {
            picker.delegate.include_ignored = None;
            picker
                .delegate
                .spawn_search(test_path_position("hi"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(
            matches.search,
            vec![
                rel_path("ignored-root/hi").into(),
                rel_path("tracked-root/hi").into(),
                rel_path("ignored-root/hiccup").into(),
                rel_path("tracked-root/hiccup").into(),
                rel_path("ignored-root/height").into(),
                rel_path("ignored-root/happiness").into(),
                rel_path("tracked-root/happiness").into(),
            ],
            "Only for the worktree with the ignored root, all indexed ignored files are found in the auto ignored mode"
        );
    });

    picker
        .update_in(cx, |picker, window, cx| {
            picker.delegate.include_ignored = Some(true);
            picker
                .delegate
                .spawn_search(test_path_position("hi"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(
            matches.search,
            vec![
                rel_path("ignored-root/hi").into(),
                rel_path("tracked-root/hi").into(),
                rel_path("ignored-root/hiccup").into(),
                rel_path("tracked-root/hiccup").into(),
                rel_path("ignored-root/height").into(),
                rel_path("tracked-root/height").into(),
                rel_path("tracked-root/heights/height_1").into(),
                rel_path("tracked-root/heights/height_2").into(),
                rel_path("ignored-root/happiness").into(),
                rel_path("tracked-root/happiness").into(),
            ],
            "All ignored files that were indexed are found in the turned on ignored mode"
        );
    });

    picker
        .update_in(cx, |picker, window, cx| {
            picker.delegate.include_ignored = Some(false);
            picker
                .delegate
                .spawn_search(test_path_position("hi"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(
            matches.search,
            vec![
                rel_path("tracked-root/hi").into(),
                rel_path("tracked-root/hiccup").into(),
                rel_path("tracked-root/happiness").into(),
            ],
            "Only non-ignored files should be found for the turned off ignored mode"
        );
    });
}

#[gpui::test]
async fn test_single_file_worktrees(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree("/root", json!({ "the-parent-dir": { "the-file": "" } }))
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        ["/root/the-parent-dir/the-file".as_ref()],
        cx,
    )
    .await;

    let (picker, _, cx) = build_find_picker(project, cx);

    // Even though there is only one worktree, that worktree's filename
    // is included in the matching, because the worktree is a single file.
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("thf"), window, cx)
        })
        .await;
    cx.read(|cx| {
        let picker = picker.read(cx);
        let delegate = &picker.delegate;
        let matches = collect_search_matches(picker).search_matches_only();
        assert_eq!(matches.len(), 1);

        let (file_name, file_name_positions, full_path, full_path_positions) =
            delegate.labels_for_path_match(&matches[0], PathStyle::local());
        assert_eq!(file_name, "the-file");
        assert_eq!(file_name_positions, &[0, 1, 4]);
        assert_eq!(full_path, "");
        assert_eq!(full_path_positions, &[0; 0]);
    });

    // Since the worktree root is a file, searching for its name followed by a slash does
    // not match anything.
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("thf/"), window, cx)
        })
        .await;
    picker.update(cx, |f, _| assert_eq!(f.delegate.matches.len(), 0));
}

#[gpui::test]
async fn test_history_items_uniqueness_for_multiple_worktree(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/repo1"),
            json!({
                "package.json": r#"{"name": "repo1"}"#,
                "src": {
                    "index.js": "// Repo 1 index",
                }
            }),
        )
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/repo2"),
            json!({
                "package.json": r#"{"name": "repo2"}"#,
                "src": {
                    "index.js": "// Repo 2 index",
                }
            }),
        )
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [path!("/repo1").as_ref(), path!("/repo2").as_ref()],
        cx,
    )
    .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let (worktree_id1, worktree_id2) = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        (worktrees[0].read(cx).id(), worktrees[1].read(cx).id())
    });

    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(
                ProjectPath {
                    worktree_id: worktree_id1,
                    path: rel_path("package.json").into(),
                },
                None,
                true,
                window,
                cx,
            )
        })
        .await
        .unwrap();

    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });

    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "package.json");

    picker.update(cx, |finder, _| {
        let matches = &finder.delegate.matches.matches;

        assert_eq!(
            matches.len(),
            2,
            "Expected 1 history match + 1 search matches, but got {} matches: {:?}",
            matches.len(),
            matches
        );

        assert_matches!(matches[0], Match::History { .. });

        let search_matches = collect_search_matches(finder);
        assert_eq!(
            search_matches.history.len(),
            1,
            "Should have exactly 1 history match"
        );
        assert_eq!(
            search_matches.search.len(),
            1,
            "Should have exactly 1 search match (the other package.json)"
        );

        if let Match::History { path, .. } = &matches[0] {
            assert_eq!(path.project.worktree_id, worktree_id1);
            assert_eq!(path.project.path.as_ref(), rel_path("package.json"));
        }

        if let Match::Search(path_match) = &matches[1] {
            assert_eq!(
                WorktreeId::from_usize(path_match.0.worktree_id),
                worktree_id2
            );
            assert_eq!(path_match.0.path.as_ref(), rel_path("package.json"));
        }
    });
}

#[gpui::test]
async fn test_create_file_for_multiple_worktrees(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/roota"),
            json!({ "the-parent-dira": { "filea": "" } }),
        )
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/rootb"),
            json!({ "the-parent-dirb": { "fileb": "" } }),
        )
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [path!("/roota").as_ref(), path!("/rootb").as_ref()],
        cx,
    )
    .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let (_worktree_id1, worktree_id2) = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        (worktrees[0].read(cx).id(), worktrees[1].read(cx).id())
    });

    let b_path = ProjectPath {
        worktree_id: worktree_id2,
        path: rel_path("the-parent-dirb/fileb").into(),
    };
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(b_path, None, true, window, cx)
        })
        .await
        .unwrap();

    let finder = open_file_picker(&workspace, cx);

    finder
        .update_in(cx, |f, window, cx| {
            f.delegate.spawn_search(
                test_path_position(path!("the-parent-dirb/filec")),
                window,
                cx,
            )
        })
        .await;
    cx.run_until_parked();
    finder.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.delegate.matches.len(), 1);
        picker.delegate.confirm(false, window, cx)
    });
    cx.run_until_parked();
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        let project_path = active_editor.read(cx).active_project_path(cx);
        assert_eq!(
            project_path,
            Some(ProjectPath {
                worktree_id: worktree_id2,
                path: rel_path("the-parent-dirb/filec").into()
            })
        );
    });
}

#[gpui::test]
async fn test_create_file_focused_file_does_not_belong_to_available_worktrees(
    cx: &mut TestAppContext,
) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/roota"), json!({ "the-parent-dira": { "filea": ""}}))
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/rootb"), json!({"the-parent-dirb":{ "fileb": ""}}))
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [path!("/roota").as_ref(), path!("/rootb").as_ref()],
        cx,
    )
    .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let (worktree_id_a, worktree_id_b) = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        (worktrees[0].read(cx).id(), worktrees[1].read(cx).id())
    });
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/external/external-file.txt")),
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..OpenOptions::default()
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

    cx.run_until_parked();
    let finder = open_file_picker(&workspace, cx);

    finder
        .update_in(cx, |f, window, cx| {
            f.delegate
                .spawn_search(test_path_position("new-file.txt"), window, cx)
        })
        .await;

    cx.run_until_parked();
    finder.update_in(cx, |f, window, cx| {
        assert_eq!(f.delegate.matches.len(), 1);
        f.delegate.confirm(false, window, cx); // ✓ works
    });
    cx.run_until_parked();

    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();

        let project_path = active_editor.read(cx).active_project_path(cx);

        assert!(
            project_path.is_some(),
            "Active editor should have a project path"
        );

        let project_path = project_path.unwrap();

        assert!(
            project_path.worktree_id == worktree_id_a || project_path.worktree_id == worktree_id_b,
            "New file should be created in one of the available worktrees (A or B), \
                not in a directory derived from the external file. Got worktree_id: {:?}",
            project_path.worktree_id
        );

        assert_eq!(project_path.path.as_ref(), rel_path("new-file.txt"));
    });
}

#[gpui::test]
async fn test_create_file_no_focused_with_multiple_worktrees(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/roota"),
            json!({ "the-parent-dira": { "filea": "" } }),
        )
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/rootb"),
            json!({ "the-parent-dirb": { "fileb": "" } }),
        )
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [path!("/roota").as_ref(), path!("/rootb").as_ref()],
        cx,
    )
    .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let (_worktree_id1, worktree_id2) = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        (worktrees[0].read(cx).id(), worktrees[1].read(cx).id())
    });

    let finder = open_file_picker(&workspace, cx);

    finder
        .update_in(cx, |f, window, cx| {
            f.delegate
                .spawn_search(test_path_position(path!("rootb/filec")), window, cx)
        })
        .await;
    cx.run_until_parked();
    finder.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.delegate.matches.len(), 1);
        picker.delegate.confirm(false, window, cx)
    });
    cx.run_until_parked();
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        let project_path = active_editor.read(cx).active_project_path(cx);
        assert_eq!(
            project_path,
            Some(ProjectPath {
                worktree_id: worktree_id2,
                path: rel_path("filec").into()
            })
        );
    });
}

#[gpui::test]
async fn test_path_distance_ordering(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "dir1": { "a.txt": "" },
                "dir2": {
                    "a.txt": "",
                    "b.txt": ""
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let worktree_id = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 1);
        worktrees[0].read(cx).id()
    });

    // When workspace has an active item, sort items which are closer to that item
    // first when they have the same name. In this case, b.txt is closer to dir2's a.txt
    // so that one should be sorted earlier
    let b_path = ProjectPath {
        worktree_id,
        path: rel_path("dir2/b.txt").into(),
    };
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(b_path, None, true, window, cx)
        })
        .await
        .unwrap();
    let finder = open_file_picker(&workspace, cx);
    finder
        .update_in(cx, |f, window, cx| {
            f.delegate
                .spawn_search(test_path_position("a.txt"), window, cx)
        })
        .await;

    finder.update(cx, |picker, _| {
        let matches = collect_search_matches(picker).search_paths_only();
        assert_eq!(matches[0].as_ref(), rel_path("dir2/a.txt"));
        assert_eq!(matches[1].as_ref(), rel_path("dir1/a.txt"));
    });
}

#[gpui::test]
async fn test_search_worktree_without_files(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/root",
            json!({
                "dir1": {},
                "dir2": {
                    "dir3": {}
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), ["/root".as_ref()], cx).await;
    let (picker, _workspace, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |f, window, cx| {
            f.delegate
                .spawn_search(test_path_position("dir"), window, cx)
        })
        .await;
    cx.read(|cx| {
        let finder = picker.read(cx);
        assert_eq!(finder.delegate.matches.len(), 1);
        assert_match_at_position(finder, 0, "dir");
    });
}

#[gpui::test]
async fn test_query_history(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                    "third.rs": "// Third Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let worktree_id = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 1);
        worktrees[0].read(cx).id()
    });

    // Open and close panels, getting their history items afterwards.
    // Ensure history items get populated with opened items, and items are kept in a certain order.
    // The history lags one opened buffer behind, since it's updated in the search panel only on its reopen.
    //
    // TODO: without closing, the opened items do not propagate their history changes for some reason
    // it does work in real app though, only tests do not propagate.
    workspace.update_in(cx, |_workspace, window, cx| window.focused(cx));

    let initial_history = open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    assert!(
        initial_history.is_empty(),
        "Should have no history before opening any files"
    );

    let history_after_first =
        open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;
    assert_eq!(
        history_after_first,
        vec![FoundPath::new(
            ProjectPath {
                worktree_id,
                path: rel_path("test/first.rs").into(),
            },
            PathBuf::from(path!("/src/test/first.rs"))
        )],
        "Should show 1st opened item in the history when opening the 2nd item"
    );

    let history_after_second =
        open_close_queried_buffer("thi", 1, "third.rs", &workspace, cx).await;
    assert_eq!(
        history_after_second,
        vec![
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/second.rs").into(),
                },
                PathBuf::from(path!("/src/test/second.rs"))
            ),
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/first.rs").into(),
                },
                PathBuf::from(path!("/src/test/first.rs"))
            ),
        ],
        "Should show 1st and 2nd opened items in the history when opening the 3rd item. \
    2nd item should be the first in the history, as the last opened."
    );

    let history_after_third =
        open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;
    assert_eq!(
        history_after_third,
        vec![
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/third.rs").into(),
                },
                PathBuf::from(path!("/src/test/third.rs"))
            ),
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/second.rs").into(),
                },
                PathBuf::from(path!("/src/test/second.rs"))
            ),
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/first.rs").into(),
                },
                PathBuf::from(path!("/src/test/first.rs"))
            ),
        ],
        "Should show 1st, 2nd and 3rd opened items in the history when opening the 2nd item again. \
    3rd item should be the first in the history, as the last opened."
    );

    let history_after_second_again =
        open_close_queried_buffer("thi", 1, "third.rs", &workspace, cx).await;
    assert_eq!(
        history_after_second_again,
        vec![
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/second.rs").into(),
                },
                PathBuf::from(path!("/src/test/second.rs"))
            ),
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/third.rs").into(),
                },
                PathBuf::from(path!("/src/test/third.rs"))
            ),
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/first.rs").into(),
                },
                PathBuf::from(path!("/src/test/first.rs"))
            ),
        ],
        "Should show 1st, 2nd and 3rd opened items in the history when opening the 3rd item again. \
    2nd item, as the last opened, 3rd item should go next as it was opened right before."
    );
}

#[gpui::test]
async fn test_history_match_positions(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                    "third.rs": "// Third Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    workspace.update_in(cx, |_workspace, window, cx| window.focused(cx));

    open_close_queried_buffer("efir", 1, "first.rs", &workspace, cx).await;
    let history = open_close_queried_buffer("second", 1, "second.rs", &workspace, cx).await;
    assert_eq!(history.len(), 1);

    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "fir");
    picker.update_in(cx, |finder, window, cx| {
        let matches = &finder.delegate.matches.matches;
        assert_matches!(
            matches.as_slice(),
            [Match::History { .. }, Match::CreateNew { .. }]
        );
        assert_eq!(
            matches[0].panel_match().unwrap().0.path.as_ref(),
            rel_path("test/first.rs")
        );
        assert_eq!(matches[0].panel_match().unwrap().0.positions, &[5, 6, 7]);

        let (file_label, path_label) =
            finder
                .delegate
                .labels_for_match(&finder.delegate.matches.matches[0], window, cx);
        assert_eq!(file_label.text(), "first.rs");
        assert_eq!(file_label.highlight_indices(), &[0, 1, 2]);
        assert_eq!(
            path_label.text(),
            format!("test{}", PathStyle::local().primary_separator())
        );
        assert_eq!(path_label.highlight_indices(), &[] as &[usize]);
    });
}

#[gpui::test]
async fn test_history_labels_do_not_include_worktree_root_name(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/my_project"),
            json!({
                "src": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/my_project").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;

    let picker = open_file_picker(&workspace, cx);
    picker.update_in(cx, |finder, window, cx| {
        let matches = &finder.delegate.matches.matches;
        assert!(matches.len() >= 2);

        for m in matches.iter() {
            if let Match::History { panel_match, .. } = m {
                assert!(
                    panel_match.is_none(),
                    "History items with no query should not have a panel match"
                );
            }
        }

        let separator = PathStyle::local().primary_separator();

        let (file_label, path_label) = finder.delegate.labels_for_match(&matches[0], window, cx);
        assert_eq!(file_label.text(), "second.rs");
        assert_eq!(
            path_label.text(),
            format!("src{separator}"),
            "History path label must not contain root name 'my_project'"
        );

        let (file_label, path_label) = finder.delegate.labels_for_match(&matches[1], window, cx);
        assert_eq!(file_label.text(), "first.rs");
        assert_eq!(
            path_label.text(),
            format!("src{separator}"),
            "History path label must not contain root name 'my_project'"
        );
    });

    // Now type a query so history items get panel_match populated,
    // and verify labels stay consistent with the no-query case.
    let picker = active_file_picker(&workspace, cx);
    picker
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches("first".to_string(), window, cx)
        })
        .await;
    picker.update_in(cx, |finder, window, cx| {
        let matches = &finder.delegate.matches.matches;
        let history_match = matches
            .iter()
            .find(|m| matches!(m, Match::History { .. }))
            .expect("Should have a history match for 'first'");

        let (file_label, path_label) = finder.delegate.labels_for_match(history_match, window, cx);
        assert_eq!(file_label.text(), "first.rs");
        let separator = PathStyle::local().primary_separator();
        assert_eq!(
            path_label.text(),
            format!("src{separator}"),
            "Queried history path label must not contain root name 'my_project'"
        );
    });
}

#[gpui::test]
async fn test_history_labels_include_worktree_root_name_when_hide_root_false(
    cx: &mut gpui::TestAppContext,
) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(false);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/my_project"),
            json!({
                "src": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/my_project").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;

    let picker = open_file_picker(&workspace, cx);
    picker.update_in(cx, |finder, window, cx| {
        let matches = &finder.delegate.matches.matches;
        let separator = PathStyle::local().primary_separator();

        let (_file_label, path_label) = finder.delegate.labels_for_match(&matches[0], window, cx);
        assert_eq!(
            path_label.text(),
            format!("my_project{separator}src{separator}"),
            "With hide_root=false, history path label should include root name 'my_project'"
        );
    });
}

#[gpui::test]
async fn test_history_labels_include_worktree_root_name_when_hide_root_true_and_multiple_folders(
    cx: &mut gpui::TestAppContext,
) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/my_project"),
            json!({
                "src": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                }
            }),
        )
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/my_second_project"),
            json!({
                "src": {
                    "third.rs": "// Third Rust file",
                    "fourth.rs": "// Fourth Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [
            path!("/my_project").as_ref(),
            path!("/my_second_project").as_ref(),
        ],
        cx,
    )
    .await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    open_close_queried_buffer("thi", 1, "third.rs", &workspace, cx).await;

    let picker = open_file_picker(&workspace, cx);
    picker.update_in(cx, |finder, window, cx| {
        let matches = &finder.delegate.matches.matches;
        assert!(matches.len() >= 2, "Should have at least 2 history matches");

        let separator = PathStyle::local().primary_separator();

        let first_match = matches
            .iter()
            .find(|m| {
                if let Match::History { path, .. } = m {
                    path.project.path.file_name()
                        .map(|n| n.to_string())
                        .map_or(false, |name| name == "first.rs")
                } else {
                    false
                }
            })
            .expect("Should have history match for first.rs");

        let third_match = matches
            .iter()
            .find(|m| {
                if let Match::History { path, .. } = m {
                    path.project.path.file_name()
                        .map(|n| n.to_string())
                        .map_or(false, |name| name == "third.rs")
                } else {
                    false
                }
            })
            .expect("Should have history match for third.rs");

        let (_file_label, path_label) =
            finder.delegate.labels_for_match(first_match, window, cx);
        assert_eq!(
            path_label.text(),
            format!("my_project{separator}src{separator}"),
            "With hide_root=true and multiple folders, history path label should include root name 'my_project'"
        );

        let (_file_label, path_label) =
            finder.delegate.labels_for_match(third_match, window, cx);
        assert_eq!(
            path_label.text(),
            format!("my_second_project{separator}src{separator}"),
            "With hide_root=true and multiple folders, history path label should include root name 'my_second_project'"
        );
    });
}

#[gpui::test]
async fn test_external_files_history(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                }
            }),
        )
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/external-src"),
            json!({
                "test": {
                    "third.rs": "// Third Rust file",
                    "fourth.rs": "// Fourth Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    cx.update(|cx| {
        project.update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/external-src"), false, cx)
        })
    })
    .detach();
    cx.background_executor.run_until_parked();

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let worktree_id = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 1,);

        worktrees[0].read(cx).id()
    });
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/external-src/test/third.rs")),
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..Default::default()
                },
                window,
                cx,
            )
        })
        .detach();
    cx.background_executor.run_until_parked();
    let external_worktree_id = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        assert_eq!(
            worktrees.len(),
            2,
            "External file should get opened in a new worktree"
        );

        worktrees
            .into_iter()
            .find(|worktree| worktree.read(cx).id() != worktree_id)
            .expect("New worktree should have a different id")
            .read(cx)
            .id()
    });
    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });

    let initial_history_items =
        open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;
    assert_eq!(
        initial_history_items,
        vec![FoundPath::new(
            ProjectPath {
                worktree_id: external_worktree_id,
                path: rel_path("").into(),
            },
            PathBuf::from(path!("/external-src/test/third.rs"))
        )],
        "Should show external file with its full path in the history after it was open"
    );

    let updated_history_items =
        open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    assert_eq!(
        updated_history_items,
        vec![
            FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/second.rs").into(),
                },
                PathBuf::from(path!("/src/test/second.rs"))
            ),
            FoundPath::new(
                ProjectPath {
                    worktree_id: external_worktree_id,
                    path: rel_path("").into(),
                },
                PathBuf::from(path!("/external-src/test/third.rs"))
            ),
        ],
        "Should keep external file with history updates",
    );
}

#[gpui::test]
async fn test_non_project_file_open_with_filter(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/project"),
            json!({
                "src": {
                    "main.rs": "fn main() {}",
                }
            }),
        )
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/external"), json!({ "notes.txt": "some notes" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/project").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    // Open the external file so it gets a single-file worktree and enters history.
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/external/notes.txt")),
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..Default::default()
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let finder = open_file_picker(&workspace, cx);
    finder
        .update_in(cx, |f, window, cx| {
            f.delegate
                .spawn_search(test_path_position("notes"), window, cx)
        })
        .await;
    cx.run_until_parked();

    finder.update(cx, |f, _| {
        let entries = collect_search_matches(f);
        assert_eq!(
            entries.search.len(),
            0,
            "External file should appear as a history match, not a search match"
        );
        assert_eq!(
            entries.history.len(),
            1,
            "Expected the external file in history matches"
        );
    });

    // Confirming should open /external/notes.txt without a path-duplication error.
    // Explicitly select index 0: skip_focus_for_active_in_search would otherwise
    // auto-advance past the currently-open file to the CreateNew entry.
    finder.update_in(cx, |f, window, cx| {
        f.delegate.set_selected_index(0, window, cx);
        f.delegate.confirm(false, window, cx);
    });
    cx.run_until_parked();

    cx.read(|cx| {
        let active_editor = workspace
            .read(cx)
            .active_item_as::<Editor>(cx)
            .expect("Should have an active editor after confirming");
        let abs_path = active_editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .and_then(|b| b.read(cx).file())
            .map(|f| f.full_path(cx));
        assert_eq!(
            abs_path.as_deref(),
            Some(Path::new(path!("/external/notes.txt"))),
            "Should open /external/notes.txt, not a duplicated path"
        );
    });
}

#[gpui::test]
async fn test_non_project_file_matches_history_with_hidden_root(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/project"),
            json!({
                "src": {
                    "main.rs": "fn main() {}",
                }
            }),
        )
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/external"), json!({ "notes.txt": "some notes" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/project").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/external/notes.txt")),
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..Default::default()
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let finder = open_file_picker(&workspace, cx);

    finder
        .update_in(cx, |f, window, cx| {
            f.delegate
                .spawn_search(test_path_position("notes"), window, cx)
        })
        .await;
    cx.run_until_parked();

    finder.update(cx, |f, _| {
        let entries = collect_search_matches(f);
        assert_eq!(
            entries.search.len(),
            0,
            "External file should appear as a history match, not a search match"
        );
        assert_eq!(
            entries.history.len(),
            1,
            "Expected the external file in history matches"
        );
    });
}

#[gpui::test]
async fn test_single_file_search_result_split_open(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({ "the-parent-dir": { "the-file": "" } }),
        )
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [path!("/root/the-parent-dir/the-file").as_ref()],
        cx,
    )
    .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let worktree_id = cx.read(|cx| {
        workspace
            .read(cx)
            .worktrees(cx)
            .next()
            .expect("Expected a single-file worktree")
            .read(cx)
            .id()
    });
    let finder = open_file_picker(&workspace, cx);

    finder
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .spawn_search(test_path_position("thf"), window, cx)
        })
        .await;
    cx.run_until_parked();

    finder.update(cx, |finder, _| {
        let matches = collect_search_matches(finder);
        assert_eq!(matches.history.len(), 0);
        assert_eq!(matches.search.len(), 1);
    });

    cx.dispatch_action(pane::SplitRight::default());
    cx.run_until_parked();

    cx.read(|cx| {
        let active_editor = workspace
            .read(cx)
            .active_item_as::<Editor>(cx)
            .expect("Should have an active editor after splitting the search result");
        assert_eq!(
            active_editor.read(cx).active_project_path(cx),
            Some(ProjectPath {
                worktree_id,
                path: RelPath::empty_arc(),
            }),
            "Should split-open the single-file worktree root with an empty relative path"
        );
    });
}

#[gpui::test]
async fn test_toggle_panel_new_selections(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                    "third.rs": "// Third Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    // generate some history to select from
    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;
    open_close_queried_buffer("thi", 1, "third.rs", &workspace, cx).await;
    let current_history = open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;

    for expected_selected_index in 0..current_history.len() {
        cx.dispatch_action(ToggleFileFinder::default());
        let picker = active_file_picker(&workspace, cx);
        let selected_index = picker.update(cx, |picker, _| picker.delegate.selected_index());
        assert_eq!(
            selected_index, expected_selected_index,
            "Should select the next item in the history"
        );
    }

    cx.dispatch_action(ToggleFileFinder::default());
    let selected_index = workspace.update(cx, |workspace, cx| {
        workspace
            .active_modal::<FileFinder>(cx)
            .unwrap()
            .read(cx)
            .picker
            .read(cx)
            .delegate
            .selected_index()
    });
    assert_eq!(
        selected_index, 0,
        "Should wrap around the history and start all over"
    );
}

#[gpui::test]
async fn test_search_preserves_history_items(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                    "third.rs": "// Third Rust file",
                    "fourth.rs": "// Fourth Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let worktree_id = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 1,);

        worktrees[0].read(cx).id()
    });

    // generate some history to select from
    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;
    open_close_queried_buffer("thi", 1, "third.rs", &workspace, cx).await;
    open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;

    let finder = open_file_picker(&workspace, cx);
    let first_query = "f";
    finder
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(first_query.to_string(), window, cx)
        })
        .await;
    finder.update(cx, |picker, _| {
            let matches = collect_search_matches(picker);
            assert_eq!(matches.history.len(), 1, "Only one history item contains {first_query}, it should be present and others should be filtered out");
            let history_match = matches.history_found_paths.first().expect("Should have path matches for history items after querying");
            assert_eq!(history_match, &FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/first.rs").into(),
                },
                PathBuf::from(path!("/src/test/first.rs")),
            ));
            assert_eq!(matches.search.len(), 1, "Only one non-history item contains {first_query}, it should be present");
            assert_eq!(matches.search.first().unwrap().as_ref(), rel_path("test/fourth.rs"));
        });

    let second_query = "fsdasdsa";
    let finder = active_file_picker(&workspace, cx);
    finder
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(second_query.to_string(), window, cx)
        })
        .await;
    finder.update(cx, |picker, _| {
        assert!(
            collect_search_matches(picker)
                .search_paths_only()
                .is_empty(),
            "No search entries should match {second_query}"
        );
    });

    let first_query_again = first_query;

    let finder = active_file_picker(&workspace, cx);
    finder
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(first_query_again.to_string(), window, cx)
        })
        .await;
    finder.update(cx, |picker, _| {
            let matches = collect_search_matches(picker);
            assert_eq!(matches.history.len(), 1, "Only one history item contains {first_query_again}, it should be present and others should be filtered out, even after non-matching query");
            let history_match = matches.history_found_paths.first().expect("Should have path matches for history items after querying");
            assert_eq!(history_match, &FoundPath::new(
                ProjectPath {
                    worktree_id,
                    path: rel_path("test/first.rs").into(),
                },
                PathBuf::from(path!("/src/test/first.rs"))
            ));
            assert_eq!(matches.search.len(), 1, "Only one non-history item contains {first_query_again}, it should be present, even after non-matching query");
            assert_eq!(matches.search.first().unwrap().as_ref(), rel_path("test/fourth.rs"));
        });
}

#[gpui::test]
async fn test_search_sorts_history_items(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "test": {
                    "1_qw": "// First file that matches the query",
                    "2_second": "// Second file",
                    "3_third": "// Third file",
                    "4_fourth": "// Fourth file",
                    "5_qwqwqw": "// A file with 3 more matches than the first one",
                    "6_qwqwqw": "// Same query matches as above, but closer to the end of the list due to the name",
                    "7_qwqwqw": "// One more, same amount of query matches as above",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    // generate some history to select from
    open_close_queried_buffer("1", 1, "1_qw", &workspace, cx).await;
    open_close_queried_buffer("2", 1, "2_second", &workspace, cx).await;
    open_close_queried_buffer("3", 1, "3_third", &workspace, cx).await;
    open_close_queried_buffer("2", 1, "2_second", &workspace, cx).await;
    open_close_queried_buffer("6", 1, "6_qwqwqw", &workspace, cx).await;

    let finder = open_file_picker(&workspace, cx);
    let query = "qw";
    finder
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(query.to_string(), window, cx)
        })
        .await;
    finder.update(cx, |finder, _| {
        let search_matches = collect_search_matches(finder);
        assert_eq!(
            search_matches.history,
            vec![
                rel_path("test/1_qw").into(),
                rel_path("test/6_qwqwqw").into()
            ],
        );
        assert_eq!(
            search_matches.search,
            vec![
                rel_path("test/5_qwqwqw").into(),
                rel_path("test/7_qwqwqw").into()
            ],
        );
    });
}

#[gpui::test]
async fn test_select_current_open_file_when_no_history(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "test": {
                    "1_qw": "",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    // Open new buffer
    open_queried_buffer("1", 1, "1_qw", &workspace, cx).await;

    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_match_selection(finder, 0, "1_qw");
    });
}

#[gpui::test]
async fn test_keep_opened_file_on_top_of_search_results_and_select_next_one(
    cx: &mut TestAppContext,
) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "bar.rs": "// Bar file",
                    "lib.rs": "// Lib file",
                    "maaa.rs": "// Maaaaaaa",
                    "main.rs": "// Main file",
                    "moo.rs": "// Moooooo",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_close_queried_buffer("bar", 1, "bar.rs", &workspace, cx).await;
    open_close_queried_buffer("lib", 1, "lib.rs", &workspace, cx).await;
    open_queried_buffer("main", 1, "main.rs", &workspace, cx).await;

    // main.rs is on top, previously used is selected
    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "main.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "bar.rs");
    });

    // all files match, main.rs is still on top, but the second item is selected
    picker
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(".rs".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 6);
        assert_match_at_position(finder, 0, "main.rs");
        assert_match_selection(finder, 1, "bar.rs");
        assert_match_at_position(finder, 2, "lib.rs");
        assert_match_at_position(finder, 3, "moo.rs");
        assert_match_at_position(finder, 4, "maaa.rs");
        assert_match_at_position(finder, 5, ".rs");
    });

    // main.rs is not among matches, select top item
    picker
        .update_in(cx, |finder, window, cx| {
            finder.delegate.update_matches("b".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_at_position(finder, 0, "bar.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "b");
    });

    // main.rs is back, put it on top and select next item
    picker
        .update_in(cx, |finder, window, cx| {
            finder.delegate.update_matches("m".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 4);
        assert_match_at_position(finder, 0, "main.rs");
        assert_match_selection(finder, 1, "moo.rs");
        assert_match_at_position(finder, 2, "maaa.rs");
        assert_match_at_position(finder, 3, "m");
    });

    // get back to the initial state
    picker
        .update_in(cx, |finder, window, cx| {
            finder.delegate.update_matches("".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "main.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "bar.rs");
    });
}

#[gpui::test]
async fn test_skip_active_file_matched_by_directory(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({ "folder": { "first.txt": "", "second.txt": "" } }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("first", 1, "first.txt", &workspace, cx).await;
    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "folder");
    picker.update(cx, |finder, _| {
        assert_match_at_position(finder, 0, "first.txt");
        assert_match_selection(finder, 1, "second.txt");
    });
}

#[gpui::test]
async fn test_setting_auto_select_first_and_select_active_file(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        let settings = *FileFinderSettings::get_global(cx);

        FileFinderSettings::override_global(
            FileFinderSettings {
                skip_focus_for_active_in_search: false,
                ..settings
            },
            cx,
        );
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "bar.rs": "// Bar file",
                    "lib.rs": "// Lib file",
                    "maaa.rs": "// Maaaaaaa",
                    "main.rs": "// Main file",
                    "moo.rs": "// Moooooo",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_close_queried_buffer("bar", 1, "bar.rs", &workspace, cx).await;
    open_close_queried_buffer("lib", 1, "lib.rs", &workspace, cx).await;
    open_queried_buffer("main", 1, "main.rs", &workspace, cx).await;

    // main.rs is on top, previously used is selected
    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "main.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "bar.rs");
    });

    // all files match, main.rs is on top, and is selected
    picker
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(".rs".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 6);
        assert_match_selection(finder, 0, "main.rs");
        assert_match_at_position(finder, 1, "bar.rs");
        assert_match_at_position(finder, 2, "lib.rs");
        assert_match_at_position(finder, 3, "moo.rs");
        assert_match_at_position(finder, 4, "maaa.rs");
        assert_match_at_position(finder, 5, ".rs");
    });
}

#[gpui::test]
async fn test_non_separate_history_items(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "bar.rs": "// Bar file",
                    "lib.rs": "// Lib file",
                    "maaa.rs": "// Maaaaaaa",
                    "main.rs": "// Main file",
                    "moo.rs": "// Moooooo",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_close_queried_buffer("bar", 1, "bar.rs", &workspace, cx).await;
    open_close_queried_buffer("lib", 1, "lib.rs", &workspace, cx).await;
    open_queried_buffer("main", 1, "main.rs", &workspace, cx).await;

    cx.dispatch_action(ToggleFileFinder::default());
    let picker = active_file_picker(&workspace, cx);
    // main.rs is on top, previously used is selected
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "main.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "bar.rs");
    });

    // all files match, main.rs is still on top, but the second item is selected
    picker
        .update_in(cx, |finder, window, cx| {
            finder
                .delegate
                .update_matches(".rs".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 6);
        assert_match_at_position(finder, 0, "main.rs");
        assert_match_selection(finder, 1, "moo.rs");
        assert_match_at_position(finder, 2, "bar.rs");
        assert_match_at_position(finder, 3, "lib.rs");
        assert_match_at_position(finder, 4, "maaa.rs");
        assert_match_at_position(finder, 5, ".rs");
    });

    // main.rs is not among matches, select top item
    picker
        .update_in(cx, |finder, window, cx| {
            finder.delegate.update_matches("b".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_at_position(finder, 0, "bar.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "b");
    });

    // main.rs is back, put it on top and select next item
    picker
        .update_in(cx, |finder, window, cx| {
            finder.delegate.update_matches("m".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 4);
        assert_match_at_position(finder, 0, "main.rs");
        assert_match_selection(finder, 1, "moo.rs");
        assert_match_at_position(finder, 2, "maaa.rs");
        assert_match_at_position(finder, 3, "m");
    });

    // get back to the initial state
    picker
        .update_in(cx, |finder, window, cx| {
            finder.delegate.update_matches("".to_string(), window, cx)
        })
        .await;
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "main.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "bar.rs");
    });
}

#[gpui::test]
async fn test_history_items_shown_in_order_of_open(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/test"),
            json!({
                "test": {
                    "1.txt": "// One",
                    "2.txt": "// Two",
                    "3.txt": "// Three",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/test").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("1", 1, "1.txt", &workspace, cx).await;
    open_queried_buffer("2", 1, "2.txt", &workspace, cx).await;
    open_queried_buffer("3", 1, "3.txt", &workspace, cx).await;

    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "3.txt");
        assert_match_at_position(finder, 1, "2.txt");
        assert_match_at_position(finder, 2, "1.txt");
    });

    cx.dispatch_action(SelectNext);
    cx.dispatch_action(Confirm); // Open 2.txt

    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "2.txt");
        assert_match_at_position(finder, 1, "3.txt");
        assert_match_at_position(finder, 2, "1.txt");
    });

    cx.dispatch_action(SelectNext);
    cx.dispatch_action(SelectNext);
    cx.dispatch_action(Confirm); // Open 1.txt

    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "1.txt");
        assert_match_at_position(finder, 1, "2.txt");
        assert_match_at_position(finder, 2, "3.txt");
    });
}

#[gpui::test]
async fn test_selected_history_item_stays_selected_on_worktree_updated(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/test"),
            json!({
                "test": {
                    "1.txt": "// One",
                    "2.txt": "// Two",
                    "3.txt": "// Three",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/test").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_close_queried_buffer("1", 1, "1.txt", &workspace, cx).await;
    open_close_queried_buffer("2", 1, "2.txt", &workspace, cx).await;
    open_close_queried_buffer("3", 1, "3.txt", &workspace, cx).await;

    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "3.txt");
        assert_match_at_position(finder, 1, "2.txt");
        assert_match_at_position(finder, 2, "1.txt");
    });

    cx.dispatch_action(SelectNext);

    // Add more files to the worktree to trigger update matches
    for i in 0..5 {
        let filename = if cfg!(windows) {
            format!("C:/test/{}.txt", 4 + i)
        } else {
            format!("/test/{}.txt", 4 + i)
        };
        app_state
            .fs
            .create_file(Path::new(&filename), Default::default())
            .await
            .expect("unable to create file");
    }

    advance_worktree_update_refresh(cx);

    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_at_position(finder, 0, "3.txt");
        assert_match_selection(finder, 1, "2.txt");
        assert_match_at_position(finder, 2, "1.txt");
    });
}

#[gpui::test]
async fn test_history_items_vs_very_good_external_match(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "collab_ui": {
                    "first.rs": "// First Rust file",
                    "second.rs": "// Second Rust file",
                    "third.rs": "// Third Rust file",
                    "collab_ui.rs": "// Fourth Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    // generate some history to select from
    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;
    open_close_queried_buffer("thi", 1, "third.rs", &workspace, cx).await;
    open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;

    let finder = open_file_picker(&workspace, cx);
    let query = "collab_ui";
    simulate_input(cx, query);
    finder.update(cx, |picker, _| {
            let search_entries = collect_search_matches(picker).search_paths_only();
            assert_eq!(
                search_entries,
                vec![
                    rel_path("collab_ui/collab_ui.rs").into(),
                    rel_path("collab_ui/first.rs").into(),
                    rel_path("collab_ui/third.rs").into(),
                    rel_path("collab_ui/second.rs").into(),
                ],
                "Despite all search results having the same directory name, the most matching one should be on top"
            );
        });
}

#[gpui::test]
async fn test_nonexistent_history_items_not_shown(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": "// First Rust file",
                    "nonexistent.rs": "// Second Rust file",
                    "third.rs": "// Third Rust file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx)); // generate some history to select from
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    open_close_queried_buffer("non", 1, "nonexistent.rs", &workspace, cx).await;
    open_close_queried_buffer("thi", 1, "third.rs", &workspace, cx).await;
    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    app_state
        .fs
        .remove_file(
            Path::new(path!("/src/test/nonexistent.rs")),
            RemoveOptions::default(),
        )
        .await
        .unwrap();
    cx.run_until_parked();

    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "rs");

    picker.update(cx, |picker, _| {
        assert_eq!(
            collect_search_matches(picker).history,
            vec![
                rel_path("test/first.rs").into(),
                rel_path("test/third.rs").into()
            ],
            "Should have all opened files in the history, except the ones that do not exist on disk"
        );
    });
}

#[gpui::test]
async fn test_remote_diff_prefix_avoids_unnecessary_metadata(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| release_channel::init("0.0.0".parse().unwrap(), cx));
    server_cx.update(|cx| release_channel::init("0.0.0".parse().unwrap(), cx));
    let app_state = init_test(cx);
    let server_app_state = init_test(server_cx);
    let server_fs = server_app_state.fs.as_fake();
    server_fs
        .insert_tree(
            path!("/remote"),
            json!({
                "first": {
                    ".zed": {
                        "settings.json": r#"{"file_scan_exclusions": ["**/a"]}"#,
                    },
                    "a": { "file.rs": "" },
                },
                "second": { "a": { "file.rs": "" } },
            }),
        )
        .await;

    let (options, session, _) = RemoteClient::fake_server(cx, server_cx);
    server_cx.update(HeadlessProject::init);
    let _headless_project = server_cx.new(|cx| {
        HeadlessProject::new(
            HeadlessAppState {
                session: session.clone(),
                fs: server_app_state.fs.clone(),
                http_client: server_app_state.client.http_client(),
                managed_resources: remote_server::HeadlessProject::create_managed_resources(
                    session, cx,
                ),
                languages: server_app_state.languages.clone(),
                extension_host_proxy: Arc::default(),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    let remote = RemoteClient::connect_mock(options, cx).await;
    let project = cx.update(|cx| {
        Project::init(&app_state.client, cx);
        Project::remote(
            remote,
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            false,
            cx,
        )
    });
    let (first_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/remote/first"), true, cx)
        })
        .await
        .unwrap();
    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        let workspace =
            cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx));
        window.focus(&workspace.read(cx).focus_handle(cx), cx);
        MultiWorkspace::new(workspace, window, cx)
    });
    let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
    let picker = open_file_picker(&workspace, cx);
    cx.run_until_parked();
    first_worktree.read_with(cx, |worktree, cx| {
        assert!(worktree.as_remote().is_some());
        assert_eq!(worktree.scan_id(), worktree.completed_scan_id());
        assert!(worktree.entry_for_path(rel_path("a")).is_none());
        assert!(
            WorktreeSettings::get(
                Some(SettingsLocation {
                    worktree_id: worktree.id(),
                    path: rel_path("a"),
                }),
                cx,
            )
            .is_path_excluded(rel_path("a"))
        );
    });

    let baseline = server_fs.metadata_call_count();
    let strip_prefix = picker
        .read_with(cx, |picker, cx| {
            picker.delegate.should_strip_diff_prefix("a", cx)
        })
        .await;
    cx.run_until_parked();
    assert!(!strip_prefix);
    assert_eq!(server_fs.metadata_call_count() - baseline, 1);

    let baseline = server_fs.metadata_call_count();
    picker.update_in(cx, |picker, window, cx| {
        picker.update_matches("x".to_string(), window, cx);
        picker.update_matches("a/file.rs".to_string(), window, cx);
    });
    cx.run_until_parked();
    let mut metadata_calls = vec![(
        "search debounce",
        server_fs.metadata_call_count() - baseline,
    )];
    picker.update_in(cx, |picker, window, cx| {
        picker.update_matches("x".to_string(), window, cx)
    });
    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();
    metadata_calls.push((
        "search cancellation",
        server_fs.metadata_call_count() - baseline,
    ));

    let (second_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/remote/second"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    server_fs
        .touch_path(path!("/remote/first/.zed/settings.json"))
        .await;
    advance_worktree_update_refresh(cx);
    project.read_with(cx, |project, cx| {
        assert_eq!(
            project
                .worktrees(cx)
                .map(|worktree| {
                    let worktree = worktree.read(cx);
                    assert_eq!(worktree.scan_id(), worktree.completed_scan_id());
                    (
                        worktree.id(),
                        worktree
                            .entry_for_path(rel_path("a"))
                            .map(|entry| entry.is_dir()),
                        WorktreeSettings::get(
                            Some(SettingsLocation {
                                worktree_id: worktree.id(),
                                path: rel_path("a"),
                            }),
                            cx,
                        )
                        .is_path_excluded(rel_path("a")),
                    )
                })
                .collect::<Vec<_>>(),
            vec![
                (first_worktree.read(cx).id(), None, true),
                (second_worktree.read(cx).id(), Some(true), false),
            ]
        );
    });

    let baseline = server_fs.metadata_call_count();
    let strip_prefix = picker
        .read_with(cx, |picker, cx| {
            picker.delegate.should_strip_diff_prefix("a", cx)
        })
        .await;
    cx.run_until_parked();
    assert!(!strip_prefix);
    metadata_calls.push((
        "later indexed directory",
        server_fs.metadata_call_count() - baseline,
    ));
    assert_eq!(
        metadata_calls,
        vec![
            ("search debounce", 0),
            ("search cancellation", 0),
            ("later indexed directory", 0),
        ]
    );
}

#[gpui::test]
async fn test_deleted_remote_history_items_not_shown(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| release_channel::init("0.0.0".parse().unwrap(), cx));
    server_cx.update(|cx| release_channel::init("0.0.0".parse().unwrap(), cx));
    let app_state = init_test(cx);
    let server_app_state = init_test(server_cx);
    server_app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/remote"),
            json!({
                "external.rs": "",
                "src": {
                    "root.rs": "",
                    "nested": {
                        "deleted.rs": "",
                        "retained.rs": "",
                    },
                },
            }),
        )
        .await;

    let (options, session, _) = RemoteClient::fake_server(cx, server_cx);
    server_cx.update(HeadlessProject::init);
    let _headless_project = server_cx.new(|cx| {
        HeadlessProject::new(
            HeadlessAppState {
                session: session.clone(),
                fs: server_app_state.fs.clone(),
                http_client: server_app_state.client.http_client(),
                managed_resources: remote_server::HeadlessProject::create_managed_resources(
                    session, cx,
                ),
                languages: server_app_state.languages.clone(),
                extension_host_proxy: Arc::default(),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });

    let remote = RemoteClient::connect_mock(options, cx).await;

    let project = cx.update(|cx| {
        Project::init(&app_state.client, cx);
        Project::remote(
            remote,
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            false,
            cx,
        )
    });
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/remote/src"), true, cx)
        })
        .await
        .unwrap();

    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        let workspace =
            cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx));
        window.focus(&workspace.read(cx).focus_handle(cx), cx);
        MultiWorkspace::new(workspace, window, cx)
    });
    let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/remote/external.rs")),
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..OpenOptions::default()
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
    cx.dispatch_action(CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/remote/src/nested/retained.rs")),
                OpenOptions::default(),
                window,
                cx,
            )
        })
        .await
        .unwrap();
    cx.dispatch_action(CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });
    open_close_queried_buffer("deleted", 1, "deleted.rs", &workspace, cx).await;
    open_close_queried_buffer("root", 1, "root.rs", &workspace, cx).await;
    cx.run_until_parked();

    for path in [
        path!("/remote/src/root.rs"),
        path!("/remote/src/nested/deleted.rs"),
    ] {
        server_app_state
            .fs
            .remove_file(Path::new(path), RemoveOptions::default())
            .await
            .unwrap();
    }
    advance_worktree_update_refresh(cx);
    project.read_with(cx, |project, cx| {
        for path in [
            path!("/remote/src/root.rs"),
            path!("/remote/src/nested/deleted.rs"),
        ] {
            let path = project
                .project_path_for_absolute_path(Path::new(path), cx)
                .unwrap();
            assert!(project.entry_for_path(&path, cx).is_none());
        }
    });

    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |picker, cx| {
        assert_eq!(
            picker
                .delegate
                .matches
                .matches
                .iter()
                .filter_map(|entry| match entry {
                    Match::History { path, .. } => Some(path.absolute.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![
                PathBuf::from(path!("/remote/src/nested/retained.rs")),
                PathBuf::from(path!("/remote/external.rs")),
            ],
        );
        let external = picker.delegate.history_items.last().unwrap();
        assert!(
            project
                .read(cx)
                .worktree_for_id(external.project.worktree_id, cx)
                .is_none()
        );
    });

    simulate_input(cx, "deleted");
    picker.update(cx, |picker, _| {
        assert_matches!(
            picker.delegate.matches.matches.as_slice(),
            [Match::CreateNew(_)]
        );
    });
}

#[gpui::test]
async fn test_deleted_history_items_removed_while_picker_is_open(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "root.rs": "",
                "nested": {
                    "deleted.rs": "",
                    "retained.rs": "",
                },
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
    open_close_queried_buffer("retained", 1, "retained.rs", &workspace, cx).await;
    open_close_queried_buffer("deleted", 1, "deleted.rs", &workspace, cx).await;
    open_close_queried_buffer("root", 1, "root.rs", &workspace, cx).await;

    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 3);
        assert_match_selection(picker, 0, "root.rs");
    });
    cx.dispatch_action(SelectNext);
    app_state
        .fs
        .remove_file(Path::new(path!("/src/root.rs")), RemoveOptions::default())
        .await
        .unwrap();
    advance_worktree_update_refresh(cx);

    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 2);
        assert_match_selection(picker, 0, "deleted.rs");
        assert_match_at_position(picker, 1, "retained.rs");
    });

    simulate_input(cx, "rs");
    picker.update_in(cx, |picker, window, cx| {
        assert_match_at_position(picker, 0, "deleted.rs");
        picker.delegate.toggle_item_selected(0, window, cx);
        assert_eq!(picker.delegate.selected_item_count(), 1);
    });
    app_state
        .fs
        .remove_file(
            Path::new(path!("/src/nested/deleted.rs")),
            RemoveOptions::default(),
        )
        .await
        .unwrap();
    advance_worktree_update_refresh(cx);

    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 2);
        assert_match_selection(picker, 0, "retained.rs");
        assert_eq!(picker.delegate.selected_item_count(), 0);
        assert_matches!(picker.delegate.matches.get(0), Some(Match::History { .. }));
        assert_matches!(picker.delegate.matches.get(1), Some(Match::CreateNew(_)));
    });

    cx.dispatch_action(Cancel);
    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 1);
        assert_match_selection(picker, 0, "retained.rs");
    });
    cx.dispatch_action(Confirm);
    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "retained");
    app_state
        .fs
        .remove_file(
            Path::new(path!("/src/nested/retained.rs")),
            RemoveOptions::default(),
        )
        .await
        .unwrap();
    advance_worktree_update_refresh(cx);
    picker.update(cx, |picker, _| {
        assert!(picker.delegate.currently_opened_path.is_none());
        assert_matches!(
            picker.delegate.matches.matches.as_slice(),
            [Match::CreateNew(_)]
        );
    });
}

#[gpui::test]
async fn test_history_refresh_preserves_other_worktrees_and_excluded_files(
    cx: &mut TestAppContext,
) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "one": { "nested": { "file.rs": "" } },
                "two": { "nested": { "file.rs": "" } },
            }),
        )
        .await;
    let project = Project::test(
        app_state.fs.clone(),
        [path!("/root/one").as_ref(), path!("/root/two").as_ref()],
        cx,
    )
    .await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
    for path in [
        path!("/root/one/nested/file.rs"),
        path!("/root/two/nested/file.rs"),
    ] {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_abs_path(PathBuf::from(path), OpenOptions::default(), window, cx)
            })
            .await
            .unwrap();
        cx.dispatch_action(CloseActiveItem {
            save_intent: None,
            close_pinned: false,
        });
    }
    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |picker, _| assert_eq!(picker.delegate.matches.len(), 2));
    app_state
        .fs
        .remove_file(
            Path::new(path!("/root/one/nested/file.rs")),
            RemoveOptions::default(),
        )
        .await
        .unwrap();
    advance_worktree_update_refresh(cx);
    picker.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.delegate.matches.len(), 1);
        assert_eq!(
            picker.delegate.history_items[0].absolute,
            Path::new(path!("/root/two/nested/file.rs"))
        );
        picker.delegate.toggle_item_selected(0, window, cx);
    });

    cx.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(vec!["**/file.rs".to_string()]));
            });
        });
    });
    advance_worktree_update_refresh(cx);
    picker.update(cx, |picker, cx| {
        let retained_path = &picker.delegate.history_items[0];
        assert!(
            project
                .read(cx)
                .entry_for_path(&retained_path.project, cx)
                .is_none()
        );
        assert_eq!(picker.delegate.matches.len(), 1);
        assert_eq!(picker.delegate.selected_item_count(), 1);
        assert_eq!(
            retained_path.absolute,
            Path::new(path!("/root/two/nested/file.rs"))
        );
    });
}

#[gpui::test]
async fn test_search_results_refreshed_on_worktree_updates(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "lib.rs": "// Lib file",
                "main.rs": "// Bar file",
                "read.me": "// Readme file",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    // Initial state
    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "rs");
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_at_position(finder, 0, "lib.rs");
        assert_match_at_position(finder, 1, "main.rs");
        assert_match_at_position(finder, 2, "rs");
    });
    // Delete main.rs
    app_state
        .fs
        .remove_file("/src/main.rs".as_ref(), Default::default())
        .await
        .expect("unable to remove file");
    advance_worktree_update_refresh(cx);

    // main.rs is in not among search results anymore
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 2);
        assert_match_at_position(finder, 0, "lib.rs");
        assert_match_at_position(finder, 1, "rs");
    });

    // Create util.rs
    app_state
        .fs
        .create_file("/src/util.rs".as_ref(), Default::default())
        .await
        .expect("unable to create file");
    advance_worktree_update_refresh(cx);

    // util.rs is among search results
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_at_position(finder, 0, "lib.rs");
        assert_match_at_position(finder, 1, "util.rs");
        assert_match_at_position(finder, 2, "rs");
    });
}

#[gpui::test]
async fn test_worktree_entry_updates_are_coalesced(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "lib.rs": "// Lib file",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (picker, _, cx) = build_find_picker(project, cx);

    simulate_input(cx, "rs");
    let initial_search_count = picker.read_with(cx, |picker, _| picker.delegate.search_count);

    for filename in ["one.rs", "two.rs", "three.rs"] {
        app_state
            .fs
            .create_file(Path::new(&format!("/src/{filename}")), Default::default())
            .await
            .expect("unable to create file");
        cx.executor().advance_clock(FS_WATCH_LATENCY);
        cx.run_until_parked();
    }

    cx.executor()
        .advance_clock(WORKTREE_UPDATE_REFRESH_DEBOUNCE);
    cx.run_until_parked();

    picker.update(cx, |picker, _| {
        assert_eq!(
            picker.delegate.search_count,
            initial_search_count + 1,
            "bursty worktree entry updates should be coalesced into one search refresh"
        );
        assert_eq!(picker.delegate.matches.len(), 5);
    });
}

#[gpui::test]
async fn test_search_results_refreshed_on_standalone_file_creation(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "lib.rs": "// Lib file",
                "main.rs": "// Bar file",
                "read.me": "// Readme file",
            }),
        )
        .await;
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/test",
            json!({
                "new.rs": "// New file",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let window = cx.add_window({
        let project = project.clone();
        |window, cx| MultiWorkspace::test_new(project, window, cx)
    });
    let cx = VisualTestContext::from_window(*window, cx).into_mut();
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    cx.update(|_, cx| {
        open_paths(
            &[PathBuf::from(path!("/test/new.rs"))],
            app_state,
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|_, cx| cx.windows().len()), 1);

    // Verify the standalone file appears as a history match when filtered. Because new.rs IS the
    // currently-open file and skip_focus_for_active_in_search is enabled, confirming would skip
    // it. Close the finder without confirming and use CloseActiveItem to close the file instead.
    let initial_history = {
        let picker = open_file_picker(&workspace, cx);
        simulate_input(cx, "new");
        let history_items = picker.update(cx, |finder, _| {
            assert_eq!(
                finder.delegate.matches.len(),
                2, // 1 history match + 1 CreateNew
                "Unexpected number of matches found for query `new`, matches: {:?}",
                finder.delegate.matches
            );
            let entries = collect_search_matches(finder);
            assert_eq!(entries.history.len(), 1, "new.rs should be a history match");
            assert_eq!(
                entries.search.len(),
                0,
                "new.rs should not be a plain search match"
            );
            finder.delegate.history_items.clone()
        });
        cx.dispatch_action(Cancel);
        history_items
    };
    assert_eq!(
        initial_history.first().unwrap().absolute,
        PathBuf::from(path!("/test/new.rs")),
        "Should show 1st opened item in the history when opening the 2nd item"
    );

    cx.dispatch_action(CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });
    cx.run_until_parked();

    let history_after_first = open_close_queried_buffer("lib", 1, "lib.rs", &workspace, cx).await;
    assert_eq!(
        history_after_first.first().unwrap().absolute,
        PathBuf::from(path!("/test/new.rs")),
        "Should show 1st opened item in the history when opening the 2nd item"
    );
}

#[gpui::test]
async fn test_search_results_refreshed_on_adding_and_removing_worktrees(
    cx: &mut gpui::TestAppContext,
) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/test",
            json!({
                "project_1": {
                    "bar.rs": "// Bar file",
                    "lib.rs": "// Lib file",
                },
                "project_2": {
                    "Cargo.toml": "// Cargo file",
                    "main.rs": "// Main file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), ["/test/project_1".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let worktree_1_id = project.update(cx, |project, cx| {
        let worktree = project.worktrees(cx).last().expect("worktree not found");
        worktree.read(cx).id()
    });

    // Initial state
    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "rs");
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_at_position(finder, 0, "bar.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "rs");
    });

    // Add new worktree
    project
        .update(cx, |project, cx| {
            project
                .find_or_create_worktree("/test/project_2", true, cx)
                .into_future()
        })
        .await
        .expect("unable to create workdir");
    advance_worktree_update_refresh(cx);

    // main.rs is among search results
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 4);
        assert_match_at_position(finder, 0, "bar.rs");
        assert_match_at_position(finder, 1, "lib.rs");
        assert_match_at_position(finder, 2, "main.rs");
        assert_match_at_position(finder, 3, "rs");
    });

    // Remove the first worktree
    project.update(cx, |project, cx| {
        project.remove_worktree(worktree_1_id, cx);
    });
    cx.executor().advance_clock(FS_WATCH_LATENCY);

    // Files from the first worktree are not in the search results anymore
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 2);
        assert_match_at_position(finder, 0, "main.rs");
        assert_match_at_position(finder, 1, "rs");
    });
}

#[gpui::test]
async fn test_history_items_uniqueness_for_multiple_worktree_open_all_files(
    cx: &mut TestAppContext,
) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/repo1"),
            json!({
                "package.json": r#"{"name": "repo1"}"#,
                "src": {
                    "index.js": "// Repo 1 index",
                }
            }),
        )
        .await;

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/repo2"),
            json!({
                "package.json": r#"{"name": "repo2"}"#,
                "src": {
                    "index.js": "// Repo 2 index",
                }
            }),
        )
        .await;

    let project = Project::test(
        app_state.fs.clone(),
        [path!("/repo1").as_ref(), path!("/repo2").as_ref()],
        cx,
    )
    .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let (worktree_id1, worktree_id2) = cx.read(|cx| {
        let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
        (worktrees[0].read(cx).id(), worktrees[1].read(cx).id())
    });

    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(
                ProjectPath {
                    worktree_id: worktree_id1,
                    path: rel_path("package.json").into(),
                },
                None,
                true,
                window,
                cx,
            )
        })
        .await
        .unwrap();

    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(
                ProjectPath {
                    worktree_id: worktree_id2,
                    path: rel_path("package.json").into(),
                },
                None,
                true,
                window,
                cx,
            )
        })
        .await
        .unwrap();

    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });

    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "package.json");

    picker.update(cx, |finder, _| {
        let matches = &finder.delegate.matches.matches;

        assert_eq!(
            matches.len(),
            2,
            "Expected 1 history match + 1 search matches, but got {} matches: {:?}",
            matches.len(),
            matches
        );

        assert_matches!(matches[0], Match::History { .. });

        let search_matches = collect_search_matches(finder);
        assert_eq!(
            search_matches.history.len(),
            2,
            "Should have exactly 2 history match"
        );
        assert_eq!(
            search_matches.search.len(),
            0,
            "Should have exactly 0 search match (because we already opened the 2 package.json)"
        );

        if let Match::History { path, panel_match } = &matches[0] {
            assert_eq!(path.project.worktree_id, worktree_id2);
            assert_eq!(path.project.path.as_ref(), rel_path("package.json"));
            let panel_match = panel_match.as_ref().unwrap();
            assert_eq!(panel_match.0.path_prefix, rel_path("repo2").into());
            assert_eq!(panel_match.0.path, rel_path("package.json").into());
            assert_eq!(
                panel_match.0.positions,
                vec![6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17]
            );
        }

        if let Match::History { path, panel_match } = &matches[1] {
            assert_eq!(path.project.worktree_id, worktree_id1);
            assert_eq!(path.project.path.as_ref(), rel_path("package.json"));
            let panel_match = panel_match.as_ref().unwrap();
            assert_eq!(panel_match.0.path_prefix, rel_path("repo1").into());
            assert_eq!(panel_match.0.path, rel_path("package.json").into());
            assert_eq!(
                panel_match.0.positions,
                vec![6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17]
            );
        }
    });
}

#[gpui::test]
async fn test_selected_match_stays_selected_after_matches_refreshed(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state.fs.as_fake().insert_tree("/src", json!({})).await;

    app_state
        .fs
        .create_dir("/src/even".as_ref())
        .await
        .expect("unable to create dir");

    let initial_files_num = 5;
    for i in 0..initial_files_num {
        let filename = format!("/src/even/file_{}.txt", 10 + i);
        app_state
            .fs
            .create_file(Path::new(&filename), Default::default())
            .await
            .expect("unable to create file");
    }

    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    // Initial state
    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "file");
    let selected_index = 3;
    // Checking only the filename, not the whole path
    let selected_file = format!("file_{}.txt", 10 + selected_index);
    // Select even/file_13.txt
    for _ in 0..selected_index {
        cx.dispatch_action(SelectNext);
    }

    picker.update(cx, |finder, _| {
        assert_match_selection(finder, selected_index, &selected_file)
    });

    // Add more matches to the search results
    let files_to_add = 10;
    for i in 0..files_to_add {
        let filename = format!("/src/file_{}.txt", 20 + i);
        app_state
            .fs
            .create_file(Path::new(&filename), Default::default())
            .await
            .expect("unable to create file");
        // Wait for each file system event to be observed before adding the next.
        cx.executor().advance_clock(FS_WATCH_LATENCY);
        cx.run_until_parked();
    }

    cx.executor()
        .advance_clock(WORKTREE_UPDATE_REFRESH_DEBOUNCE);
    cx.run_until_parked();

    // file_13.txt is still selected
    picker.update(cx, |finder, _| {
        let expected_selected_index = selected_index + files_to_add;
        assert_match_selection(finder, expected_selected_index, &selected_file);
    });
}

#[gpui::test]
async fn test_first_match_selected_if_previous_one_is_not_in_the_match_list(
    cx: &mut gpui::TestAppContext,
) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "file_1.txt": "// file_1",
                "file_2.txt": "// file_2",
                "file_3.txt": "// file_3",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    // Initial state
    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "file");
    // Select even/file_2.txt
    cx.dispatch_action(SelectNext);

    // Remove the selected entry
    app_state
        .fs
        .remove_file("/src/file_2.txt".as_ref(), Default::default())
        .await
        .expect("unable to remove file");
    advance_worktree_update_refresh(cx);

    // file_1.txt is now selected
    picker.update(cx, |finder, _| {
        assert_match_selection(finder, 0, "file_1.txt");
    });
}

#[gpui::test]
async fn test_keeps_file_finder_open_after_modifier_keys_release(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/test"),
            json!({
                "1.txt": "// One",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/test").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("1", 1, "1.txt", &workspace, cx).await;

    cx.simulate_modifiers_change(cx.read(Modifiers::secondary_key));
    open_file_picker(&workspace, cx);

    cx.simulate_modifiers_change(Modifiers::none());
    active_file_picker(&workspace, cx);
}

#[gpui::test]
async fn test_opens_file_on_modifier_keys_release(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/test"),
            json!({
                "1.txt": "// One",
                "2.txt": "// Two",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/test").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("1", 1, "1.txt", &workspace, cx).await;
    open_queried_buffer("2", 1, "2.txt", &workspace, cx).await;

    cx.simulate_modifiers_change(cx.read(Modifiers::secondary_key));
    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 2);
        assert_match_selection(finder, 0, "2.txt");
        assert_match_at_position(finder, 1, "1.txt");
    });

    cx.dispatch_action(SelectNext);
    cx.simulate_modifiers_change(Modifiers::none());
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(active_editor.read(cx).title(cx), "1.txt");
    });
}

#[gpui::test]
async fn test_switches_between_release_norelease_modes_on_forward_nav(
    cx: &mut gpui::TestAppContext,
) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/test"),
            json!({
                "1.txt": "// One",
                "2.txt": "// Two",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/test").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("1", 1, "1.txt", &workspace, cx).await;
    open_queried_buffer("2", 1, "2.txt", &workspace, cx).await;

    // Open with a shortcut
    cx.simulate_modifiers_change(cx.read(Modifiers::secondary_key));
    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 2);
        assert_match_selection(finder, 0, "2.txt");
        assert_match_at_position(finder, 1, "1.txt");
    });

    // Switch to navigating with other shortcuts
    // Don't open file on modifiers release
    cx.simulate_modifiers_change(Modifiers::control());
    cx.dispatch_action(SelectNext);
    cx.simulate_modifiers_change(Modifiers::none());
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 2);
        assert_match_at_position(finder, 0, "2.txt");
        assert_match_selection(finder, 1, "1.txt");
    });

    // Back to navigation with initial shortcut
    // Open file on modifiers release
    cx.simulate_modifiers_change(cx.read(Modifiers::secondary_key));
    cx.dispatch_action(ToggleFileFinder::default());
    cx.simulate_modifiers_change(Modifiers::none());
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(active_editor.read(cx).title(cx), "2.txt");
    });
}

#[gpui::test]
async fn test_switches_between_release_norelease_modes_on_backward_nav(
    cx: &mut gpui::TestAppContext,
) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/test"),
            json!({
                "1.txt": "// One",
                "2.txt": "// Two",
                "3.txt": "// Three"
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/test").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("1", 1, "1.txt", &workspace, cx).await;
    open_queried_buffer("2", 1, "2.txt", &workspace, cx).await;
    open_queried_buffer("3", 1, "3.txt", &workspace, cx).await;

    // Open with a shortcut
    cx.simulate_modifiers_change(cx.read(Modifiers::secondary_key));
    let picker = open_file_picker(&workspace, cx);
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_selection(finder, 0, "3.txt");
        assert_match_at_position(finder, 1, "2.txt");
        assert_match_at_position(finder, 2, "1.txt");
    });

    // Switch to navigating with other shortcuts
    // Don't open file on modifiers release
    cx.simulate_modifiers_change(Modifiers::control());
    cx.dispatch_action(menu::SelectPrevious);
    cx.simulate_modifiers_change(Modifiers::none());
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 3);
        assert_match_at_position(finder, 0, "3.txt");
        assert_match_at_position(finder, 1, "2.txt");
        assert_match_selection(finder, 2, "1.txt");
    });

    // Back to navigation with initial shortcut
    // Open file on modifiers release
    cx.simulate_modifiers_change(cx.read(Modifiers::secondary_key));
    cx.dispatch_action(SelectPrevious); // <-- File Finder's SelectPrevious, not menu's
    cx.simulate_modifiers_change(Modifiers::none());
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(active_editor.read(cx).title(cx), "3.txt");
    });
}

#[gpui::test]
async fn test_extending_modifiers_does_not_confirm_selection(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/test"),
            json!({
                "1.txt": "// One",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/test").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("1", 1, "1.txt", &workspace, cx).await;

    cx.simulate_modifiers_change(cx.read(Modifiers::secondary_key));
    open_file_picker(&workspace, cx);

    cx.simulate_modifiers_change(Modifiers::command_shift());
    active_file_picker(&workspace, cx);
}

#[gpui::test]
async fn test_repeat_toggle_action(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/test",
            json!({
                "00.txt": "",
                "01.txt": "",
                "02.txt": "",
                "03.txt": "",
                "04.txt": "",
                "05.txt": "",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), ["/test".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    cx.dispatch_action(ToggleFileFinder::default());
    let picker = active_file_picker(&workspace, cx);

    picker.update_in(cx, |picker, window, cx| {
        picker.update_matches(".txt".to_string(), window, cx)
    });

    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();

    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 7);
        assert_eq!(picker.delegate.selected_index, 0);
    });

    // When toggling repeatedly, the picker scrolls to reveal the selected item.
    cx.dispatch_action(ToggleFileFinder::default());
    cx.dispatch_action(ToggleFileFinder::default());
    cx.dispatch_action(ToggleFileFinder::default());

    cx.run_until_parked();

    picker.update(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 7);
        assert_eq!(picker.delegate.selected_index, 3);
    });
}

#[gpui::test]
async fn test_open_without_dismiss_keeps_finder_open(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "file1.txt": "content1",
                    "file2.txt": "content2",
                    "file3.txt": "content3",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, workspace, cx) = build_find_picker(project, cx);

    simulate_input(cx, "file");
    picker.update(cx, |picker, _| {
        assert!(
            picker.delegate.matches.len() >= 3,
            "Expected at least 3 matches for 'file', got {}",
            picker.delegate.matches.len()
        );
    });

    cx.dispatch_action(OpenWithoutDismiss);
    cx.run_until_parked();

    // Finder must still be visible after opening a file without dismiss.
    workspace.update(cx, |workspace, cx| {
        assert!(
            workspace.active_modal::<FileFinder>(cx).is_some(),
            "File finder should remain open after OpenWithoutDismiss"
        );
    });

    // Exactly one file was opened in the pane.
    cx.read(|cx| {
        let items: Vec<_> = workspace.read(cx).active_pane().read(cx).items().collect();
        assert_eq!(items.len(), 1, "One file should be open in the pane");
    });

    // The search query and results are preserved so the user can continue browsing.
    picker.update(cx, |picker, _| {
        assert!(
            picker.delegate.matches.len() >= 3,
            "Search results should remain unchanged after OpenWithoutDismiss"
        );
    });
}

#[gpui::test]
async fn test_open_without_dismiss_opens_multiple_files(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "alpha.txt": "alpha",
                    "beta.txt": "beta",
                    "gamma.txt": "gamma",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (_picker, workspace, cx) = build_find_picker(project, cx);

    simulate_input(cx, "a");

    // Open the first match and stay in the finder.
    cx.dispatch_action(OpenWithoutDismiss);
    cx.run_until_parked();

    workspace.update(cx, |workspace, cx| {
        assert!(
            workspace.active_modal::<FileFinder>(cx).is_some(),
            "Finder should remain open after first OpenWithoutDismiss"
        );
    });
    cx.read(|cx| {
        let pane = workspace.read(cx).active_pane().read(cx);
        assert_eq!(
            pane.items().count(),
            1,
            "One file open after first OpenWithoutDismiss"
        );
    });

    // Navigate to the next result and open it too.
    cx.dispatch_action(SelectNext);
    cx.dispatch_action(OpenWithoutDismiss);
    cx.run_until_parked();

    workspace.update(cx, |workspace, cx| {
        assert!(
            workspace.active_modal::<FileFinder>(cx).is_some(),
            "Finder should remain open after second OpenWithoutDismiss"
        );
    });
    cx.read(|cx| {
        let pane = workspace.read(cx).active_pane().read(cx);
        assert_eq!(
            pane.items().count(),
            2,
            "Two files open after second OpenWithoutDismiss"
        );
        // The second opened file should now be the active tab.
        let active_index = pane.active_item_index();
        assert_eq!(active_index, 1, "Second file should be the active tab");
    });
}

#[gpui::test]
async fn test_open_without_dismiss_then_confirm_closes_finder(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "first.txt": "first",
                    "second.txt": "second",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, workspace, cx) = build_find_picker(project, cx);

    simulate_input(cx, "t");
    picker.update(cx, |picker, _| {
        assert!(picker.delegate.matches.len() >= 2);
    });

    // Open first file, keep finder open.
    cx.dispatch_action(OpenWithoutDismiss);
    cx.run_until_parked();

    workspace.update(cx, |workspace, cx| {
        assert!(workspace.active_modal::<FileFinder>(cx).is_some());
    });

    // Navigate to the next match and confirm normally — this should close the finder.
    cx.dispatch_action(SelectNext);
    cx.dispatch_action(Confirm);
    cx.run_until_parked();

    workspace.update(cx, |workspace, cx| {
        assert!(
            workspace.active_modal::<FileFinder>(cx).is_none(),
            "Finder should be closed after regular Confirm"
        );
    });

    // Two files were opened in total, with the confirmed one now active.
    cx.read(|cx| {
        let pane = workspace.read(cx).active_pane().read(cx);
        assert_eq!(pane.items().count(), 2, "Two files should be open total");
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        let title = active_editor.read(cx).title(cx);
        assert!(
            title == "second.txt" || title == "first.txt",
            "Active editor should be one of the opened files, got: {title}"
        );
    });
}

#[gpui::test]
async fn test_reopen_with_preview_keeps_results_width(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({ "a.txt": "", "b.txt": "" }))
        .await;
    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, workspace, cx) = build_find_picker(project, cx);

    cx.dispatch_action(picker::SetPreviewRight);
    cx.run_until_parked();
    let in_session_width = picker.update_in(cx, |picker, window, _| picker.results_width(window));

    cx.dispatch_action(Cancel);
    cx.run_until_parked();

    let picker = open_file_picker(&workspace, cx);
    cx.run_until_parked();
    let reopened_width = picker.update_in(cx, |picker, window, _| picker.results_width(window));

    assert_eq!(
        in_session_width, reopened_width,
        "reopening with the side preview must keep the same results width as the in-session toggle"
    );

    // The preview layout is persisted in the key-value store, and tests in a
    // process share one in-memory fallback store (no per-App `AppDatabase` is
    // set in tests, so `AppDatabase::global` falls back to the shared static).
    // Reset to the default layout so this write doesn't leak into other tests.
    cx.dispatch_action(picker::SetPreviewHidden);
    cx.run_until_parked();
}

async fn open_close_queried_buffer(
    input: &str,
    expected_matches: usize,
    expected_editor_title: &str,
    workspace: &Entity<Workspace>,
    cx: &mut gpui::VisualTestContext,
) -> Vec<FoundPath> {
    let history_items = open_queried_buffer(
        input,
        expected_matches,
        expected_editor_title,
        workspace,
        cx,
    )
    .await;

    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });

    history_items
}

async fn open_queried_buffer(
    input: &str,
    expected_matches: usize,
    expected_editor_title: &str,
    workspace: &Entity<Workspace>,
    cx: &mut gpui::VisualTestContext,
) -> Vec<FoundPath> {
    let picker = open_file_picker(workspace, cx);
    simulate_input(cx, input);

    let history_items = picker.update(cx, |finder, _| {
        assert_eq!(
            finder.delegate.matches.len(),
            expected_matches + 1, // +1 from CreateNew option
            "Unexpected number of matches found for query `{input}`, matches: {:?}",
            finder.delegate.matches
        );
        finder.delegate.history_items.clone()
    });

    cx.dispatch_action(Confirm);
    // Opening the buffer can trigger worktree updates that schedule a debounced
    // refresh; advance past it so a deferred confirm (confirm_on_update) runs.
    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();

    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        let active_editor_title = active_editor.read(cx).title(cx);
        assert_eq!(
            expected_editor_title, active_editor_title,
            "Unexpected editor title for query `{input}`"
        );
    });

    history_items
}

pub(crate) fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
    cx.update(|cx| {
        let state = AppState::test(cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        super::init(cx);
        editor::init(cx);
        state
    })
}

fn test_path_position(test_str: &str) -> FileSearchQuery {
    parse_file_search_query(test_str)
}

fn build_find_picker(
    project: Entity<Project>,
    cx: &mut TestAppContext,
) -> (
    Entity<Picker<FileFinderDelegate>>,
    Entity<Workspace>,
    &mut VisualTestContext,
) {
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let picker = open_file_picker(&workspace, cx);
    (picker, workspace, cx)
}

#[track_caller]
pub(crate) fn open_file_picker(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Entity<Picker<FileFinderDelegate>> {
    cx.dispatch_action(ToggleFileFinder {
        separate_history: true,
        include_ignored: None,
    });
    active_file_picker(workspace, cx)
}

/// Type `input` into the file finder and then let the debounced search run.
///
/// `update_matches` delays the actual search by [`SEARCH_DEBOUNCE`] (see its
/// doc comment), and `run_until_parked` does not advance the clock, so tests
/// must move time forward for the search to execute.
fn simulate_input(cx: &mut VisualTestContext, input: &str) {
    cx.simulate_input(input);
    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();
}

fn bind_default_keymap(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let asset = if cfg!(target_os = "macos") {
            "keymaps/default-macos.json"
        } else if cfg!(target_os = "windows") {
            "keymaps/default-windows.json"
        } else {
            "keymaps/default-linux.json"
        };
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(asset, cx).unwrap();
        cx.bind_keys(bindings);
    });
}

async fn search_file_paths(
    picker: &Entity<Picker<FileFinderDelegate>>,
    query: &str,
    cx: &mut VisualTestContext,
) -> Vec<Option<PathBuf>> {
    picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
    cx.run_until_parked();
    cx.condition(picker, |picker, _| {
        !picker
            .delegate
            .search_in_flight
            .load(atomic::Ordering::Relaxed)
    })
    .await;
    cx.run_until_parked();
    picker.read_with(cx, |picker, cx| {
        picker
            .delegate
            .matches
            .matches
            .iter()
            .map(|entry| entry.abs_path(&picker.delegate.project, cx))
            .collect()
    })
}

fn advance_worktree_update_refresh(cx: &mut VisualTestContext) {
    cx.executor()
        .advance_clock(FS_WATCH_LATENCY + WORKTREE_UPDATE_REFRESH_DEBOUNCE);
    cx.run_until_parked();
}

#[track_caller]
pub(crate) fn active_file_picker(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Entity<Picker<FileFinderDelegate>> {
    workspace.update(cx, |workspace, cx| {
        workspace
            .active_modal::<FileFinder>(cx)
            .expect("file finder is not open")
            .read(cx)
            .picker
            .clone()
    })
}

#[derive(Debug, Default)]
struct SearchEntries {
    history: Vec<Arc<RelPath>>,
    history_found_paths: Vec<FoundPath>,
    search: Vec<Arc<RelPath>>,
    search_matches: Vec<PathMatch>,
    absolute: Vec<PathBuf>,
}

impl SearchEntries {
    #[track_caller]
    fn search_paths_only(self) -> Vec<Arc<RelPath>> {
        assert_eq!(self.absolute, Vec::<PathBuf>::new());
        assert!(
            self.history.is_empty(),
            "Should have no history matches, but got: {:?}",
            self.history
        );
        self.search
    }

    #[track_caller]
    fn search_matches_only(self) -> Vec<PathMatch> {
        assert_eq!(self.absolute, Vec::<PathBuf>::new());
        assert!(
            self.history.is_empty(),
            "Should have no history matches, but got: {:?}",
            self.history
        );
        self.search_matches
    }
}

fn collect_search_matches(picker: &Picker<FileFinderDelegate>) -> SearchEntries {
    let mut search_entries = SearchEntries::default();
    for m in &picker.delegate.matches.matches {
        match m {
            Match::History {
                path: history_path,
                panel_match: path_match,
            } => {
                if let Some(path_match) = path_match.as_ref() {
                    search_entries
                        .history
                        .push(path_match.0.path_prefix.join(&path_match.0.path).into());
                } else {
                    // This occurs when the query is empty and we show history matches
                    // that are outside the project.
                    panic!("currently not exercised in tests");
                }
                search_entries
                    .history_found_paths
                    .push(history_path.clone());
            }
            Match::Search(path_match) => {
                search_entries
                    .search
                    .push(path_match.0.path_prefix.join(&path_match.0.path).into());
                search_entries.search_matches.push(path_match.0.clone());
            }
            Match::Absolute(path) => search_entries.absolute.push(path.clone()),
            Match::CreateNew(_) => {}
            Match::Channel { .. } => {}
        }
    }
    search_entries
}

#[cfg(test)]
fn select_range_in_active_editor(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    range: Range<Point>,
) {
    let editor = cx.read(|cx| workspace.read(cx).active_item_as::<Editor>(cx).unwrap());
    editor.update_in(cx, |editor, window, cx| {
        editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
            s.select_ranges([range]);
        });
    });
}

#[gpui::test]
async fn test_seed_query_from_editor_selection(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        let settings = *FileFinderSettings::get_global(cx);
        FileFinderSettings::override_global(
            FileFinderSettings {
                prefill_query_from_selection: true,
                ..settings
            },
            cx,
        );
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "the_quick.rs": "quick brown",
                "unrelated.rs": "",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("the_quick", 1, "the_quick.rs", &workspace, cx).await;
    select_range_in_active_editor(&workspace, cx, Point::new(0, 0)..Point::new(0, 5));

    // The finder opens pre-filled with the selection and searches for it.
    cx.dispatch_action(ToggleFileFinder {
        separate_history: true,
        include_ignored: None,
    });
    let picker = active_file_picker(&workspace, cx);
    assert_eq!(picker.read_with(cx, |picker, cx| picker.query(cx)), "quick");

    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();
    picker.update(cx, |finder, _| {
        assert_match_at_position(finder, 0, "the_quick.rs");
    });
}

#[gpui::test]
async fn test_no_seed_query_without_selection(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        let settings = *FileFinderSettings::get_global(cx);
        FileFinderSettings::override_global(
            FileFinderSettings {
                prefill_query_from_selection: true,
                ..settings
            },
            cx,
        );
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "the_quick.rs": "quick brown",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("the_quick", 1, "the_quick.rs", &workspace, cx).await;

    // Without a selection the finder opens in history mode.
    cx.dispatch_action(ToggleFileFinder {
        separate_history: true,
        include_ignored: None,
    });
    let picker = active_file_picker(&workspace, cx);
    assert_eq!(picker.read_with(cx, |picker, cx| picker.query(cx)), "");
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 1);
        assert_match_at_position(finder, 0, "the_quick.rs");
    });
}

#[gpui::test]
async fn test_seed_query_flattens_multiline_selection(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        let settings = *FileFinderSettings::get_global(cx);
        FileFinderSettings::override_global(
            FileFinderSettings {
                prefill_query_from_selection: true,
                ..settings
            },
            cx,
        );
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "words.rs": "alpha beta\ngamma delta\n",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("words", 1, "words.rs", &workspace, cx).await;
    select_range_in_active_editor(&workspace, cx, Point::new(0, 0)..Point::new(1, 11));

    cx.dispatch_action(ToggleFileFinder {
        separate_history: true,
        include_ignored: None,
    });
    let picker = active_file_picker(&workspace, cx);
    assert_eq!(
        picker.read_with(cx, |picker, cx| picker.query(cx)),
        "alpha beta gamma delta"
    );

    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();
}

#[gpui::test]
async fn test_no_seed_query_when_setting_disabled(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        let settings = *FileFinderSettings::get_global(cx);
        FileFinderSettings::override_global(
            FileFinderSettings {
                prefill_query_from_selection: false,
                ..settings
            },
            cx,
        );
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "the_quick.rs": "quick brown",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_queried_buffer("the_quick", 1, "the_quick.rs", &workspace, cx).await;
    select_range_in_active_editor(&workspace, cx, Point::new(0, 0)..Point::new(0, 5));

    cx.dispatch_action(ToggleFileFinder {
        separate_history: true,
        include_ignored: None,
    });
    let picker = active_file_picker(&workspace, cx);
    assert_eq!(picker.read_with(cx, |picker, cx| picker.query(cx)), "");
    picker.update(cx, |finder, _| {
        assert_eq!(finder.delegate.matches.len(), 1);
        assert_match_at_position(finder, 0, "the_quick.rs");
    });
}

#[test]
fn test_sanitize_file_query() {
    assert_eq!(
        sanitize_file_query("  the   quick\nbrown fox\ttabs ").as_deref(),
        Some("the quick brown fox tabs")
    );
    assert_eq!(sanitize_file_query("").as_deref(), None);
    assert_eq!(sanitize_file_query("  \n\t ").as_deref(), None);
    let long_selection = "a".repeat(MAX_SEED_QUERY_LENGTH + 1);
    assert_eq!(
        sanitize_file_query(&long_selection)
            .unwrap()
            .chars()
            .count(),
        MAX_SEED_QUERY_LENGTH
    );
}

#[track_caller]
fn assert_match_selection(
    finder: &Picker<FileFinderDelegate>,
    expected_selection_index: usize,
    expected_file_name: &str,
) {
    assert_eq!(
        finder.delegate.selected_index(),
        expected_selection_index,
        "Match is not selected"
    );
    assert_match_at_position(finder, expected_selection_index, expected_file_name);
}

#[track_caller]
fn assert_match_at_position(
    finder: &Picker<FileFinderDelegate>,
    match_index: usize,
    expected_file_name: &str,
) {
    let match_item = finder
        .delegate
        .matches
        .get(match_index)
        .unwrap_or_else(|| panic!("Finder has no match for index {match_index}"));
    let match_file_name = match &match_item {
        Match::History { path, .. } => path.absolute.file_name().and_then(|s| s.to_str()),
        Match::Search(path_match) => path_match.0.path.file_name(),
        Match::Absolute(path) => path.file_name().and_then(|name| name.to_str()),
        Match::CreateNew(project_path) => project_path.path.file_name(),
        Match::Channel { channel_name, .. } => Some(channel_name.as_str()),
    }
    .unwrap();
    assert_eq!(match_file_name, expected_file_name);
}

#[gpui::test]
async fn test_filename_precedence(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "layout": {
                    "app.css": "",
                    "app.d.ts": "",
                    "app.html": "",
                    "+page.svelte": "",
                },
                "routes": {
                    "+layout.svelte": "",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (picker, _, cx) = build_find_picker(project, cx);

    simulate_input(cx, "layout");

    picker.update(cx, |finder, _| {
        let search_matches = collect_search_matches(finder).search_paths_only();

        assert_eq!(
            search_matches,
            vec![
                rel_path("routes/+layout.svelte").into(),
                rel_path("layout/app.css").into(),
                rel_path("layout/app.d.ts").into(),
                rel_path("layout/app.html").into(),
                rel_path("layout/+page.svelte").into(),
            ],
            "File with 'layout' in filename should be prioritized over files in 'layout' directory"
        );
    });
}

#[gpui::test]
async fn test_paths_with_starting_slash(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "file1.txt": "",
                    "b": {
                        "file2.txt": "",
                    },
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, workspace, cx) = build_find_picker(project, cx);

    let matching_abs_path = "/file1.txt".to_string();
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .update_matches(matching_abs_path, window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        assert_eq!(
            collect_search_matches(picker).search_paths_only(),
            vec![rel_path("a/file1.txt").into()],
            "Relative path starting with slash should match"
        )
    });
    cx.dispatch_action(SelectNext);
    cx.dispatch_action(Confirm);
    cx.read(|cx| {
        let active_editor = workspace.read(cx).active_item_as::<Editor>(cx).unwrap();
        assert_eq!(active_editor.read(cx).title(cx), "file1.txt");
    });
}

#[gpui::test]
async fn test_clear_navigation_history(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/src"),
            json!({
                "test": {
                    "first.rs": "// First file",
                    "second.rs": "// Second file",
                    "third.rs": "// Third file",
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/src").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    workspace.update_in(cx, |_workspace, window, cx| window.focused(cx));

    // Open some files to generate navigation history
    open_close_queried_buffer("fir", 1, "first.rs", &workspace, cx).await;
    open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;
    let history_before_clear =
        open_close_queried_buffer("thi", 1, "third.rs", &workspace, cx).await;

    assert_eq!(
        history_before_clear.len(),
        2,
        "Should have history items before clearing"
    );

    // Verify that file finder shows history items
    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "fir");
    picker.update(cx, |finder, _| {
        let matches = collect_search_matches(finder);
        assert!(
            !matches.history.is_empty(),
            "File finder should show history items before clearing"
        );
    });
    workspace.update_in(cx, |_, window, cx| {
        window.dispatch_action(menu::Cancel.boxed_clone(), cx);
    });

    // Verify navigation state before clear
    workspace.update(cx, |workspace, cx| {
        let pane = workspace.active_pane();
        pane.read(cx).can_navigate_backward()
    });

    // Clear navigation history
    cx.dispatch_action(workspace::ClearNavigationHistory);

    // Verify that navigation is disabled immediately after clear
    workspace.update(cx, |workspace, cx| {
        let pane = workspace.active_pane();
        assert!(
            !pane.read(cx).can_navigate_backward(),
            "Should not be able to navigate backward after clearing history"
        );
        assert!(
            !pane.read(cx).can_navigate_forward(),
            "Should not be able to navigate forward after clearing history"
        );
    });

    // Verify that file finder no longer shows history items
    let picker = open_file_picker(&workspace, cx);
    simulate_input(cx, "fir");
    picker.update(cx, |finder, _| {
        let matches = collect_search_matches(finder);
        assert!(
            matches.history.is_empty(),
            "File finder should not show history items after clearing"
        );
    });
    workspace.update_in(cx, |_, window, cx| {
        window.dispatch_action(menu::Cancel.boxed_clone(), cx);
    });

    // Verify history is empty by opening a new file
    // (this should not show any previous history)
    let history_after_clear =
        open_close_queried_buffer("sec", 1, "second.rs", &workspace, cx).await;
    assert_eq!(
        history_after_clear.len(),
        0,
        "Should have no history items after clearing"
    );
}

#[gpui::test]
async fn test_order_independent_search(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "internal": {
                    "auth": {
                        "login.rs": "",
                    }
                }
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (picker, _, cx) = build_find_picker(project, cx);

    // forward order
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("auth internal"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker).search_matches_only();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path.as_unix_str(), "internal/auth/login.rs");
    });

    // reverse order should give same result
    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("internal auth"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker).search_matches_only();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path.as_unix_str(), "internal/auth/login.rs");
    });
}

#[gpui::test]
async fn test_filename_preferred_over_directory_match(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "crates": {
                    "settings_ui": {
                        "src": {
                            "pages": {
                                "audio_test_window.rs": "",
                                "audio_input_output_setup.rs": "",
                            }
                        }
                    },
                    "audio": {
                        "src": {
                            "audio_settings.rs": "",
                        }
                    }
                }
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (picker, _, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("settings audio"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker).search_matches_only();
        assert!(!matches.is_empty(),);
        assert_eq!(
            matches[0].path.as_unix_str(),
            "crates/audio/src/audio_settings.rs"
        );
    });
}

#[gpui::test]
async fn test_start_of_word_preferred_over_scattered_match(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "crates": {
                    "livekit_client": {
                        "src": {
                            "livekit_client": {
                                "playback.rs": "",
                            }
                        }
                    },
                    "vim": {
                        "test_data": {
                            "test_record_replay_interleaved.json": "",
                        }
                    }
                }
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (picker, _, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("live pla"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker).search_matches_only();
        assert!(!matches.is_empty(),);
        assert_eq!(
            matches[0].path.as_unix_str(),
            "crates/livekit_client/src/livekit_client/playback.rs",
        );
    });
}

#[gpui::test]
async fn test_exact_filename_stem_preferred(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "assets": {
                    "icons": {
                        "file_icons": {
                            "nix.svg": "",
                        }
                    }
                },
                "crates": {
                    "zed": {
                        "resources": {
                            "app-icon-nightly@2x.png": "",
                            "app-icon-preview@2x.png": "",
                        }
                    }
                }
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (picker, _, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("nix icon"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker).search_matches_only();
        assert!(!matches.is_empty(),);
        assert_eq!(
            matches[0].path.as_unix_str(),
            "assets/icons/file_icons/nix.svg",
        );
    });
}

#[gpui::test]
async fn test_exact_filename_with_directory_token(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            "/src",
            json!({
                "crates": {
                    "agent_servers": {
                        "src": {
                            "acp.rs": "",
                            "agent_server.rs": "",
                            "custom.rs": "",
                        }
                    }
                }
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), ["/src".as_ref()], cx).await;
    let (picker, _, cx) = build_find_picker(project, cx);

    picker
        .update_in(cx, |picker, window, cx| {
            picker
                .delegate
                .spawn_search(test_path_position("acp server"), window, cx)
        })
        .await;
    picker.update(cx, |picker, _| {
        let matches = collect_search_matches(picker).search_matches_only();
        assert!(!matches.is_empty(),);
        assert_eq!(
            matches[0].path.as_unix_str(),
            "crates/agent_servers/src/acp.rs",
        );
    });
}

#[gpui::test]
async fn test_hover_does_not_set_has_changed_selected_index(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a.rs": "",
                "b.rs": "",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    open_close_queried_buffer("a", 1, "a.rs", &workspace, cx).await;
    open_close_queried_buffer("b", 1, "b.rs", &workspace, cx).await;

    let picker = open_file_picker(&workspace, cx);

    picker.update(cx, |picker, _| {
        assert!(
            picker.delegate.matches.len() >= 2,
            "need at least 2 matches"
        );
    });

    picker.update_in(cx, |picker, window, cx| {
        picker.set_hovered_index(1, window, cx);
    });

    picker.update(cx, |picker, _| {
        assert!(
            !picker.delegate.has_changed_selected_index,
            "hover should not set `has_changed_selected_index`"
        );
        assert_eq!(
            picker.delegate.selected_index(),
            1,
            "hover should change `selected_index`"
        );
    });

    picker.update_in(cx, |picker, window, cx| {
        picker.cycle_selection(window, cx);
    });

    picker.update(cx, |picker, _| {
        assert!(
            picker.delegate.has_changed_selected_index,
            "keyboard should set `has_changed_selected_index`"
        );
    });
}
