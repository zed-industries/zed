use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use collections::{BTreeSet, HashMap, HashSet};
use fs::{FakeFs, Fs, PathEventKind};
use futures::{FutureExt, StreamExt, channel::oneshot};
use gpui::{Entity, TestAppContext, UpdateGlobal as _};
use language::{
    Buffer, CodeLabel, DiagnosticSourceKind, FakeLspAdapter, HighlightId, LanguageName, LocalFile,
    ManifestName, ManifestProvider, ManifestQuery, rust_lang,
};
use lsp::{LanguageServerId, LanguageServerName, Uri};
use parking_lot::Mutex;
use project::{
    DiagnosticSummary, EntryKind, Event, ManifestProvidersStore, Project, ProjectPath, Toolchains,
    lsp_store::{
        log_store::{TestRpcLogHeaderState, TestRpcRequestTracker},
        *,
    },
};
use serde_json::json;
use settings::{ScanSymlinksSetting, SettingsStore, SplicingVec};
use unindent::Unindent;
use util::{
    path,
    rel_path::{RelPath, rel_path},
};

use crate::init_test;

struct PythonManifestProvider;

impl ManifestProvider for PythonManifestProvider {
    fn name(&self) -> ManifestName {
        gpui::SharedString::new_static("pyproject.toml").into()
    }

    fn search(&self, query: ManifestQuery) -> Option<Arc<RelPath>> {
        query.path.ancestors().take(query.depth).find_map(|path| {
            query
                .delegate
                .exists(&path.join(rel_path("pyproject.toml")), Some(false))
                .then(|| Arc::from(path))
        })
    }
}

#[gpui::test]
async fn test_deleted_workspace_folders_are_removed(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });

    let (fs, project) = project_with_python_server(cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());

    let mut servers = languages.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            name: "basedpyright",
            capabilities: lsp::ServerCapabilities {
                workspace: Some(lsp::WorkspaceServerCapabilities {
                    workspace_folders: Some(lsp::WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(lsp::OneOf::Left(true)),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    // Open the first buffer file to ensure that it's folder is communicated as
    // a workspace folder to the language server.
    let (first_buffer, first_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("should be able to open first/main.py");

    let mut server = servers
        .next()
        .await
        .expect("python server should be available");

    let (second_buffer, second_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/second/main.py"), cx)
        })
        .await
        .expect("should be able to second/main.py");
    cx.run_until_parked();

    let first_uri = Uri::from_file_path(path!("/root/first"))
        .expect("should be able to construct uri for root/first");
    let second_uri = Uri::from_file_path(path!("/root/second"))
        .expect("should be able to construct uri for root/second");

    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([first_uri.clone(), second_uri.clone()])
    );

    // Discard folder additions from setup so the next notification describes
    // deletion.
    while server
        .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
        .now_or_never()
        .flatten()
        .is_some()
    {}

    drop(first_buffer);
    drop(first_handle);

    fs.remove_dir(
        path!("/root/first").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..Default::default()
        },
    )
    .await
    .expect("should be able to remove root/first/ directory");
    cx.run_until_parked();

    let change = server
        .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
        .now_or_never()
        .flatten()
        .expect("workspace folder removal is notified");
    assert!(change.event.added.is_empty());
    assert_eq!(
        change.event.removed,
        vec![lsp::workspace_folder_for_uri(first_uri.clone())]
    );
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([second_uri.clone()])
    );
    assert_eq!(
        status_workspace_folders(&project, server.server.server_id(), cx),
        BTreeSet::from([second_uri.clone()])
    );
    let server_configuration = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_for_id(server.server.server_id())
            .map(|server| server.configuration().clone())
    });
    assert_eq!(
        status_configuration(&project, server.server.server_id(), cx),
        server_configuration
    );

    fs.create_dir(path!("/root/first").as_ref())
        .await
        .expect("empty directory should be created");
    fs.insert_tree(path!("/external"), json!({ "dependency.py": "value = 1" }))
        .await;
    let _dependency = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/external/dependency.py"))
                    .expect("dependency URI should be valid"),
                server.server.server_id(),
                cx,
            )
        })
        .await
        .expect("dependency should open through the Python server");
    cx.run_until_parked();
    assert_eq!(workspace_folder_changes(&mut server), Vec::new());
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([second_uri.clone()])
    );

    fs.insert_tree(
        path!("/root/first"),
        json!({ "pyproject.toml": "", "main.py": "first = 1" }),
    )
    .await;
    cx.run_until_parked();
    assert_eq!(workspace_folder_changes(&mut server), Vec::new());
    let (_first_buffer, _first_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("recreated first/main.py should open");
    cx.run_until_parked();
    assert_eq!(
        workspace_folder_changes(&mut server),
        vec![lsp::WorkspaceFoldersChangeEvent {
            added: vec![lsp::workspace_folder_for_uri(first_uri.clone())],
            removed: Vec::new(),
        }]
    );
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([first_uri.clone(), second_uri.clone()])
    );
    assert_eq!(
        status_workspace_folders(&project, server.server.server_id(), cx),
        BTreeSet::from([first_uri.clone(), second_uri.clone()])
    );

    let (third_buffer, third_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/third/main.py"), cx)
        })
        .await
        .expect("third Python file should open");
    drop(second_buffer);
    drop(second_handle);
    cx.run_until_parked();
    workspace_folder_changes(&mut server);
    fs.rename(
        path!("/root/second").as_ref(),
        path!("/root/renamed").as_ref(),
        fs::RenameOptions::default(),
    )
    .await
    .expect("package directory should be renamed");
    cx.run_until_parked();
    let third_uri = Uri::from_file_path(path!("/root/third")).expect("third URI should be valid");
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([first_uri.clone(), third_uri.clone()])
    );

    fs.create_dir(path!("/moved").as_ref())
        .await
        .expect("new parent directory should be created");
    fs.rename(
        path!("/root").as_ref(),
        path!("/moved/root").as_ref(),
        fs::RenameOptions::default(),
    )
    .await
    .expect("worktree root should be moved");
    cx.run_until_parked();
    let moved_first_uri =
        Uri::from_file_path(path!("/moved/root/first")).expect("moved first URI should be valid");
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([
            moved_first_uri.clone(),
            Uri::from_file_path(path!("/moved/root/third"))
                .expect("moved third URI should be valid"),
        ])
    );

    drop((third_buffer, third_handle));
    fs.remove_dir(
        path!("/moved/root/third").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("third package should be removed");
    cx.run_until_parked();
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([moved_first_uri])
    );
}

#[gpui::test]
async fn test_workspace_folder_is_preserved_when_hidden_by_unloaded_ancestor(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.file_scan_depth = Some(0);
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "main.py": "root = 1",
            "deep": {
                "middle": {
                    "pkg": { "pyproject.toml": "", "main.py": "nested = 2" }
                }
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(super::python_lang(fs));

    let mut servers = languages.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            name: "basedpyright",
            capabilities: lsp::ServerCapabilities {
                workspace: Some(lsp::WorkspaceServerCapabilities {
                    workspace_folders: Some(lsp::WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(lsp::OneOf::Left(true)),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (_root_buffer, _root_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.py"), cx)
        })
        .await
        .expect("root Python file should open");
    let mut server = servers.next().await.expect("Python server should start");
    let (nested_buffer, nested_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/deep/middle/pkg/main.py"), cx)
        })
        .await
        .expect("nested Python file should open");
    cx.run_until_parked();

    let root_uri = Uri::from_file_path(path!("/root")).expect("root URI should be valid");
    let nested_uri = Uri::from_file_path(path!("/root/deep/middle/pkg"))
        .expect("nested workspace folder URI should be valid");
    let workspace_folders = BTreeSet::from([root_uri, nested_uri]);
    assert_eq!(server.server.workspace_folders(), workspace_folders);
    workspace_folder_changes(&mut server);

    drop(nested_buffer);
    drop(nested_handle);
    cx.run_until_parked();

    for (file_scan_depth, unloaded_ancestor) in [(1, "deep"), (2, "deep/middle")] {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_depth = Some(file_scan_depth);
            });
        });
        cx.run_until_parked();

        assert_eq!(
            entry_kinds(&project, &[unloaded_ancestor, "deep/middle/pkg"], cx),
            vec![Some(EntryKind::UnloadedDir), None]
        );
        assert_eq!(server.server.workspace_folders(), workspace_folders);
        assert_eq!(workspace_folder_changes(&mut server), Vec::new());
    }
}

#[gpui::test]
async fn test_excluded_workspace_folder_is_preserved(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "first": { "pyproject.toml": "", "main.py": "first = 1" },
            "parent": {
                "pkg": { "pyproject.toml": "", "main.py": "nested = 2" }
            },
            "other": {
                "pkg": { "pyproject.toml": "", "main.py": "other = 3" }
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(super::python_lang(fs.clone()));
    let mut servers = languages.register_fake_lsp("Python", python_adapter_with_folder_changes());

    let (first_buffer, first_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("first Python file should open");
    let mut server = servers.next().await.expect("Python server should start");
    let (nested_buffer, nested_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/parent/pkg/main.py"), cx)
        })
        .await
        .expect("nested Python file should open");
    let (other_buffer, other_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/other/pkg/main.py"), cx)
        })
        .await
        .expect("other Python file should open");
    cx.run_until_parked();
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([
            Uri::from_file_path(path!("/root/first")).expect("first URI should be valid"),
            Uri::from_file_path(path!("/root/other/pkg")).expect("other URI should be valid"),
            Uri::from_file_path(path!("/root/parent/pkg")).expect("nested URI should be valid"),
        ])
    );
    workspace_folder_changes(&mut server);

    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.file_scan_exclusions =
                Some(SplicingVec(vec!["**/pkg".to_string()]));
        });
    });
    cx.run_until_parked();
    assert_eq!(
        entry_kinds(&project, &["parent/pkg", "other/pkg"], cx),
        vec![None, None]
    );
    assert_eq!(workspace_folder_changes(&mut server), Vec::new());

    drop((
        first_buffer,
        first_handle,
        nested_buffer,
        nested_handle,
        other_buffer,
        other_handle,
    ));
    cx.run_until_parked();
    fs.create_dir(path!("/moved").as_ref())
        .await
        .expect("new parent directory should be created");
    fs.rename(
        path!("/root").as_ref(),
        path!("/moved/root").as_ref(),
        fs::RenameOptions::default(),
    )
    .await
    .expect("worktree root should be moved");
    cx.run_until_parked();
    let first_uri =
        Uri::from_file_path(path!("/moved/root/first")).expect("first URI should be valid");
    let other_uri =
        Uri::from_file_path(path!("/moved/root/other/pkg")).expect("other URI should be valid");
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([
            first_uri.clone(),
            other_uri.clone(),
            Uri::from_file_path(path!("/moved/root/parent/pkg"))
                .expect("nested URI should be valid"),
        ])
    );

    fs.remove_dir(
        path!("/moved/root/parent").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("parent directory should be removed");
    cx.run_until_parked();
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([first_uri.clone(), other_uri])
    );

    fs.remove_dir(
        path!("/moved/root/other").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("other directory should be removed");
    fs.insert_file(path!("/moved/root/other"), b"not a directory".to_vec())
        .await;
    cx.run_until_parked();
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([first_uri])
    );
}

#[gpui::test]
async fn test_deleted_workspace_folder_is_not_restored_when_hidden_by_unloaded_ancestor(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.file_scan_depth = Some(0);
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "main.py": "root = 1",
            "deep": {
                "pkg": { "pyproject.toml": "", "main.py": "nested = 2" }
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(super::python_lang(fs.clone()));

    let mut servers = languages.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            name: "basedpyright",
            capabilities: lsp::ServerCapabilities {
                workspace: Some(lsp::WorkspaceServerCapabilities {
                    workspace_folders: Some(lsp::WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(lsp::OneOf::Left(true)),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (_root_buffer, _root_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.py"), cx)
        })
        .await
        .expect("root Python file should open");
    let mut server = servers.next().await.expect("Python server should start");
    let (nested_buffer, nested_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/deep/pkg/main.py"), cx)
        })
        .await
        .expect("nested Python file should open");
    cx.run_until_parked();

    let nested_uri = Uri::from_file_path(path!("/root/deep/pkg"))
        .expect("nested workspace folder URI should be valid");
    assert!(server.server.workspace_folders().contains(&nested_uri));
    while server
        .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
        .now_or_never()
        .flatten()
        .is_some()
    {}

    drop(nested_buffer);
    drop(nested_handle);
    fs.remove_dir(
        path!("/root/deep/pkg").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..Default::default()
        },
    )
    .await
    .expect("nested workspace folder should be deleted");
    cx.run_until_parked();

    let removal = server
        .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
        .now_or_never()
        .flatten()
        .expect("workspace folder removal is notified");
    assert!(removal.event.added.is_empty());
    assert_eq!(
        removal.event.removed,
        vec![lsp::workspace_folder_for_uri(nested_uri.clone())]
    );
    assert!(!server.server.workspace_folders().contains(&nested_uri));

    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.file_scan_depth = Some(1);
        });
    });
    cx.executor().run_until_parked();
    cx.run_until_parked();

    assert!(!server.server.workspace_folders().contains(&nested_uri));
    assert!(
        server
            .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
            .now_or_never()
            .flatten()
            .is_none()
    );
}

#[gpui::test]
async fn test_deleted_workspace_folders_during_initialization(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });

    let (fs, project) = project_with_python_server(cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());

    // Hold the initialize response until the workspace folders have changed.
    let (tx, rx) = oneshot::channel();
    let rx = Arc::new(Mutex::new(Some(rx)));
    let (requested_tx, requested_rx) = oneshot::channel();
    let requested_tx = Arc::new(Mutex::new(Some(requested_tx)));

    let capabilities = lsp::ServerCapabilities {
        workspace: Some(lsp::WorkspaceServerCapabilities {
            workspace_folders: Some(lsp::WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(lsp::OneOf::Left(true)),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut servers = languages.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            name: "basedpyright",
            capabilities: capabilities.clone(),
            initializer: Some(Box::new(move |server| {
                let rx = rx.clone();
                let requested_tx = requested_tx.clone();
                let capabilities = capabilities.clone();

                server.set_request_handler::<lsp::request::Initialize, _, _>(move |_, _| {
                    let rx = rx.lock().take();
                    if let Some(requested_tx) = requested_tx.lock().take() {
                        requested_tx.send(()).ok();
                    }
                    let capabilities = capabilities.clone();

                    async move {
                        rx.context("server initializes once")?.await?;

                        Ok(lsp::InitializeResult {
                            capabilities,
                            server_info: None,
                        })
                    }
                });
            })),
            ..Default::default()
        },
    );

    // Open the first buffer file to ensure that its folder is communicated as a
    // workspace folder to the language server.
    let (first_buffer, first_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("should be able to open first/main.py");

    let mut server = servers
        .next()
        .await
        .expect("python server should be available");
    requested_rx.await.expect("initialize should be requested");

    // While the Python server is initializing, we'll open the second buffer
    // from `root/second`, so we can later confirm that `second/` is
    // communicated as a workspace folder, after initialization.
    let (_second_buffer, _second_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/second/main.py"), cx)
        })
        .await
        .expect("should be able to open second/main.py");

    let first_uri = Uri::from_file_path(path!("/root/first"))
        .expect("should be able to construct uri for root/first");
    let second_uri = Uri::from_file_path(path!("/root/second"))
        .expect("should be able to construct uri for root/second");
    let server_id = server.server.server_id();

    assert_eq!(
        pending_workspace_folders(&project, server_id, cx),
        BTreeSet::from([first_uri.clone(), second_uri.clone()])
    );

    drop(first_buffer);
    drop(first_handle);

    fs.remove_dir(
        path!("/root/first").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..Default::default()
        },
    )
    .await
    .expect("should be able to remove root/first/ directory");
    cx.run_until_parked();

    // Since the server is still initializing, confirm that only `root/second/`
    // is now being stored as its pending workspace folders.
    assert_eq!(
        pending_workspace_folders(&project, server_id, cx),
        BTreeSet::from([second_uri.clone()])
    );

    // Release initialization to reconcile the remaining workspace folders.
    tx.send(())
        .expect("should be able to send message over oneshot channel");
    cx.run_until_parked();
    let change = server
        .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
        .now_or_never()
        .flatten()
        .expect("workspace folder changes are notified after initialization");
    assert_eq!(
        change.event.added,
        vec![lsp::workspace_folder_for_uri(second_uri.clone())]
    );
    assert_eq!(
        change.event.removed,
        vec![lsp::workspace_folder_for_uri(first_uri.clone())]
    );
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([second_uri])
    );
    assert!(servers.next().now_or_never().is_none());
}

#[gpui::test]
async fn test_failed_metadata_read_keeps_workspace_folder(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    let (fs, project) = project_with_python_server(cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    let mut servers = languages.register_fake_lsp("Python", python_adapter_with_folder_changes());
    let _first = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("first Python file should open");
    let mut server = servers.next().await.expect("Python server should start");
    let _second = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/second/main.py"), cx)
        })
        .await
        .expect("second Python file should open");
    cx.run_until_parked();
    workspace_folder_changes(&mut server);

    fs.set_metadata_error(path!("/root/first"), Some("permission denied".to_owned()));
    fs.emit_fs_event(path!("/root/first"), Some(PathEventKind::Changed));
    cx.run_until_parked();
    fs.set_metadata_error(path!("/root/first"), None);

    assert_eq!(workspace_folder_changes(&mut server), Vec::new());
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([
            Uri::from_file_path(path!("/root/first")).expect("first URI should be valid"),
            Uri::from_file_path(path!("/root/second")).expect("second URI should be valid"),
        ])
    );
}

#[gpui::test]
async fn test_replaced_worktree_root_stays_a_workspace_folder(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "one.rs": "fn one() {}" }))
        .await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: workspace_folder_capabilities(Some(lsp::OneOf::Left(true))),
            ..FakeLspAdapter::default()
        },
    );
    let _one = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/one.rs"), cx)
        })
        .await
        .expect("Rust file should open");
    let mut server = servers.next().await.expect("Rust server should start");
    cx.run_until_parked();
    workspace_folder_changes(&mut server);

    fs.pause_events();
    fs.remove_dir(
        path!("/root").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("root directory should be removed");
    fs.insert_file(path!("/root"), b"not a directory".to_vec())
        .await;
    fs.unpause_events_and_flush();
    cx.run_until_parked();
    fs.remove_file(path!("/root").as_ref(), fs::RemoveOptions::default())
        .await
        .expect("root file should be removed");
    fs.insert_tree(path!("/root"), json!({ "next.rs": "fn next() {}" }))
        .await;
    cx.run_until_parked();
    let _next = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/next.rs"), cx)
        })
        .await
        .expect("restored Rust file should open");
    cx.run_until_parked();

    assert_eq!(workspace_folder_changes(&mut server), Vec::new());
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([Uri::from_file_path(path!("/root")).expect("root URI should be valid")])
    );
}

#[gpui::test]
async fn test_workspace_folders_without_change_notifications(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "main.rs": "fn main() {}" }))
        .await;
    fs.insert_tree(
        path!("/external"),
        json!({ "dependency.rs": "pub fn dependency() {}" }),
    )
    .await;
    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                workspace: Some(lsp::WorkspaceServerCapabilities {
                    workspace_folders: Some(lsp::WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: None,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.rs"), cx)
        })
        .await
        .expect("Rust file opens");
    let mut server = servers.next().await.expect("Rust server starts");
    cx.run_until_parked();
    let server_id = server.server.server_id();
    let root_uri = Uri::from_file_path(path!("/root")).expect("valid workspace URI");
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([root_uri])
    );

    // Ensure that no notification is sent on server startup.
    assert!(
        server
            .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
            .now_or_never()
            .flatten()
            .is_none(),
    );

    // Opening an external file ensures we keep the server alive even after
    // removing its original worktree.
    let external_uri =
        Uri::from_file_path(path!("/external/dependency.rs")).expect("valid external document URI");
    let _external_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(external_uri, server_id, cx)
        })
        .await
        .expect("external file opens in the existing server");
    cx.run_until_parked();
    let root_id = buffer.read_with(cx, |buffer, cx| {
        buffer.file().expect("file-backed buffer").worktree_id(cx)
    });
    project.update(cx, |project, cx| project.remove_worktree(root_id, cx));
    cx.run_until_parked();
    project.read_with(cx, |project, cx| {
        assert!(
            project
                .lsp_store()
                .read(cx)
                .language_server_for_id(server_id)
                .is_some()
        );
    });

    // Ensure that the server's workspace folders are now empty but no
    // notification was sent, as the language server does not opt in to change
    // notifications.
    assert!(server.server.workspace_folders().is_empty());
    assert!(
        server
            .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
            .now_or_never()
            .flatten()
            .is_none(),
    );
}

#[gpui::test]
async fn test_dynamic_folder_change_registration_catches_up(cx: &mut TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    let (fs, project) = project_with_python_server(cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    let mut servers = languages.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            name: "basedpyright",
            capabilities: workspace_folder_capabilities(None),
            ..FakeLspAdapter::default()
        },
    );
    let _first = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("first Python file should open");
    let mut server = servers.next().await.expect("Python server should start");
    cx.run_until_parked();
    let second = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/second/main.py"), cx)
        })
        .await
        .expect("second Python file should open");
    cx.run_until_parked();
    assert_eq!(workspace_folder_changes(&mut server), Vec::new());
    let reported_folders = server
        .request::<lsp::request::WorkspaceFoldersRequest>((), lsp::DEFAULT_LSP_REQUEST_TIMEOUT)
        .await
        .into_response()
        .expect("workspace folders request should succeed")
        .unwrap_or_default();
    assert_eq!(reported_folders.len(), 2);
    drop(second);
    fs.remove_dir(
        path!("/root/second").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("second package should be removed");
    cx.run_until_parked();

    let folder_registration = lsp::Registration {
        id: "folders".to_owned(),
        method: "workspace/didChangeWorkspaceFolders".to_owned(),
        register_options: None,
    };
    let invalid_registration = lsp::Registration {
        id: "completion".to_owned(),
        method: "textDocument/completion".to_owned(),
        register_options: Some(json!({ "triggerCharacters": 5 })),
    };
    let second_folder = lsp::workspace_folder_for_uri(
        Uri::from_file_path(path!("/root/second")).expect("second URI should be valid"),
    );
    let mut results = Vec::new();
    let mut third = None;
    for registrations in [
        vec![folder_registration.clone(), invalid_registration.clone()],
        vec![folder_registration.clone()],
        vec![folder_registration, invalid_registration],
    ] {
        let response = server
            .request::<lsp::request::RegisterCapability>(
                lsp::RegistrationParams { registrations },
                lsp::DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await
            .into_response();
        cx.run_until_parked();
        results.push((response.is_ok(), workspace_folder_changes(&mut server)));
        if third.is_none() {
            third = Some(
                project
                    .update(cx, |project, cx| {
                        project.open_local_buffer_with_lsp(path!("/root/third/main.py"), cx)
                    })
                    .await
                    .expect("third Python file should open"),
            );
            cx.run_until_parked();
        }
    }
    let third_folder = lsp::workspace_folder_for_uri(
        Uri::from_file_path(path!("/root/third")).expect("third URI should be valid"),
    );
    assert_eq!(
        results,
        vec![
            (false, Vec::new()),
            (
                true,
                vec![lsp::WorkspaceFoldersChangeEvent {
                    added: vec![third_folder.clone()],
                    removed: vec![second_folder],
                }]
            ),
            (false, Vec::new()),
        ]
    );

    drop(third);
    fs.remove_dir(
        path!("/root/third").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("third package should be removed");
    cx.update(|_| {});
    cx.run_until_parked();
    assert_eq!(
        workspace_folder_changes(&mut server),
        vec![lsp::WorkspaceFoldersChangeEvent {
            added: Vec::new(),
            removed: vec![third_folder],
        }]
    );
}

#[gpui::test]
async fn test_unregistering_static_folder_changes_defers_them_to_registration(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    let (_fs, project) = project_with_python_server(cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    let mut servers = languages.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            capabilities: workspace_folder_capabilities(Some(lsp::OneOf::Right(
                "initial".to_owned(),
            ))),
            ..FakeLspAdapter::default()
        },
    );
    let _first = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("first Python file should open");
    let mut server = servers.next().await.expect("Python server should start");
    cx.run_until_parked();
    set_folder_change_registration(&server, "dynamic", true).await;
    set_folder_change_registration(&server, "initial", false).await;
    set_folder_change_registration(&server, "dynamic", false).await;
    cx.run_until_parked();
    let server_id = server.server.server_id();
    assert_eq!(
        project.read_with(cx, |project, cx| {
            project
                .lsp_store()
                .read(cx)
                .language_server_for_id(server_id)
                .and_then(|server| server.capabilities().workspace?.workspace_folders)
        }),
        Some(lsp::WorkspaceFoldersServerCapabilities {
            supported: Some(true),
            change_notifications: None,
        })
    );
    workspace_folder_changes(&mut server);

    let _second = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/second/main.py"), cx)
        })
        .await
        .expect("second Python file should open");
    cx.run_until_parked();
    assert_eq!(workspace_folder_changes(&mut server), Vec::new());

    set_folder_change_registration(&server, "folders", true).await;
    cx.run_until_parked();
    assert_eq!(
        workspace_folder_changes(&mut server),
        vec![lsp::WorkspaceFoldersChangeEvent {
            added: vec![lsp::workspace_folder_for_uri(
                Uri::from_file_path(path!("/root/second")).expect("second URI should be valid")
            )],
            removed: Vec::new(),
        }]
    );
}

#[gpui::test]
async fn test_observed_deletion_under_unloaded_ancestor_is_withdrawn(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            ".git": {},
            ".gitignore": "vendor\n",
            "main.py": "",
            "vendor": { "inner": { "pkg": { "pyproject.toml": "", "main.py": "" } } }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(super::python_lang(fs.clone()));
    let mut servers = languages.register_fake_lsp("Python", python_adapter_with_folder_changes());
    let _root = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.py"), cx)
        })
        .await
        .expect("root Python file should open");
    let server = servers.next().await.expect("Python server should start");
    let package = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/vendor/inner/pkg/main.py"), cx)
        })
        .await
        .expect("package Python file should open");
    cx.run_until_parked();
    drop(package);
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.file_scan_depth = Some(1);
        });
    });
    cx.run_until_parked();
    assert_eq!(
        entry_kinds(&project, &["vendor", "vendor/inner"], cx),
        vec![Some(EntryKind::UnloadedDir), Some(EntryKind::Dir)]
    );

    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    fs.before_read_dir(
        path!("/root/slow"),
        Box::pin(async move {
            entered_tx.send(()).ok();
            release_rx.await.ok();
        }),
    );
    fs.pause_events();
    fs.remove_dir(
        path!("/root/vendor/inner/pkg").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("package should be removed");
    fs.create_dir(path!("/root/slow").as_ref())
        .await
        .expect("slow directory should be created");
    fs.unpause_events_and_flush();
    entered_rx.await.expect("slow directory scan should start");
    let worktree = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().expect("worktree should exist")
    });
    worktree
        .read_with(cx, |worktree, _| {
            worktree
                .as_local()
                .expect("worktree should be local")
                .refresh_entries_for_paths(vec![Arc::from(rel_path("main.py"))])
        })
        .next()
        .await;
    release_tx.send(()).ok();
    cx.run_until_parked();

    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([Uri::from_file_path(path!("/root")).expect("root URI should be valid")])
    );
}

#[gpui::test]
async fn test_deletion_seen_during_a_scan_is_rechecked_after_it(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    let (fs, project) = project_with_python_server(cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    let mut servers = languages.register_fake_lsp("Python", python_adapter_with_folder_changes());
    let first = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("first Python file should open");
    let mut server = servers.next().await.expect("Python server should start");
    let _second = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/second/main.py"), cx)
        })
        .await
        .expect("second Python file should open");
    drop(first);
    cx.run_until_parked();
    workspace_folder_changes(&mut server);

    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    fs.before_read_dir(
        path!("/root/slow"),
        Box::pin(async move {
            entered_tx.send(()).ok();
            release_rx.await.ok();
        }),
    );
    fs.pause_events();
    fs.remove_dir(
        path!("/root/first").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("first package should be removed");
    fs.create_dir(path!("/root/slow").as_ref())
        .await
        .expect("slow directory should be created");
    fs.unpause_events_and_flush();
    entered_rx.await.expect("slow directory scan should start");
    let worktree = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().expect("worktree should exist")
    });
    worktree
        .read_with(cx, |worktree, _| {
            worktree
                .as_local()
                .expect("worktree should be local")
                .refresh_entries_for_paths(vec![Arc::from(rel_path("second/main.py"))])
        })
        .next()
        .await;
    assert_eq!(
        worktree.read_with(cx, |worktree, _| (
            worktree.completed_scan_id() < worktree.scan_id(),
            worktree.entry_for_path(rel_path("first")).is_some(),
        )),
        (true, false)
    );

    release_tx.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        workspace_folder_changes(&mut server),
        vec![lsp::WorkspaceFoldersChangeEvent {
            added: Vec::new(),
            removed: vec![lsp::workspace_folder_for_uri(
                Uri::from_file_path(path!("/root/first")).expect("first URI should be valid")
            )],
        }]
    );
}

#[gpui::test]
async fn test_removing_worktree_updates_shared_server_workspace_folders(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "main.rs": "fn main() {}" }))
        .await;
    fs.insert_tree(
        path!("/external"),
        json!({ "dependency.rs": "pub fn dependency() {}" }),
    )
    .await;
    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                workspace: Some(lsp::WorkspaceServerCapabilities {
                    workspace_folders: Some(lsp::WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(lsp::OneOf::Left(true)),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.rs"), cx)
        })
        .await
        .expect("root file opens");
    let mut server = servers.next().await.expect("Rust server starts");
    cx.run_until_parked();
    let server_id = server.server.server_id();
    let root_uri = Uri::from_file_path(path!("/root")).expect("valid workspace URI");
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([root_uri.clone()])
    );
    while server
        .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
        .now_or_never()
        .flatten()
        .is_some()
    {}
    let external_uri =
        Uri::from_file_path(path!("/external/dependency.rs")).expect("valid external document URI");
    let _external_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(external_uri, server_id, cx)
        })
        .await
        .expect("external file opens in the existing server");
    cx.run_until_parked();
    let root_id = buffer.read_with(cx, |buffer, cx| {
        buffer.file().expect("file-backed buffer").worktree_id(cx)
    });
    project.update(cx, |project, cx| project.remove_worktree(root_id, cx));
    cx.run_until_parked();
    project.read_with(cx, |project, cx| {
        assert!(
            project
                .lsp_store()
                .read(cx)
                .language_server_for_id(server_id)
                .is_some()
        );
    });
    assert!(server.server.workspace_folders().is_empty());
    assert_eq!(
        status_workspace_folders(&project, server_id, cx),
        BTreeSet::new()
    );
    let change = server
        .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
        .now_or_never()
        .flatten()
        .expect("workspace folder removal is notified");
    assert!(change.event.added.is_empty());
    assert_eq!(
        change.event.removed,
        vec![lsp::workspace_folder_for_uri(root_uri)]
    );
}

#[gpui::test]
async fn test_toolchain_switch_moves_workspace_folder_to_new_server(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            "project-a": { ".venv": {}, "file.py": "", "pyproject.toml": "" },
            "project-b": { ".venv": {}, "source_file.py": "", "pyproject.toml": "" }
        }),
    )
    .await;
    fs.insert_tree(
        path!("/external"),
        json!({ "dependency.py": "value = 1", "other.py": "other = 1" }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/the-root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    let initialized_folders = Arc::new(Mutex::new(Vec::new()));
    let mut servers = languages.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            initializer: Some(Box::new({
                let initialized_folders = initialized_folders.clone();
                move |server| {
                    let initialized_folders = initialized_folders.clone();
                    server.set_request_handler::<lsp::request::Initialize, _, _>(
                        move |params, _| {
                            initialized_folders.lock().push(
                                params
                                    .workspace_folders
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|folder| folder.uri)
                                    .collect::<Vec<_>>(),
                            );
                            async move {
                                Ok(lsp::InitializeResult {
                                    capabilities: workspace_folder_capabilities(Some(
                                        lsp::OneOf::Left(true),
                                    )),
                                    server_info: None,
                                })
                            }
                        },
                    );
                }
            })),
            ..python_adapter_with_folder_changes()
        },
    );
    languages.add(super::python_lang(fs.clone()));
    let worktree_id = project.read_with(cx, |project, cx| {
        project
            .worktrees(cx)
            .next()
            .expect("worktree should exist")
            .read(cx)
            .id()
    });

    let (_a_buffer, _a_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/project-a/file.py"), cx)
        })
        .await
        .expect("A file should open");
    let (b_buffer, _b_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/project-b/source_file.py"), cx)
        })
        .await
        .expect("B file should open");
    cx.run_until_parked();
    let mut first_server = servers.next().await.expect("Python server should start");
    workspace_folder_changes(&mut first_server);

    let Toolchains {
        toolchains: toolchains_for_b,
        root_path: b_root,
        ..
    } = project
        .update(cx, |project, cx| {
            project.available_toolchains(
                ProjectPath {
                    worktree_id,
                    path: rel_path("project-b/source_file.py").into(),
                },
                LanguageName::new_static("Python"),
                cx,
            )
        })
        .await
        .expect("B toolchain should be discovered");
    let b_toolchain = toolchains_for_b
        .toolchains
        .into_iter()
        .next()
        .expect("B should have a toolchain");
    project
        .update(cx, |project, cx| {
            project.activate_toolchain(
                ProjectPath {
                    worktree_id,
                    path: b_root,
                },
                b_toolchain.clone(),
                cx,
            )
        })
        .await
        .expect("B toolchain should activate for B");
    cx.run_until_parked();
    let b_server = servers.next().await.expect("B server should start");
    let b_server_id = b_server.server.server_id();
    let b_uri = Uri::from_file_path(path!("/the-root/project-b")).expect("B URI should be valid");
    let b_folders = BTreeSet::from([b_uri.clone()]);
    assert_eq!(
        workspace_folder_changes(&mut first_server),
        vec![lsp::WorkspaceFoldersChangeEvent {
            added: Vec::new(),
            removed: vec![lsp::workspace_folder_for_uri(b_uri.clone())],
        }]
    );
    assert_eq!(initialized_folders.lock().last(), Some(&vec![b_uri]));
    assert_eq!(
        first_server.server.workspace_folders(),
        BTreeSet::from([
            Uri::from_file_path(path!("/the-root/project-a")).expect("A URI should be valid")
        ])
    );
    assert_eq!(
        buffer_server_ids(&project, &b_buffer, cx),
        vec![b_server_id]
    );
    assert_eq!(b_server.server.workspace_folders(), b_folders);
}

#[gpui::test]
async fn test_open_document_keeps_deleted_folder_until_moved_away(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    let (fs, project) = project_with_python_server(cx).await;
    fs.insert_file(path!("/root/first/other.py"), b"other = 1".to_vec())
        .await;
    fs.insert_file(path!("/root/first/notes.txt"), b"notes".to_vec())
        .await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    let mut servers = languages.register_fake_lsp("Python", python_adapter_with_folder_changes());
    let (main, _main_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("first Python file should open");
    let mut server = servers.next().await.expect("Python server should start");
    let other = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/other.py"), cx)
        })
        .await
        .expect("second first-package file should open");
    let _notes = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/notes.txt"), cx)
        })
        .await
        .expect("plain text file should open");
    let (third, _third_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/third/main.py"), cx)
        })
        .await
        .expect("third Python file should open");
    let _second = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/second/main.py"), cx)
        })
        .await
        .expect("second Python file should open");
    cx.run_until_parked();
    workspace_folder_changes(&mut server);

    for package in [path!("/root/first"), path!("/root/third")] {
        fs.remove_dir(
            package.as_ref(),
            fs::RemoveOptions {
                recursive: true,
                ..fs::RemoveOptions::default()
            },
        )
        .await
        .expect("package should be removed");
    }
    cx.run_until_parked();
    drop(other);
    cx.update(|_| {});
    cx.run_until_parked();
    assert_eq!(workspace_folder_changes(&mut server), Vec::new());

    let worktree_id = project.read_with(cx, |project, cx| {
        project
            .worktrees(cx)
            .next()
            .expect("worktree should exist")
            .read(cx)
            .id()
    });
    project
        .update(cx, |project, cx| {
            project.save_buffer_as(
                main,
                ProjectPath {
                    worktree_id,
                    path: rel_path("second/recovered.py").into(),
                },
                cx,
            )
        })
        .await
        .expect("first file should be saved into the second package");
    cx.run_until_parked();
    assert_eq!(
        workspace_folder_changes(&mut server),
        vec![lsp::WorkspaceFoldersChangeEvent {
            added: Vec::new(),
            removed: vec![lsp::workspace_folder_for_uri(
                Uri::from_file_path(path!("/root/first")).expect("first URI should be valid")
            )],
        }]
    );

    project.update(cx, |project, cx| {
        project.set_language_for_buffer(&third, language::PLAIN_TEXT.clone(), cx)
    });
    cx.run_until_parked();
    assert_eq!(
        workspace_folder_changes(&mut server),
        vec![lsp::WorkspaceFoldersChangeEvent {
            added: Vec::new(),
            removed: vec![lsp::workspace_folder_for_uri(
                Uri::from_file_path(path!("/root/third")).expect("third URI should be valid")
            )],
        }]
    );
}

#[gpui::test]
async fn test_worktree_move_sends_folders_before_reopening_documents(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir/old"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs.clone(), [path!("/dir/old").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let messages = Arc::new(Mutex::new(Vec::new()));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: workspace_folder_capabilities(Some(lsp::OneOf::Left(true))),
            initializer: Some(Box::new({
                let messages = messages.clone();
                move |server| {
                    server.handle_notification::<lsp::notification::DidChangeWorkspaceFolders, _>(
                        {
                            let messages = messages.clone();
                            move |params, _| {
                                for folder in params.event.removed {
                                    messages
                                        .lock()
                                        .push(format!("removed {}", folder.uri.as_str()));
                                }
                                for folder in params.event.added {
                                    messages
                                        .lock()
                                        .push(format!("added {}", folder.uri.as_str()));
                                }
                            }
                        },
                    );
                    server.handle_notification::<lsp::notification::DidOpenTextDocument, _>({
                        let messages = messages.clone();
                        move |params, _| {
                            messages
                                .lock()
                                .push(format!("open {}", params.text_document.uri.as_str()));
                        }
                    });
                }
            })),
            ..FakeLspAdapter::default()
        },
    );
    let _buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/old/main.rs"), cx)
        })
        .await
        .expect("Rust file should open");
    let _server = servers.next().await.expect("Rust server should start");
    cx.executor().run_until_parked();
    messages.lock().clear();

    fs.rename(
        path!("/dir/old").as_ref(),
        path!("/dir/new").as_ref(),
        fs::RenameOptions::default(),
    )
    .await
    .expect("worktree root should be moved");
    cx.executor()
        .advance_clock(worktree::ROOT_PATH_CHECK_INTERVAL);
    cx.executor().run_until_parked();

    let uri = |path: &str| Uri::from_file_path(path).expect("URI should be valid");
    assert_eq!(
        *messages.lock(),
        vec![
            format!("removed {}", uri(path!("/dir/old")).as_str()),
            format!("added {}", uri(path!("/dir/new")).as_str()),
            format!("open {}", uri(path!("/dir/new/main.rs")).as_str()),
        ]
    );
}

#[gpui::test]
async fn test_folder_replaced_by_file_symlink_is_withdrawn(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    let (fs, project) = project_with_python_server(cx).await;
    fs.insert_tree(path!("/external"), json!({ "file.txt": "" }))
        .await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    let mut servers = languages.register_fake_lsp("Python", python_adapter_with_folder_changes());
    let _first = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/first/main.py"), cx)
        })
        .await
        .expect("first Python file should open");
    let server = servers.next().await.expect("Python server should start");
    let second = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/second/main.py"), cx)
        })
        .await
        .expect("second Python file should open");
    cx.run_until_parked();
    drop(second);

    fs.remove_dir(
        path!("/root/second").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("second package should be removed");
    fs.insert_symlink(path!("/root/second"), path!("/external/file.txt").into())
        .await;
    cx.run_until_parked();

    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([
            Uri::from_file_path(path!("/root/first")).expect("first URI should be valid")
        ])
    );
}

#[gpui::test(iterations = 50)]
async fn test_lifting_scan_exclusion_updates_workspace_folders(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PythonManifestProvider));
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "main.py": "root = 1",
            "a": {
                "b": {
                    "live": { "pyproject.toml": "", "main.py": "live = 2" },
                    "deleted": { "pyproject.toml": "", "main.py": "deleted = 3" }
                }
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(super::python_lang(fs.clone()));
    let mut servers = languages.register_fake_lsp("Python", python_adapter_with_folder_changes());
    let mut handles = Vec::new();
    for path in [
        path!("/root/main.py"),
        path!("/root/a/b/live/main.py"),
        path!("/root/a/b/deleted/main.py"),
    ] {
        handles.push(
            project
                .update(cx, |project, cx| {
                    project.open_local_buffer_with_lsp(path, cx)
                })
                .await
                .expect("Python file should open"),
        );
    }
    let mut server = servers.next().await.expect("Python server should start");
    cx.run_until_parked();
    handles.truncate(1);
    cx.run_until_parked();
    let root_uri = Uri::from_file_path(path!("/root")).expect("root URI should be valid");
    let live_uri = Uri::from_file_path(path!("/root/a/b/live")).expect("live URI should be valid");
    workspace_folder_changes(&mut server);

    set_file_scan_exclusions(cx, vec!["**/live"]);
    cx.run_until_parked();
    set_file_scan_exclusions(cx, Vec::new());
    cx.run_until_parked();
    assert_eq!(workspace_folder_changes(&mut server), Vec::new());

    set_file_scan_exclusions(cx, vec!["**/deleted"]);
    cx.run_until_parked();
    fs.remove_dir(
        path!("/root/a/b/deleted").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ..fs::RemoveOptions::default()
        },
    )
    .await
    .expect("excluded package should be removed");
    cx.run_until_parked();
    assert_eq!(workspace_folder_changes(&mut server), Vec::new());

    set_file_scan_exclusions(cx, Vec::new());
    cx.run_until_parked();
    assert_eq!(
        server.server.workspace_folders(),
        BTreeSet::from([root_uri, live_uri])
    );
    assert_eq!(
        workspace_folder_changes(&mut server),
        vec![lsp::WorkspaceFoldersChangeEvent {
            added: Vec::new(),
            removed: vec![lsp::workspace_folder_for_uri(
                Uri::from_file_path(path!("/root/a/b/deleted"))
                    .expect("deleted URI should be valid")
            )],
        }]
    );
}

#[gpui::test]
async fn test_diagnostic_batches_skip_paths_without_worktrees(cx: &mut TestAppContext) {
    init_test(cx);

    for skipped_index in 0..=2 {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), json!({ "a.rs": "one", "b.rs": "two" }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/dir"))], cx).await;
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        let buffer_a = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/dir/a.rs"), cx)
            })
            .await
            .unwrap();
        let worktree_id =
            buffer_a.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));
        let server_id = LanguageServerId(0);

        for message in [Some("error"), None] {
            cx.run_until_parked();
            project.read_with(cx, |project, cx| {
                assert_eq!(
                    project.get_open_buffer(&(worktree_id, rel_path("b.rs")).into(), cx),
                    None
                );
            });
            let mut events = cx.events(&project);
            let mut paths = vec![path!("/dir/a.rs"), path!("/dir/b.rs")];
            paths.insert(skipped_index, path!("/outside.rs"));
            let updates = paths
                .into_iter()
                .map(|path| DocumentDiagnosticsUpdate {
                    diagnostics: lsp::PublishDiagnosticsParams {
                        uri: Uri::from_file_path(path).unwrap(),
                        version: None,
                        diagnostics: message
                            .into_iter()
                            .map(|message| lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 3),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                message: lsp::DiagnosticMessage::from(message),
                                ..lsp::Diagnostic::default()
                            })
                            .collect(),
                    },
                    result_id: None,
                    registration_id: None,
                    server_id,
                    disk_based_sources: Cow::Borrowed(&[]),
                })
                .collect();
            lsp_store.update(cx, |lsp_store, cx| {
                lsp_store
                    .merge_lsp_diagnostics(
                        DiagnosticSourceKind::Pushed,
                        updates,
                        |_, _, _| false,
                        cx,
                    )
                    .unwrap();
            });
            cx.run_until_parked();

            project.read_with(cx, |project, cx| {
                assert_eq!(
                    project.diagnostic_summary(false, cx),
                    DiagnosticSummary {
                        error_count: if message.is_some() { 2 } else { 0 },
                        warning_count: 0,
                    },
                    "skipped update at index {skipped_index}, message {message:?}"
                );
            });
            let diagnostic_events = std::iter::from_fn(|| events.next().now_or_never().flatten())
                .filter_map(|event| match event {
                    Event::DiagnosticsUpdated {
                        language_server_id,
                        paths,
                    } => Some((language_server_id, paths)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                diagnostic_events,
                vec![(
                    server_id,
                    vec![
                        (worktree_id, rel_path("a.rs")).into(),
                        (worktree_id, rel_path("b.rs")).into(),
                    ],
                )],
                "skipped update at index {skipped_index}, message {message:?}"
            );

            let buffer_b = project
                .update(cx, |project, cx| {
                    project.open_local_buffer(path!("/dir/b.rs"), cx)
                })
                .await
                .unwrap();
            for buffer in [&buffer_a, &buffer_b] {
                buffer.read_with(cx, |buffer, _| {
                    assert_eq!(
                        buffer
                            .buffer_diagnostics(Some(server_id))
                            .iter()
                            .map(|entry| entry.diagnostic.message.to_string())
                            .collect::<Vec<_>>(),
                        message.into_iter().collect::<Vec<_>>()
                    );
                });
            }
        }
    }
}

#[gpui::test]
async fn test_removing_invisible_worktree_cleans_reused_lsp_bookkeeping(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/the-root"), json!({ "main.rs": "fn main() {}" }))
        .await;
    fs.insert_tree(
        path!("/the-registry"),
        json!({ "dep": { "src": { "dep.rs": "pub fn dep() {}" } } }),
    )
    .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (visible_buffer, _visible_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    let server_id = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .next()
            .unwrap()
            .0
    });
    let external_uri = Uri::from_file_path(path!("/the-registry/dep/src/dep.rs")).unwrap();
    let external_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(external_uri.clone(), server_id, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let invisible_worktree_id =
        external_buffer.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));
    project.read_with(cx, |project, cx| {
        let worktree = project.worktree_for_id(invisible_worktree_id, cx).unwrap();
        assert!(!worktree.read(cx).is_visible());
        assert!(
            project
                .lsp_store()
                .read(cx)
                .has_language_server_seed_for_worktree(invisible_worktree_id)
        );
    });

    project.update(cx, |project, cx| {
        project.remove_worktree(invisible_worktree_id, cx);
    });
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        let lsp_store = project.lsp_store();
        let lsp_store = lsp_store.read(cx);
        assert!(
            lsp_store
                .language_server_statuses()
                .any(|(status_server_id, _)| status_server_id == server_id)
        );
        assert!(!lsp_store.has_language_server_seed_for_worktree(invisible_worktree_id));
    });

    let external_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(external_uri.clone(), server_id, cx)
        })
        .await
        .unwrap();
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store.update(cx, |store, cx| store.stop_all_language_servers(cx));
    cx.run_until_parked();
    let _external_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&external_buffer, cx)
    });
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(vec![visible_buffer], HashSet::default(), cx);
    });
    cx.run_until_parked();
    lsp_store.read_with(cx, |store, _| {
        assert_eq!(store.language_server_statuses().count(), 1);
    });
    let mut fake_server = fake_servers.next().await.unwrap();
    assert_ne!(fake_server.server.server_id(), server_id);
    let document = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .now_or_never()
        .expect("visible buffer was not reopened")
        .text_document;
    assert_eq!(
        document.uri,
        Uri::from_file_path(path!("/the-root/main.rs")).unwrap()
    );
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(
            vec![external_buffer.clone()],
            HashSet::default(),
            cx,
        );
    });
    cx.run_until_parked();
    let document = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .now_or_never()
        .expect("external buffer was not reopened")
        .text_document;
    assert_eq!(document.uri, external_uri);
    assert_eq!(document.text, "pub fn dep() {}");
    lsp_store.read_with(cx, |store, _| {
        assert_eq!(store.language_server_statuses().count(), 1);
    });
    assert!(fake_servers.next().now_or_never().is_none());
}

#[gpui::test]
async fn test_open_buffer_via_lsp_case_variant_no_duplicate(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.set_case_sensitive(false);
    fs.insert_tree(
        path!("/root"),
        json!({ "src": { "main.rs": "fn main() {}" } }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/src/main.rs"), cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    let server_id = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .next()
            .unwrap()
            .0
    });

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/root/SRC/main.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap();
        let entries: Vec<_> = worktree
            .read(cx)
            .snapshot()
            .entries(true, 0)
            .map(|entry| entry.path.as_unix_str().to_string())
            .collect();
        assert_eq!(entries, vec!["", "src", "src/main.rs"]);
    });
}

#[gpui::test]
async fn test_open_buffer_via_lsp_preserves_external_symlink_path(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/shared"),
        json!({ "pkg": { "def.rs": "pub fn def() {}" } }),
    )
    .await;
    fs.insert_tree(
        path!("/project"),
        json!({ "src": { "main.rs": "fn main() {}" } }),
    )
    .await;
    fs.create_symlink(
        path!("/project/pkg").as_ref(),
        PathBuf::from(path!("/shared/pkg")),
    )
    .await
    .unwrap();

    let (project, server_id) =
        project_with_rust_server(fs, path!("/project"), path!("/project/src/main.rs"), cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/project/pkg/def.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        buffer_paths(&buffer, cx),
        (
            "pkg/def.rs".to_string(),
            PathBuf::from(path!("/project/pkg/def.rs"))
        )
    );
    assert_eq!(
        worktree_roots(&project, cx),
        vec![PathBuf::from(path!("/project"))]
    );
}

#[gpui::test]
async fn test_open_buffer_via_lsp_maps_external_symlink_target(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/shared"),
        json!({ "pkg": { "def.rs": "pub fn def() {}", "other.rs": "pub fn other() {}" } }),
    )
    .await;
    fs.insert_tree(
        path!("/project"),
        json!({ "src": { "main.rs": "fn main() {}" } }),
    )
    .await;
    fs.create_symlink(
        path!("/project/pkg").as_ref(),
        PathBuf::from(path!("/shared/pkg")),
    )
    .await
    .unwrap();

    let (project, server_id) =
        project_with_rust_server(fs, path!("/project"), path!("/project/src/main.rs"), cx).await;

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/project/pkg/def.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/shared/pkg/other.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        buffer_paths(&buffer, cx),
        (
            "pkg/other.rs".to_string(),
            PathBuf::from(path!("/project/pkg/other.rs"))
        )
    );
    assert_eq!(
        worktree_roots(&project, cx),
        vec![PathBuf::from(path!("/project"))]
    );
}

#[gpui::test]
async fn test_open_buffer_via_lsp_maps_external_symlink_target_with_scan_symlinks_always(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.scan_symlinks = Some(ScanSymlinksSetting::Always);
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/shared"),
        json!({ "pkg": { "other.rs": "pub fn other() {}" } }),
    )
    .await;
    fs.insert_tree(
        path!("/project"),
        json!({ "src": { "main.rs": "fn main() {}" } }),
    )
    .await;
    fs.create_symlink(
        path!("/project/pkg").as_ref(),
        PathBuf::from(path!("/shared/pkg")),
    )
    .await
    .unwrap();

    let (project, server_id) =
        project_with_rust_server(fs, path!("/project"), path!("/project/src/main.rs"), cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/shared/pkg/other.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        buffer_paths(&buffer, cx),
        (
            "pkg/other.rs".to_string(),
            PathBuf::from(path!("/project/pkg/other.rs"))
        )
    );
    assert_eq!(
        worktree_roots(&project, cx),
        vec![PathBuf::from(path!("/project"))]
    );
}

#[gpui::test]
async fn test_open_buffer_via_lsp_case_variant_in_unscanned_dir(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.set_case_sensitive(false);
    fs.insert_tree(
        path!("/root"),
        json!({
            ".gitignore": "ignored\n",
            "src": { "main.rs": "fn main() {}" },
            "ignored": { "lib.rs": "pub fn lib() {}" },
        }),
    )
    .await;

    let (project, server_id) =
        project_with_rust_server(fs, path!("/root"), path!("/root/src/main.rs"), cx).await;
    assert_eq!(
        worktree_entries(&project, cx),
        vec!["", ".gitignore", "ignored", "src", "src/main.rs"]
    );

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/root/IGNORED/LIB.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        buffer_paths(&buffer, cx),
        (
            "ignored/lib.rs".to_string(),
            PathBuf::from(path!("/root/ignored/lib.rs"))
        )
    );
    assert_eq!(
        worktree_roots(&project, cx),
        vec![PathBuf::from(path!("/root"))]
    );
    assert_eq!(
        worktree_entries(&project, cx),
        vec![
            "",
            ".gitignore",
            "ignored",
            "ignored/lib.rs",
            "src",
            "src/main.rs"
        ]
    );
}

#[test]
fn test_rpc_log_grouping_separates_timed_messages() {
    for (received, direction) in [(false, "Send"), (true, "Receive")] {
        let mut header_state = TestRpcLogHeaderState::new();

        assert_eq!(
            header_state.header_for_message(received, None),
            Some(format!("\n// {direction}:"))
        );
        assert_eq!(header_state.header_for_message(received, None), None);
        assert_eq!(
            header_state.header_for_message(received, Some(Duration::from_millis(53))),
            Some(format!("\n// {direction} (took 53.0ms):"))
        );
        assert_eq!(
            header_state.header_for_message(received, None),
            Some(format!("\n// {direction}:"))
        );
        assert_eq!(header_state.header_for_message(received, None), None);
    }
}

#[test]
fn test_rpc_request_tracker_distinguishes_request_directions() {
    let mut tracker = TestRpcRequestTracker::new();
    let started_at = Instant::now();

    assert_eq!(
        tracker.observe(
            false,
            r#"{"jsonrpc":"2.0","id":1,"method":"textDocument/hover"}"#,
            started_at,
        ),
        None
    );
    assert_eq!(
        tracker.observe(
            true,
            r#"{"jsonrpc":"2.0","id":1,"method":"workspace/configuration"}"#,
            started_at + Duration::from_millis(10),
        ),
        None
    );
    assert_eq!(
        tracker.observe(
            false,
            r#"{"jsonrpc":"2.0","id":1,"result":[]}"#,
            started_at + Duration::from_millis(30),
        ),
        Some(Duration::from_millis(20))
    );
    assert_eq!(
        tracker.observe(
            true,
            r#"{"jsonrpc":"2.0","id":1,"result":null}"#,
            started_at + Duration::from_millis(50),
        ),
        Some(Duration::from_millis(50))
    );
}

#[test]
fn test_rpc_request_tracker_decodes_ids_and_times_cancelled_requests() {
    let mut tracker = TestRpcRequestTracker::new();
    let started_at = Instant::now();

    tracker.observe(
        true,
        r#"{"jsonrpc":"2.0","id":"foo\u002fbar","method":"workspace/configuration"}"#,
        started_at,
    );
    assert_eq!(
        tracker.observe(
            false,
            r#"{"jsonrpc":"2.0","id":"foo/bar","result":[]}"#,
            started_at + Duration::from_millis(25),
        ),
        Some(Duration::from_millis(25))
    );

    tracker.observe(
        false,
        r#"{"jsonrpc":"2.0","id":7,"method":"textDocument/hover"}"#,
        started_at,
    );
    tracker.observe(
        false,
        r#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":7}}"#,
        started_at + Duration::from_millis(1),
    );
    assert_eq!(tracker.pending_request_count(), 1);
    assert_eq!(
        tracker.observe(
            true,
            r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32800,"message":"Request was cancelled"}}"#,
            started_at + Duration::from_millis(10),
        ),
        Some(Duration::from_millis(10))
    );
    assert_eq!(tracker.pending_request_count(), 0);
}

#[test]
fn test_rpc_request_tracker_bounds_unanswered_requests() {
    let mut tracker = TestRpcRequestTracker::new();
    let started_at = Instant::now();
    let max_pending_requests = TestRpcRequestTracker::max_pending_requests();

    for id in 0..=max_pending_requests {
        tracker.observe(
            false,
            &format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"textDocument/hover"}}"#),
            started_at + Duration::from_nanos(id as u64),
        );
    }

    assert_eq!(tracker.pending_request_count(), max_pending_requests);
    assert_eq!(
        tracker.observe(
            true,
            r#"{"jsonrpc":"2.0","id":0,"result":null}"#,
            started_at + Duration::from_secs(1),
        ),
        None
    );
    assert!(
        tracker
            .observe(
                true,
                r#"{"jsonrpc":"2.0","id":1,"result":null}"#,
                started_at + Duration::from_secs(1),
            )
            .is_some()
    );
}

#[test]
fn test_rpc_log_duration_proto_roundtrip() {
    let log_type = LanguageServerLogType::Rpc {
        received: true,
        elapsed: Some(Duration::from_micros(1234)),
    };

    assert_eq!(
        LanguageServerLogType::from_proto(log_type.to_proto()),
        log_type
    );
}

#[test]
fn test_glob_literal_prefix() {
    assert_eq!(glob_literal_prefix(Path::new("**/*.js")), Path::new(""));
    assert_eq!(
        glob_literal_prefix(Path::new("node_modules/**/*.js")),
        Path::new("node_modules")
    );
    assert_eq!(
        glob_literal_prefix(Path::new("foo/{bar,baz}.js")),
        Path::new("foo")
    );
    assert_eq!(
        glob_literal_prefix(Path::new("foo/bar/baz.js")),
        Path::new("foo/bar/baz.js")
    );

    #[cfg(target_os = "windows")]
    {
        assert_eq!(glob_literal_prefix(Path::new("**\\*.js")), Path::new(""));
        assert_eq!(
            glob_literal_prefix(Path::new("node_modules\\**/*.js")),
            Path::new("node_modules")
        );
        assert_eq!(
            glob_literal_prefix(Path::new("foo/{bar,baz}.js")),
            Path::new("foo")
        );
        assert_eq!(
            glob_literal_prefix(Path::new("foo\\bar\\baz.js")),
            Path::new("foo/bar/baz.js")
        );
    }
}

#[test]
fn test_multi_len_chars_normalization() {
    let mut label = CodeLabel::new(
        "myElˇ (parameter) myElˇ: {\n    foo: string;\n}".to_string(),
        0..6,
        vec![(0..6, HighlightId::new(1))],
    );
    ensure_uniform_list_compatible_label(&mut label);
    assert_eq!(
        label,
        CodeLabel::new(
            "myElˇ (parameter) myElˇ: { foo: string; }".to_string(),
            0..6,
            vec![(0..6, HighlightId::new(1))],
        )
    );
}

#[test]
fn test_completion_label_snippet_normalization() {
    for line_ending in ["\n", "\r\n", "\r"] {
        let text = "
            #[cfg(test)]
            mod tests {
                use super::*;

                #[test]
                fn test_name() {

                }
            }"
        .unindent()
        .replace('\n', line_ending);
        let name_start = text.find("test_name").expect("snippet has a test name");
        let text_len = text.len();
        let mut label = CodeLabel::new(
            text,
            0..text_len,
            vec![
                (0..12, HighlightId::new(1)),
                (name_start..name_start + 9, HighlightId::TABSTOP_REPLACE_ID),
            ],
        );

        ensure_uniform_list_compatible_label(&mut label);

        assert_eq!(
            label,
            CodeLabel::new(
                "#[cfg(test)] mod tests { use super::*; #[test] fn test_name() { } }".to_string(),
                0..67,
                vec![
                    (0..12, HighlightId::new(1)),
                    (50..59, HighlightId::TABSTOP_REPLACE_ID),
                ],
            ),
            "line ending: {line_ending:?}",
        );
    }
}

#[test]
fn test_completion_label_unicode_normalization() {
    for line_ending in ["\n", "\r\n", "\r"] {
        let text = "
            héllo {
                🦀value: 世界,
            }"
        .unindent()
        .replace('\n', line_ending);
        let value_start = text.find("🦀value").expect("label has a value");
        let type_start = text.find("世界").expect("label has a type");
        let text_len = text.len();
        let mut label = CodeLabel::new(
            text,
            value_start..value_start + 9,
            vec![
                (0..text_len, HighlightId::new(0)),
                (0..6, HighlightId::new(1)),
                (
                    value_start..value_start + 9,
                    HighlightId::TABSTOP_REPLACE_ID,
                ),
                (type_start..type_start + 6, HighlightId::new(2)),
            ],
        );

        ensure_uniform_list_compatible_label(&mut label);

        assert_eq!(
            label,
            CodeLabel::new(
                "héllo { 🦀value: 世界, }".to_string(),
                9..18,
                vec![
                    (0..29, HighlightId::new(0)),
                    (0..6, HighlightId::new(1)),
                    (9..18, HighlightId::TABSTOP_REPLACE_ID),
                    (20..26, HighlightId::new(2)),
                ],
            ),
            "line ending: {line_ending:?}",
        );
    }
}

#[test]
fn test_completion_label_whitespace_normalization() {
    for line_ending in ["\n", "\r\n", "\r", "\n\r", "\r\r\n"] {
        for before in ["", " ", " \t "] {
            for after in ["", " ", " \t "] {
                let mut label = CodeLabel::plain(format!("{before}{line_ending}{after}"), None);
                ensure_uniform_list_compatible_label(&mut label);
                assert_eq!(label, CodeLabel::plain(" ".to_string(), None));
            }
        }
    }

    for text in ["", " ", " \t ", "héllo  世界", "héllo\t世界"] {
        let mut label = CodeLabel::plain(text.to_string(), None);
        let expected = label.clone();
        ensure_uniform_list_compatible_label(&mut label);
        assert_eq!(label, expected);
    }
}

#[test]
fn test_trailing_newline_in_completion_documentation() {
    let doc =
        lsp::Documentation::String("Inappropriate argument value (of correct type).\n".to_string());
    let completion_doc: CompletionDocumentation = doc.into();
    assert!(
        matches!(completion_doc, CompletionDocumentation::SingleLine(s) if s == "Inappropriate argument value (of correct type).")
    );

    let doc = lsp::Documentation::String("  some value  \n".to_string());
    let completion_doc: CompletionDocumentation = doc.into();
    assert!(matches!(
        completion_doc,
        CompletionDocumentation::SingleLine(s) if s == "some value"
    ));
}

#[gpui::test]
async fn test_user_initialization_options_override_adapter_arrays(cx: &mut TestAppContext) {
    init_test(cx);

    let user_settings = serde_json::json!({
        "lsp": {
            "the-fake-language-server": {
                "initialization_options": {
                    "preview": {
                        "background": {
                            "enabled": true,
                            "args": ["--data-plane-host=127.0.0.1:23635", "--invert-colors=never"],
                        },
                    },
                    "plugins": ["user-plugin"],
                    "userOnly": ["user"],
                },
            },
        },
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            ".zed": {
                "settings.json": user_settings.to_string(),
            },
            "main.rs": "fn main() {}",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let sent_initialization_options = Arc::new(Mutex::new(None));
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-fake-language-server",
            initialization_options: Some(json!({
                "preview": {
                    "background": {
                        "args": ["--data-plane-host=127.0.0.1:23635", "--invert-colors=never"],
                        "partialRendering": true,
                    },
                },
                "plugins": ["default-plugin", "user-plugin"],
                "adapterOnly": [1, 2],
            })),
            initializer: Some(Box::new({
                let sent_initialization_options = sent_initialization_options.clone();
                move |fake_server| {
                    let sent_initialization_options = sent_initialization_options.clone();
                    fake_server.set_request_handler::<lsp::request::Initialize, _, _>(
                        move |params, _| {
                            *sent_initialization_options.lock() = params.initialization_options;
                            async move { Ok(lsp::InitializeResult::default()) }
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );
    cx.run_until_parked();

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    assert_eq!(
        sent_initialization_options.lock().take(),
        Some(json!({
            "preview": {
                "background": {
                    "enabled": true,
                    "args": ["--data-plane-host=127.0.0.1:23635", "--invert-colors=never"],
                    "partialRendering": true,
                },
            },
            "plugins": ["user-plugin"],
            "adapterOnly": [1, 2],
            "userOnly": ["user"],
        })),
    );
}

#[gpui::test]
async fn test_other_adapters_lsp_configuration_contributions_are_unioned(cx: &mut TestAppContext) {
    init_test(cx);

    let user_settings = serde_json::json!({
        "lsp": {
            "the-fake-language-server": {
                "initialization_options": {
                    "languages": ["user-lang"],
                    "userOnly": true,
                },
            },
        },
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            ".zed": {
                "settings.json": user_settings.to_string(),
            },
            "main.rs": "fn main() {}",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let main_server_name = LanguageServerName("the-fake-language-server".into());
    for (language, server_name, plugin, lang, memory) in [
        ("Vue", "vue-language-server", "vue-plugin", "vue", 4096),
        (
            "Astro",
            "astro-language-server",
            "astro-plugin",
            "astro",
            2048,
        ),
    ] {
        let contribution = json!({
            "tsserver": {
                "globalPlugins": ["shared-plugin", plugin],
                "maxMemory": memory,
            },
            "languages": [lang],
        });
        language_registry.register_fake_lsp_adapter(
            language,
            FakeLspAdapter {
                name: server_name,
                additional_initialization_options: HashMap::from_iter([(
                    main_server_name.clone(),
                    contribution.clone(),
                )]),
                additional_workspace_configuration: HashMap::from_iter([(
                    main_server_name.clone(),
                    contribution,
                )]),
                ..FakeLspAdapter::default()
            },
        );
    }

    let sent_initialization_options = Arc::new(Mutex::new(None));
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-fake-language-server",
            initialization_options: Some(json!({
                "tsserver": {
                    "globalPlugins": ["default-plugin"],
                },
                "languages": ["default-lang"],
            })),
            initializer: Some(Box::new({
                let sent_initialization_options = sent_initialization_options.clone();
                move |fake_server| {
                    let sent_initialization_options = sent_initialization_options.clone();
                    fake_server.set_request_handler::<lsp::request::Initialize, _, _>(
                        move |params, _| {
                            *sent_initialization_options.lock() = params.initialization_options;
                            async move { Ok(lsp::InitializeResult::default()) }
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );
    cx.run_until_parked();

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut fake_server = fake_servers.next().await.unwrap();
    let workspace_configuration = fake_server
        .receive_notification::<lsp::notification::DidChangeConfiguration>()
        .await
        .settings;
    cx.run_until_parked();

    assert_eq!(
        sent_initialization_options.lock().take(),
        Some(json!({
            "tsserver": {
                "globalPlugins": ["default-plugin", "shared-plugin", "astro-plugin", "vue-plugin"],
                "maxMemory": 4096,
            },
            "languages": ["user-lang"],
            "userOnly": true,
        })),
    );
    assert_eq!(
        workspace_configuration,
        json!({
            "tsserver": {
                "globalPlugins": ["shared-plugin", "astro-plugin", "vue-plugin"],
                "maxMemory": 4096,
            },
            "languages": ["astro", "vue"],
        }),
    );
}

#[gpui::test]
async fn test_initialization_options_contributions_without_own_options(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/the-root"), json!({ "main.rs": "fn main() {}" }))
        .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let contribution = json!({
        "tsserver": {
            "globalPlugins": ["vue-plugin"],
        },
    });
    language_registry.register_fake_lsp_adapter(
        "Vue",
        FakeLspAdapter {
            name: "vue-language-server",
            additional_initialization_options: HashMap::from_iter([(
                LanguageServerName("the-fake-language-server".into()),
                contribution.clone(),
            )]),
            ..FakeLspAdapter::default()
        },
    );

    let sent_initialization_options = Arc::new(Mutex::new(None));
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-fake-language-server",
            initialization_options: None,
            initializer: Some(Box::new({
                let sent_initialization_options = sent_initialization_options.clone();
                move |fake_server| {
                    let sent_initialization_options = sent_initialization_options.clone();
                    fake_server.set_request_handler::<lsp::request::Initialize, _, _>(
                        move |params, _| {
                            *sent_initialization_options.lock() =
                                Some(params.initialization_options);
                            async move { Ok(lsp::InitializeResult::default()) }
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );
    cx.run_until_parked();

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    assert_eq!(
        sent_initialization_options.lock().take(),
        Some(Some(contribution)),
    );
}

async fn project_with_rust_server(
    fs: Arc<FakeFs>,
    root: &str,
    first_file: &str,
    cx: &mut TestAppContext,
) -> (Entity<Project>, LanguageServerId) {
    let project = Project::test(fs, [root.as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(first_file, cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    let server_id = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .next()
            .unwrap()
            .0
    });
    (project, server_id)
}

async fn project_with_python_server(cx: &mut TestAppContext) -> (Arc<FakeFs>, Entity<Project>) {
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "first": { "pyproject.toml": "", "main.py": "first = 1" },
            "second": { "pyproject.toml": "", "main.py": "second = 2" },
            "third": { "pyproject.toml": "", "main.py": "third = 3" }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(super::python_lang(fs.clone()));

    (fs, project)
}

async fn set_folder_change_registration(
    server: &lsp::FakeLanguageServer,
    id: &str,
    registered: bool,
) {
    let id = id.to_owned();
    let method = "workspace/didChangeWorkspaceFolders".to_owned();
    if registered {
        server
            .request::<lsp::request::RegisterCapability>(
                lsp::RegistrationParams {
                    registrations: vec![lsp::Registration {
                        id,
                        method,
                        register_options: None,
                    }],
                },
                lsp::DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await
            .into_response()
            .expect("folder changes should be registered");
    } else {
        server
            .request::<lsp::request::UnregisterCapability>(
                lsp::UnregistrationParams {
                    unregisterations: vec![lsp::Unregistration { id, method }],
                },
                lsp::DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await
            .into_response()
            .expect("folder changes should be unregistered");
    }
}

fn status_configuration(
    project: &Entity<Project>,
    server_id: LanguageServerId,
    cx: &TestAppContext,
) -> Option<serde_json::Value> {
    project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .find(|(id, _)| *id == server_id)
            .and_then(|(_, status)| status.configuration.clone())
    })
}

fn status_workspace_folders(
    project: &Entity<Project>,
    server_id: LanguageServerId,
    cx: &TestAppContext,
) -> BTreeSet<Uri> {
    project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .find(|(id, _)| *id == server_id)
            .map(|(_, status)| status.workspace_folders.clone())
            .expect("language server status should exist")
    })
}

fn buffer_paths(buffer: &Entity<Buffer>, cx: &TestAppContext) -> (String, PathBuf) {
    buffer.read_with(cx, |buffer, cx| {
        let file = File::from_dyn(buffer.file()).unwrap();
        (file.path.as_unix_str().to_string(), file.abs_path(cx))
    })
}

fn worktree_roots(project: &Entity<Project>, cx: &TestAppContext) -> Vec<PathBuf> {
    project.read_with(cx, |project, cx| {
        project
            .worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    })
}

fn worktree_entries(project: &Entity<Project>, cx: &TestAppContext) -> Vec<String> {
    project.read_with(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap();
        worktree
            .read(cx)
            .snapshot()
            .entries(true, 0)
            .map(|entry| entry.path.as_unix_str().to_string())
            .collect()
    })
}

/// For the provided server, returns the pending workspace folder in case the
/// server is starting.
///
/// Will panic if the server with the provided `LanguageServerId` does not exist
/// or is already running.
#[track_caller]
fn pending_workspace_folders(
    project: &Entity<Project>,
    server_id: LanguageServerId,
    cx: &TestAppContext,
) -> BTreeSet<Uri> {
    let folders = project.read_with(cx, |project, cx| {
        let lsp_store = project.lsp_store().read(cx);
        let state = lsp_store
            .as_local()
            .expect("local LSP Store should exist")
            .language_servers
            .get(&server_id)
            .expect("language server with the provided id should exist");

        match state {
            LanguageServerState::Starting {
                pending_workspace_folders,
                ..
            } => Some(pending_workspace_folders.lock().clone()),
            LanguageServerState::Running { .. } => None,
        }
    });

    folders.expect("expected language server to still be starting")
}

fn workspace_folder_capabilities(
    change_notifications: Option<lsp::OneOf<bool, String>>,
) -> lsp::ServerCapabilities {
    lsp::ServerCapabilities {
        workspace: Some(lsp::WorkspaceServerCapabilities {
            workspace_folders: Some(lsp::WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications,
            }),
            ..lsp::WorkspaceServerCapabilities::default()
        }),
        ..lsp::ServerCapabilities::default()
    }
}

fn python_adapter_with_folder_changes() -> FakeLspAdapter {
    FakeLspAdapter {
        name: "basedpyright",
        capabilities: workspace_folder_capabilities(Some(lsp::OneOf::Left(true))),
        ..FakeLspAdapter::default()
    }
}

fn workspace_folder_changes(
    server: &mut lsp::FakeLanguageServer,
) -> Vec<lsp::WorkspaceFoldersChangeEvent> {
    let mut changes = Vec::new();
    while let Some(change) = server
        .try_receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
        .now_or_never()
        .flatten()
    {
        changes.push(change.event);
    }
    changes
}

fn entry_kinds(
    project: &Entity<Project>,
    paths: &[&str],
    cx: &TestAppContext,
) -> Vec<Option<EntryKind>> {
    project.read_with(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().expect("worktree should exist");
        let worktree = worktree.read(cx);
        paths
            .iter()
            .map(|path| {
                worktree
                    .entry_for_path(rel_path(path))
                    .map(|entry| entry.kind)
            })
            .collect()
    })
}

fn buffer_server_ids(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    cx: &mut TestAppContext,
) -> Vec<LanguageServerId> {
    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |lsp_store, cx| {
            buffer.update(cx, |buffer, cx| {
                lsp_store
                    .running_language_servers_for_local_buffer(buffer, cx)
                    .map(|(_, server)| server.server_id())
                    .collect()
            })
        })
    })
}

fn set_file_scan_exclusions(cx: &mut TestAppContext, exclusions: Vec<&str>) {
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.file_scan_exclusions = Some(SplicingVec(
                exclusions.into_iter().map(str::to_string).collect(),
            ));
        });
    });
}
