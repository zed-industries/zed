/// todo(windows)
/// The tests in this file assume that server_cx is running on Windows too.
/// We neead to find a way to test Windows-Non-Windows interactions.
use crate::headless_project::HeadlessProject;
use agent::{
    AgentTool, CopyPathTool, CopyPathToolInput, CreateDirectoryTool, DeletePathTool,
    DeletePathToolInput, ListDirectoryTool, ListDirectoryToolInput, MovePathTool,
    MovePathToolInput, NativeAgent, NativeAgentConnection, ReadFileTool, ReadFileToolInput,
    SkillTool, SkillToolInput, SkillToolOutput, Templates, ThreadStore, ToolCallEventStream,
    ToolCallEventStreamReceiver, ToolInput, WriteFileTool, WriteFileToolInput,
    skill_body_resolver_for_project, skills_resolver_for_project,
};
use agent_skills::SkillIndex;
use client::{Client, UserStore};
use clock::FakeSystemClock;
use collections::{HashMap, HashSet};
use language_model::{LanguageModelRegistry, LanguageModelToolResultContent};
use languages::rust_lang;

use editor::{
    Editor, MultiBuffer, PathKey, SelectionEffects,
    actions::{ConfirmCodeAction, ToggleCodeActions},
    code_context_menus::CodeContextMenu,
};
use extension::ExtensionHostProxy;
use fs::{FakeFs, Fs};
use futures::FutureExt as _;
use git::{
    Oid,
    repository::{CommitData, GitCommitTemplate, RepoPath, Worktree as GitWorktree},
};
use gpui::{
    AppContext as _, Entity, ImageSource, IntoElement as _, SharedString, TestAppContext,
    UpdateGlobal, VisualContext, img, px, size,
};
use http_client::{BlockedHttpClient, FakeHttpClient};
use language::{
    Buffer, Capability, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher,
    LanguageRegistry, LineEnding, OffsetRangeExt, Point, PointUtf16,
    language_settings::{AllLanguageSettings, ConfiguredLanguageServer, LanguageSettings},
};
use lsp::{
    CompletionContext, CompletionResponse, CompletionTriggerKind, DEFAULT_LSP_REQUEST_TIMEOUT,
    LanguageServerId, LanguageServerName,
};
#[cfg(not(windows))]
use project::{
    AgentId,
    context_server_store::{ContextServerStatus, ServerStatusChangedEvent},
};
use project::{
    CompletionSource, LanguageServerLogType, ProgressToken, Project, ProjectPath,
    agent_server_store::AgentServerCommand,
    buffer_store::BufferStoreEvent,
    image_store,
    lsp_store::{
        FormatTrigger, FormattedBuffers, LspFormatTarget, OpenLspBufferHandle,
        log_store::{GlobalLogStore, LanguageServerKind, LanguageServerLogKey, LogKind, LogStore},
    },
    search::{SearchQuery, SearchResult, SearchScope},
    worktree_store::WorktreeStoreEvent,
};
use remote::{ConnectionState, RemoteClient, RemoteClientEvent};
#[cfg(not(windows))]
use remote::{MOCK_STDIO_FRAME_HEX, command::RemoteCommand};
use rpc::{ErrorCode, ErrorExt as _, proto};
use serde_json::json;
use settings::{
    Formatter, FormatterList, LanguageServerFormatterSpecifier, LocalSettingsKind,
    LocalSettingsPath, Settings, SettingsLocation, SettingsStore, SplicingVec, WorktreeId,
    initial_server_settings_content,
};
use smol::stream::StreamExt;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use unindent::Unindent as _;
use util::{
    path,
    path_list::PathList,
    paths::{PathMatcher, PathStyle},
    rel_path::rel_path,
};

#[gpui::test]
async fn test_remote_auto_fetch(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    use project::{
        project_settings::ProjectSettings,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use std::time::Duration;

    cx.update(|cx| {
        let mut store = SettingsStore::test(cx);
        store
            .set_user_settings(
                r#"{"git":{"auto_fetch":{"enabled":true,"interval_secs":15}}}"#,
                cx,
            )
            .expect("valid client settings");
        cx.set_global(store);
    });
    server_cx.update(|cx| {
        trusted_worktrees::init(Default::default(), cx);
    });
    let fs = FakeFs::new(server_cx.executor());
    let dot_git = Path::new(path!("/project/.git"));
    fs.insert_tree(
        path!("/project"),
        json!({".git": {}, "README.md": "project"}),
    )
    .await;
    fs.insert_branches(dot_git, &["main", "origin/main"]);
    fs.set_remote_for_repo(dot_git, "origin", "https://example.com/repo.git");
    let fetches = fs
        .with_git_state(dot_git, false, |state| state.fetches.clone())
        .expect("repository exists");
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_server_settings(r#"{"git":{"auto_fetch":{"interval_secs":45}}}"#, cx)
                .expect("valid server settings");
        });
    });
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .expect("open remote project");
    cx.run_until_parked();
    server_cx.update(|cx| {
        let settings = ProjectSettings::get_global(cx).git.auto_fetch;
        assert!(
            settings.enabled,
            "forward existing user settings on connection"
        );
        assert_eq!(settings.interval_secs, 45);
    });
    server_cx.executor().advance_clock(Duration::from_secs(45));
    cx.run_until_parked();
    assert_eq!(
        fetches.lock().len(),
        0,
        "untrusted repositories must not fetch"
    );

    let (worktree_store, worktree_id) = headless.read_with(server_cx, |headless, cx| {
        let store = headless.worktree_store.clone();
        let id = store
            .read(cx)
            .worktrees()
            .next()
            .expect("host worktree exists")
            .read(cx)
            .id();
        (store, id)
    });
    let trusted =
        server_cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust store exists"));
    trusted.update(server_cx, |trusted, cx| {
        trusted.trust(
            &worktree_store,
            [PathTrust::Worktree(worktree_id)].into_iter().collect(),
            cx,
        );
    });
    cx.run_until_parked();
    let repository = project
        .read_with(cx, |project, cx| project.active_repository(cx))
        .expect("client repository exists");
    // Leave the client unaware of the new branch until fetch emits a Git event.
    fs.with_git_state(dot_git, false, |state| {
        state.branches.insert("fetched-branch".into());
    })
    .expect("repository exists");
    cx.run_until_parked();
    assert!(!repository.read_with(cx, |repository, _| {
        repository
            .branch_list
            .iter()
            .any(|branch| branch.name() == "fetched-branch")
    }));
    server_cx.executor().advance_clock(Duration::from_secs(15));
    cx.run_until_parked();
    assert_eq!(
        fetches.lock().len(),
        0,
        "server interval overrides client interval"
    );
    server_cx.executor().advance_clock(Duration::from_secs(30));
    cx.run_until_parked();
    assert_eq!(fetches.lock().len(), 1);
    assert!(repository.read_with(cx, |repository, _| {
        repository
            .branch_list
            .iter()
            .any(|branch| branch.name() == "fetched-branch")
    }));

    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{"git":{"auto_fetch":{"enabled":false,"interval_secs":15}}}"#,
                    cx,
                )
                .expect("disable auto-fetch on client");
        });
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(fetches.lock().len(), 1);

    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_server_settings(
                    r#"{"git":{"auto_fetch":{"enabled":true,"interval_secs":30}}}"#,
                    cx,
                )
                .expect("enable server override");
        });
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(30));
    cx.run_until_parked();
    assert_eq!(fetches.lock().len(), 2);

    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_server_settings("{}", cx)
                .expect("clear server override");
        });
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(
        fetches.lock().len(),
        2,
        "fall back to disabled client setting"
    );
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{"git":{"auto_fetch":{"enabled":true,"interval_secs":15}}}"#,
                    cx,
                )
                .expect("enable auto-fetch on client");
        });
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(15));
    cx.run_until_parked();
    assert_eq!(fetches.lock().len(), 3);

    trusted.update(server_cx, |trusted, cx| {
        trusted.restrict(
            worktree_store.downgrade(),
            [PathTrust::Worktree(worktree_id)].into_iter().collect(),
            cx,
        );
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(45));
    cx.run_until_parked();
    assert_eq!(
        fetches.lock().len(),
        3,
        "revoking trust stops subsequent fetches"
    );
}

#[gpui::test]
async fn test_basic_remote_editing(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                "README.md": "# project 2",
            },
        }),
    )
    .await;
    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", "fn one() -> usize { 0 }".into())],
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    // The client sees the worktree's contents.
    cx.executor().run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    worktree.update(cx, |worktree, _cx| {
        assert_eq!(
            worktree.paths().collect::<Vec<_>>(),
            vec![
                rel_path("README.md"),
                rel_path("src"),
                rel_path("src/lib.rs"),
            ]
        );
    });

    // The user opens a buffer in the remote worktree. The buffer's
    // contents are loaded from the remote filesystem.
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    let diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    diff.update(cx, |diff, cx| {
        assert_eq!(
            diff.base_text_string(cx).unwrap(),
            "fn one() -> usize { 0 }"
        );
    });

    buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "fn one() -> usize { 1 }");
        let ix = buffer.text().find('1').unwrap();
        buffer.edit([(ix..ix + 1, "100")], None, cx);
    });

    // The user saves the buffer. The new contents are written to the
    // remote filesystem.
    project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .unwrap();
    assert_eq!(
        fs.load("/code/project1/src/lib.rs".as_ref()).await.unwrap(),
        "fn one() -> usize { 100 }"
    );

    // A new file is created in the remote filesystem. The user
    // sees the new file.
    fs.save(
        path!("/code/project1/src/main.rs").as_ref(),
        &"fn main() {}".into(),
        Default::default(),
    )
    .await
    .unwrap();
    cx.executor().run_until_parked();
    worktree.update(cx, |worktree, _cx| {
        assert_eq!(
            worktree.paths().collect::<Vec<_>>(),
            vec![
                rel_path("README.md"),
                rel_path("src"),
                rel_path("src/lib.rs"),
                rel_path("src/main.rs"),
            ]
        );
    });

    // A file that is currently open in a buffer is renamed.
    fs.rename(
        path!("/code/project1/src/lib.rs").as_ref(),
        path!("/code/project1/src/lib2.rs").as_ref(),
        Default::default(),
    )
    .await
    .unwrap();
    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(&**buffer.file().unwrap().path(), rel_path("src/lib2.rs"));
    });
    let renamed_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib2.rs")), cx)
        })
        .await
        .unwrap();
    assert_eq!(renamed_buffer, buffer);

    fs.insert_file(
        path!("/code/project1/src/lib.rs"),
        b"fn two() -> usize { 2 }".to_vec(),
    )
    .await;
    cx.run_until_parked();

    let recreated_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    assert_ne!(recreated_buffer, buffer);
    recreated_buffer.read_with(cx, |buffer, _| {
        assert_eq!(&**buffer.file().unwrap().path(), rel_path("src/lib.rs"));
        assert_eq!(buffer.text(), "fn two() -> usize { 2 }");
    });
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(&**buffer.file().unwrap().path(), rel_path("src/lib2.rs"));
        assert_eq!(buffer.text(), "fn one() -> usize { 100 }");
    });

    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib2.rs", "fn one() -> usize { 100 }".into())],
    );
    cx.executor().run_until_parked();
    diff.update(cx, |diff, cx| {
        assert_eq!(
            diff.base_text_string(cx).unwrap(),
            "fn one() -> usize { 100 }"
        );
    });
}

#[gpui::test]
async fn test_remote_buffer_path_swap(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code/project"),
        json!({ "a.txt": "first", "b.txt": "second" }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let session = headless.read_with(server_cx, |headless, _| headless.session.clone());
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let first_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("a.txt")), cx)
        })
        .await
        .unwrap();
    let second_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("b.txt")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    for updates in [
        [(&first_buffer, "b.txt"), (&second_buffer, "a.txt")],
        [(&second_buffer, "b.txt"), (&first_buffer, "a.txt")],
    ] {
        for (buffer, path) in updates {
            let message = buffer.read_with(cx, |buffer, cx| {
                let mut file = buffer.file().unwrap().to_proto(cx);
                file.path = path.to_owned();
                proto::UpdateBufferFile {
                    project_id: proto::REMOTE_SERVER_PROJECT_ID,
                    buffer_id: buffer.remote_id().to_proto(),
                    file: Some(file),
                }
            });
            session.send(message).unwrap();
            cx.run_until_parked();
        }
        for (buffer, path) in updates {
            buffer.read_with(cx, |buffer, _| {
                assert_eq!(&**buffer.file().unwrap().path(), rel_path(path));
            });
            project.read_with(cx, |project, cx| {
                assert_eq!(
                    project.get_open_buffer(&(worktree_id, rel_path(path)).into(), cx),
                    Some(buffer.clone())
                );
            });
        }
    }
}

#[gpui::test]
async fn test_remote_telemetry_event_forwarding(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    // This mirrors `init_test`, but retains the server-side session so the test
    // can drive a forwarded telemetry event over the proto channel (as
    // `init_telemetry_forwarding` does on a real remote server).
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree(
            path!("/code"),
            json!({ "project1": { "README.md": "# project 1" } }),
        )
        .await;

    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

    let (opts, server_session, _) = RemoteClient::fake_server(cx, server_cx);
    let http_client = Arc::new(BlockedHttpClient);
    let languages = Arc::new(LanguageRegistry::new(cx.executor()));
    let proxy = Arc::new(ExtensionHostProxy::new());
    server_cx.update(HeadlessProject::init);
    let headless = server_cx.new(|cx| {
        HeadlessProject::new(
            crate::HeadlessAppState {
                session: server_session.clone(),
                fs: server_fs.clone(),
                http_client,
                managed_resources: HeadlessProject::create_managed_resources(
                    server_session.clone(),
                    cx,
                ),
                languages,
                extension_host_proxy: proxy,
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });

    let ssh = RemoteClient::connect_mock(opts, cx).await;
    let project = build_project(ssh, cx);
    project
        .update(cx, {
            let headless = headless.clone();
            |_, cx| cx.on_release(|_, _| drop(headless))
        })
        .detach();

    // The remote server forwards a bare `FlexibleEvent` as JSON; mirror that
    // here by sending the proto message the forwarding task would send.
    let event_json = json!({
        "event_type": "fs_watcher_poll",
        "event_properties": { "path": "/code/project1" },
    })
    .to_string();
    server_session
        .send(proto::TelemetryEvent {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            event_json,
        })
        .unwrap();
    cx.executor().run_until_parked();

    let events = project.read_with(cx, |project, _| {
        project.client().telemetry().queued_events()
    });
    assert_eq!(
        events.len(),
        1,
        "the forwarded event should be reported once"
    );
    let event = &events[0];
    assert_eq!(event.event_type, "fs_watcher_poll");
    // The event's original properties survive the round-trip.
    assert_eq!(
        event.event_properties.get("path"),
        Some(&serde_json::Value::String("/code/project1".to_string()))
    );
    // The client stamps the remote host metadata it learned at connection time.
    // The mock connection reports a Linux/x86_64 host over a "mock" connection.
    assert_eq!(
        event.event_properties.get("remote"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(
        event.event_properties.get("remote_connection_type"),
        Some(&serde_json::Value::String("mock".to_string()))
    );
    assert_eq!(
        event.event_properties.get("remote_os_name"),
        Some(&serde_json::Value::String("Linux".to_string()))
    );
    assert_eq!(
        event.event_properties.get("remote_architecture"),
        Some(&serde_json::Value::String("x86_64".to_string()))
    );
}

async fn do_search_and_assert(
    project: &Entity<Project>,
    query: &str,
    files_to_include: PathMatcher,
    match_full_paths: bool,
    expected_paths: &[&str],
    mut cx: TestAppContext,
) -> Vec<Entity<Buffer>> {
    let query = query.to_string();
    let receiver = project.update(&mut cx, |project, cx| {
        project.search(
            SearchQuery::text(
                query,
                false,
                true,
                false,
                files_to_include,
                Default::default(),
                match_full_paths,
                None,
            )
            .unwrap(),
            cx,
        )
    });

    let mut buffers = Vec::new();
    for expected_path in expected_paths {
        let buffer = loop {
            let response = receiver.rx.recv().await.unwrap();
            match response {
                SearchResult::Buffer { buffer, .. } => break buffer,
                SearchResult::LimitReached => panic!("incorrect result"),
                SearchResult::WaitingForScan | SearchResult::Searching => continue,
            }
        };
        buffer.update(&mut cx, |buffer, cx| {
            assert_eq!(
                buffer.file().unwrap().full_path(cx).to_string_lossy(),
                *expected_path
            )
        });
        buffers.push(buffer);
    }

    assert!(receiver.rx.recv().await.is_err());
    buffers
}

struct RemoteImageTestView {
    source: ImageSource,
}

impl gpui::Render for RemoteImageTestView {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        img(self.source.clone())
    }
}

#[gpui::test]
async fn test_remote_project_image_source(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project": {
                "docs": {
                    "image.ppm": "P3\n1 1\n255\n255 0 0\n",
                    "image.svg": r#"<?xml version="1.0"?>
                        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1">
                            <rect width="1" height="1" fill="red"/>
                        </svg>"#
                }
            }
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("remote worktree should open");
    let worktree_id = worktree.read_with(cx, |worktree, _cx| worktree.id());
    for image_path in ["docs/image.ppm", "docs/image.svg"] {
        let source = image_store::project_image_source(
            project.downgrade(),
            ProjectPath {
                worktree_id,
                path: rel_path(image_path).into(),
            },
        );
        let ImageSource::Custom(load_image) = source else {
            panic!("expected a project-backed image source");
        };
        let loaded_bytes = Arc::new(std::sync::Mutex::new(None));
        let observed_source = ImageSource::from({
            let loaded_bytes = loaded_bytes.clone();
            move |window: &mut gpui::Window, cx: &mut gpui::App| {
                let result = load_image(window, cx);
                if let Some(Ok(image)) = &result {
                    *loaded_bytes.lock().expect("loaded image mutex poisoned") =
                        image.as_bytes(0).map(ToOwned::to_owned);
                }
                result
            }
        });

        let (view, cx) = cx.add_window_view(|_window, _cx| RemoteImageTestView {
            source: observed_source,
        });
        cx.draw(Default::default(), size(px(10.), px(10.)), {
            let view = view.clone();
            move |_, _| view.into_any_element()
        });
        cx.run_until_parked();
        cx.draw(Default::default(), size(px(10.), px(10.)), move |_, _| {
            view.into_any_element()
        });

        let loaded_bytes = loaded_bytes.lock().expect("loaded image mutex poisoned");
        let bytes = loaded_bytes.as_ref().expect("remote image should render");
        let pixel_count = if image_path.ends_with(".ppm") { 1 } else { 4 };
        assert_eq!(bytes, &[0, 0, 255, 255].repeat(pixel_count), "{image_path}");
    }
}

#[gpui::test]
async fn test_remote_project_search(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let buffers = do_search_and_assert(
        &project,
        "project",
        Default::default(),
        false,
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;
    let buffer = buffers.into_iter().next().unwrap();

    // test that the headless server is tracking which buffers we have open correctly.
    cx.run_until_parked();
    headless.update(server_cx, |headless, cx| {
        assert!(headless.buffer_store.read(cx).has_shared_buffers())
    });
    do_search_and_assert(
        &project,
        "project",
        Default::default(),
        false,
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;
    server_cx.run_until_parked();
    cx.update(|_| {
        drop(buffer);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    headless.update(server_cx, |headless, cx| {
        assert!(!headless.buffer_store.read(cx).has_shared_buffers())
    });

    do_search_and_assert(
        &project,
        "project",
        Default::default(),
        false,
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;
}

#[gpui::test]
async fn test_remote_project_search_backpressure_survives_cancellation(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let files = (0..4)
        .map(|directory| {
            let files = (0..128)
                .map(|index| (format!("{index:03}.txt"), json!("testing rust-analyzer")))
                .collect::<serde_json::Map<_, _>>();
            (directory.to_string(), serde_json::Value::Object(files))
        })
        .collect::<serde_json::Map<_, _>>();
    fs.insert_tree(path!("/code/project"), serde_json::Value::Object(files))
        .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("remote worktree should open");
    cx.run_until_parked();

    let client = project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    let pause_incoming = client.request(proto::Ping {});
    cx.run_until_parked();
    let received_buffers = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let received_buffers = received_buffers.clone();
        let buffer_store = project.read(cx).buffer_store().clone();
        cx.subscribe(&buffer_store, move |_, event, cx| {
            if let BufferStoreEvent::BufferAdded(buffer) = event {
                received_buffers
                    .borrow_mut()
                    .push(buffer.read(cx).remote_id());
            }
        })
    });

    let shared_buffers = |cx: &mut TestAppContext| {
        headless.read_with(cx, |headless, cx| {
            let store = headless.buffer_store.read(cx);
            let mut ids = store
                .buffers()
                .filter_map(|buffer| {
                    let id = buffer.read(cx).remote_id();
                    store.is_shared(id, cx).then_some(id)
                })
                .collect::<Vec<_>>();
            ids.sort();
            ids
        })
    };
    let mut first_batch = None;
    let mut searches = Vec::new();
    for directory in 0..4 {
        let query = SearchQuery::text(
            "testing".to_string(),
            false,
            true,
            false,
            PathMatcher::new([format!("{directory}/**")], PathStyle::local()).unwrap(),
            PathMatcher::default(),
            false,
            None,
        )
        .unwrap();
        searches.push(project.update(cx, |project, cx| project.search(query, cx)));
        cx.run_until_parked();
        let shared = shared_buffers(server_cx);
        if let Some(first_batch) = &first_batch {
            assert_eq!(&shared, first_batch);
        } else {
            assert!(!shared.is_empty());
            assert!(
                shared.len() <= 64,
                "queued {} buffers without an acknowledgement",
                shared.len()
            );
            first_batch = Some(shared);
        }
        if directory >= 2 {
            searches.clear();
            cx.run_until_parked();
        }
    }

    let mut replacement = std::pin::pin!(do_search_and_assert(
        &project,
        "rust-analyzer",
        PathMatcher::new(["3/127.txt"], PathStyle::local()).unwrap(),
        false,
        &[path!("project/3/127.txt")],
        cx.clone(),
    ));
    assert!(replacement.as_mut().now_or_never().is_none());
    cx.run_until_parked();
    let mut expected_buffers = first_batch.unwrap();
    assert_eq!(shared_buffers(server_cx), expected_buffers);
    drop(pause_incoming);
    let buffers = replacement.await;
    expected_buffers.extend(
        buffers
            .iter()
            .map(|buffer| buffer.read_with(cx, |buffer, _| buffer.remote_id())),
    );
    expected_buffers.sort();
    cx.run_until_parked();
    received_buffers.borrow_mut().sort();
    assert_eq!(*received_buffers.borrow(), expected_buffers);
}

#[gpui::test]
async fn test_remote_project_search_limits_unacknowledged_bytes(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let text = format!("needle{}", "a".repeat(64 * 1024));
    let files = (0..64)
        .map(|index| (format!("{index:03}.txt"), json!(text)))
        .collect::<serde_json::Map<_, _>>();
    fs.insert_tree(path!("/code/project"), serde_json::Value::Object(files))
        .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("remote worktree should open");
    cx.run_until_parked();

    let client = project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    let pause_incoming = client.request(proto::Ping {});
    cx.run_until_parked();
    let expected_paths = (0..64)
        .map(|index| format!("project{}{index:03}.txt", std::path::MAIN_SEPARATOR))
        .collect::<Vec<_>>();
    let expected_paths = expected_paths
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut search = std::pin::pin!(do_search_and_assert(
        &project,
        "needle",
        PathMatcher::default(),
        false,
        &expected_paths,
        cx.clone(),
    ));
    let shared_bytes = |cx: &mut TestAppContext| {
        headless.read_with(cx, |headless, cx| {
            let store = headless.buffer_store.read(cx);
            store
                .buffers()
                .filter(|buffer| store.is_shared(buffer.read(cx).remote_id(), cx))
                .map(|buffer| buffer.read(cx).len())
                .sum::<usize>()
        })
    };
    assert!(search.as_mut().now_or_never().is_none());
    cx.run_until_parked();
    let first_batch_bytes = shared_bytes(server_cx);
    let pause_second_batch = client.request(proto::Ping {});
    cx.run_until_parked();
    drop(pause_incoming);
    cx.run_until_parked();
    let second_batch_bytes = shared_bytes(server_cx) - first_batch_bytes;
    assert!(
        (text.len()..1024 * 1024 + text.len()).contains(&second_batch_bytes),
        "shared {second_batch_bytes} bytes without an acknowledgement"
    );
    drop(pause_second_batch);
    search.await;
}

#[gpui::test]
async fn test_remote_buffer_transfer_owned_by_buffer_store(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let buffer_store = headless.read_with(server_cx, |headless, _| headless.buffer_store.clone());
    let buffer = buffer_store.update(server_cx, |store, cx| {
        store.create_local_buffer("needle", None, false, cx)
    });
    let buffer_id = buffer.read_with(server_cx, |buffer, _| buffer.remote_id());
    buffer.update(server_cx, |buffer, cx| buffer.edit([(6..6, "!")], None, cx));
    let remote_buffer = project.update(cx, |project, cx| {
        project
            .buffer_store()
            .update(cx, |store, cx| store.wait_for_remote_buffer(buffer_id, cx))
    });
    let transfer = buffer_store.update(server_cx, |store, cx| {
        store.create_buffer_for_peer(&buffer, proto::REMOTE_SERVER_PEER_ID, cx)
    });
    drop(transfer);
    server_cx.update(|_| drop(buffer));
    cx.run_until_parked();

    let remote_buffer = remote_buffer
        .now_or_never()
        .expect("the transfer should survive dropping its caller")
        .expect("the transferred buffer should load");
    remote_buffer.read_with(cx, |buffer, _| assert_eq!(buffer.text(), "needle!"));
}

#[gpui::test]
async fn test_remote_project_search_single_cpu(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    // Simulate a single-CPU environment (e.g. a devcontainer with 1 visible CPU).
    // This causes the worker pool in project search to spawn num_cpus - 1 = 0 workers,
    // which silently drops all search channels and produces zero results.
    server_cx.executor().set_num_cpus(1);

    let (project, _) = init_test(&fs, cx, server_cx).await;

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    do_search_and_assert(
        &project,
        "project",
        Default::default(),
        false,
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;
}

#[gpui::test]
async fn test_remote_project_search_inclusion(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "README.md": "# project 1",
            },
            "project2": {
                "README.md": "# project 2",
            },
        }),
    )
    .await;

    let (project, _) = init_test(&fs, cx, server_cx).await;

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project2"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    // Case 1: Test search with path matcher limiting to only one worktree
    let path_matcher = PathMatcher::new(
        &["project1/*.md".to_owned()],
        util::paths::PathStyle::local(),
    )
    .unwrap();
    do_search_and_assert(
        &project,
        "project",
        path_matcher,
        true, // should be true in case of multiple worktrees
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;

    // Case 2: Test search without path matcher, matching both worktrees
    do_search_and_assert(
        &project,
        "project",
        Default::default(),
        true, // should be true in case of multiple worktrees
        &[path!("project1/README.md"), path!("project2/README.md")],
        cx.clone(),
    )
    .await;
}

#[gpui::test]
async fn test_remote_project_search_reports_open_excluded_file_once(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "aaa.rs": "fn needle_aa() {}",
                "mmm.rs": "fn needle_mm() {}",
                "zzz.rs": "fn needle_zz() {}",
            },
            "outside.rs": "fn needle_outside() {}",
        }),
    )
    .await;
    fs.insert_symlink(path!("/code/project1/linked.rs"), "../outside.rs".into())
        .await;
    fs.insert_symlink(path!("/code/project1/alias.rs"), "aaa.rs".into())
        .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(vec!["**/mmm.rs".to_string()]));
            });
        });
    });

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let _excluded_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("mmm.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    worktree.read_with(cx, |worktree, _| {
        assert_eq!(
            worktree
                .entry_for_path(rel_path("mmm.rs"))
                .map(|entry| entry.id),
            None,
            "mmm.rs must have no worktree entry for this test to be meaningful"
        );
    });

    do_search_and_assert(
        &project,
        "needle",
        Default::default(),
        false,
        &[
            path!("project1/aaa.rs"),
            path!("project1/alias.rs"),
            path!("project1/linked.rs"),
            path!("project1/mmm.rs"),
            path!("project1/zzz.rs"),
        ],
        cx.clone(),
    )
    .await;

    let query = SearchQuery::text(
        "needle",
        false,
        true,
        false,
        Default::default(),
        Default::default(),
        false,
        SearchScope::Project {
            skip_symlinks: true,
        },
    )
    .expect("valid query");
    let results = project.update(cx, |project, cx| project.search(query, cx));
    let mut paths = Vec::new();
    while let Ok(result) = results.rx.recv().await {
        if let SearchResult::Buffer { buffer, .. } = result {
            paths.push(
                buffer.read_with(cx, |buffer, cx| buffer.file().expect("file").full_path(cx)),
            );
        }
    }
    assert_eq!(
        paths,
        [
            Path::new(path!("project1/aaa.rs")),
            Path::new(path!("project1/mmm.rs")),
            Path::new(path!("project1/zzz.rs"))
        ]
    );
}

#[gpui::test]
async fn test_remote_project_search_reports_untitled_buffer_once(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "aaa.rs": "fn needle_aa() {}",
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let untitled_buffer = project
        .update(cx, |project, cx| project.create_buffer(None, true, cx))
        .await
        .unwrap();
    untitled_buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "fn needle_untitled() {}")], None, cx)
    });
    cx.run_until_parked();

    let receiver = project.update(cx, |project, cx| {
        project.search(
            SearchQuery::text(
                "needle",
                false,
                true,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx,
        )
    });
    let mut result_buffers = Vec::new();
    while let Ok(result) = receiver.rx.recv().await {
        match result {
            SearchResult::Buffer { buffer, .. } => result_buffers.push(buffer),
            SearchResult::LimitReached => panic!("unexpected limit"),
            SearchResult::WaitingForScan | SearchResult::Searching => {}
        }
    }
    assert_eq!(
        result_buffers
            .iter()
            .filter(|buffer| **buffer == untitled_buffer)
            .count(),
        1,
        "an untitled buffer on a remote project must be searched by the server only, \
         not once per side"
    );
    assert_eq!(result_buffers.len(), 2);
}

#[gpui::test]
async fn test_remote_settings(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store.set_user_settings(
            r#"{
                "languages": {"Rust": {"language_servers": ["from-local-settings"]}},
                "terminal": {"shell": {"program": "client-shell"}}
            }"#,
            cx,
        )
    })
    .unwrap();

    cx.run_until_parked();

    server_cx.read(|cx| {
        assert_eq!(
            AllLanguageSettings::get_global(cx)
                .language(None, Some(&"Rust".into()), cx)
                .language_servers,
            [ConfiguredLanguageServer::new("from-local-settings")],
            "User language settings should be synchronized with the server settings"
        )
    });

    server_cx
        .update_global(|settings_store: &mut SettingsStore, cx| {
            settings_store.set_server_settings(
                r#"{
                    "languages": {"Rust": {"language_servers": ["from-server-settings"]}},
                    "terminal": {"shell": {"program": "remote-shell"}}
                }"#,
                cx,
            )
        })
        .unwrap();

    cx.run_until_parked();

    server_cx.read(|cx| {
        assert_eq!(
            AllLanguageSettings::get_global(cx)
                .language(None, Some(&"Rust".into()), cx)
                .language_servers,
            [ConfiguredLanguageServer::new("from-server-settings")],
            "Server language settings should take precedence over the user settings"
        )
    });

    let remote_client = project.read_with(cx, |project, _| project.remote_client());
    let remote_shell = if let Some(remote_client) = remote_client {
        remote_client
            .read_with(cx, |remote_client, _| {
                remote_client
                    .proto_client()
                    .request(proto::GetTerminalShell {
                        project_id: proto::REMOTE_SERVER_PROJECT_ID,
                        worktree_id: None,
                    })
            })
            .await
            .ok()
            .and_then(|response| response.shell)
            .and_then(|shell| task::shell_from_proto(shell).ok())
    } else {
        None
    };
    assert_eq!(
        remote_shell,
        Some(task::Shell::Program("remote-shell".to_string())),
        "Server terminal shell settings should take precedence over user settings"
    );

    fs.insert_tree(
        "/code/project1/.zed",
        json!({
            "settings.json": r#"
                  {
                    "languages": {"Rust":{"language_servers":["override-rust-analyzer"]}},
                    "lsp": {
                      "override-rust-analyzer": {
                        "binary": {
                          "path": "~/.cargo/bin/rust-analyzer"
                        }
                      }
                    }
                  }"#
        }),
    )
    .await;

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    server_cx.read(|cx| {
        let worktree_id = headless
            .read(cx)
            .worktree_store
            .read(cx)
            .worktrees()
            .next()
            .unwrap()
            .read(cx)
            .id();
        assert_eq!(
            AllLanguageSettings::get(
                Some(SettingsLocation {
                    worktree_id,
                    path: rel_path("src/lib.rs")
                }),
                cx
            )
            .language(None, Some(&"Rust".into()), cx)
            .language_servers,
            [ConfiguredLanguageServer::new("override-rust-analyzer")]
        )
    });

    cx.read(|cx| {
        assert_eq!(
            LanguageSettings::for_buffer(buffer.read(cx), cx).language_servers,
            [ConfiguredLanguageServer::new("override-rust-analyzer")]
        )
    });
}

#[gpui::test]
async fn test_remote_local_settings_survive_new_worktree(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".editorconfig": "root = true\n[*]\nindent_style = tab\ntab_width = 2\n",
                ".zed": {
                    "settings.json": r#"{"preferred_line_length": 42}"#
                },
                "src": {
                    "lib.rs": "fn one() -> usize {\n\t1\n}\n"
                }
            },
            "outside.rs": "fn two() -> usize { 2 }",
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;
    cx.update_global(|store: &mut SettingsStore, cx| {
        for worktree_id in [1, 2] {
            store
                .set_local_settings(
                    WorktreeId::from_usize(worktree_id),
                    LocalSettingsPath::InWorktree(Arc::from(rel_path("src"))),
                    LocalSettingsKind::Settings,
                    Some(r#"{"preferred_line_length": 7}"#),
                    cx,
                )
                .unwrap();
        }
    });

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    assert_eq!(worktree_id, WorktreeId::from_usize(1));
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let buffer_settings = |cx: &TestAppContext| {
        cx.read(|cx| {
            let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
            (
                settings.tab_size.get(),
                settings.hard_tabs,
                settings.preferred_line_length,
            )
        })
    };
    assert_eq!(buffer_settings(cx), (2, true, 42));

    let server_worktree_store =
        headless.read_with(server_cx, |headless, _| headless.worktree_store.clone());
    let (outside_worktree, _) = server_worktree_store
        .update(server_cx, |worktree_store, cx| {
            worktree_store.find_or_create_worktree(path!("/code/outside.rs"), false, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let outside_worktree_id = outside_worktree.read_with(server_cx, |worktree, _| worktree.id());
    assert_eq!(outside_worktree_id, WorktreeId::from_usize(2));

    assert_eq!(
        cx.read(|cx| {
            cx.global::<SettingsStore>()
                .local_settings(outside_worktree_id)
                .count()
        }),
        0
    );
    assert_eq!(buffer_settings(cx), (2, true, 42));
}

#[gpui::test]
async fn test_remote_lsp_data_dropped_with_buffer(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/code"), json!({ "lib.rs": "fn one() {}" }))
        .await;
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .unwrap();
    let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.latest_lsp_data(&buffer, cx);
        assert!(lsp_store.current_lsp_data(buffer_id).is_some());
    });

    drop(buffer);
    cx.update(|_| {});
    cx.executor().run_until_parked();
    lsp_store.update(cx, |lsp_store, _| {
        assert!(lsp_store.current_lsp_data(buffer_id).is_none());
    });
}

#[gpui::test]
async fn test_remote_lsp(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer", "fake-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              },
              "fake-analyzer": {
               "binary": {
                "path": "~/.cargo/bin/rust-analyzer"
               }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: lsp::ServerCapabilities {
                    completion_provider: Some(lsp::CompletionOptions::default()),
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        );
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "fake-analyzer",
                capabilities: lsp::ServerCapabilities {
                    completion_provider: Some(lsp::CompletionOptions::default()),
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions::default()),
                rename_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            None,
        )
    });

    let mut fake_second_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "fake-analyzer",
                capabilities: lsp::ServerCapabilities {
                    completion_provider: Some(lsp::CompletionOptions::default()),
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        );
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("fake-analyzer".into()),
            lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions::default()),
                rename_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    // Wait for the settings to synchronize
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let fake_lsp = fake_lsp.next().await.unwrap();
    let fake_second_lsp = fake_second_lsp.next().await.unwrap();

    cx.read(|cx| {
        assert_eq!(
            LanguageSettings::for_buffer(buffer.read(cx), cx).language_servers,
            [
                ConfiguredLanguageServer::new("rust-analyzer"),
                ConfiguredLanguageServer::new("fake-analyzer"),
            ]
        )
    });

    let buffer_id = cx.read(|cx| {
        let buffer = buffer.read(cx);
        assert_eq!(buffer.language().unwrap().name(), "Rust");
        buffer.remote_id()
    });

    server_cx.read(|cx| {
        let buffer = headless
            .read(cx)
            .buffer_store
            .read(cx)
            .get(buffer_id)
            .unwrap();

        assert_eq!(buffer.read(cx).language().unwrap().name(), "Rust");
    });

    server_cx.read(|cx| {
        let lsp_store = headless.read(cx).lsp_store.read(cx);
        assert_eq!(lsp_store.as_local().unwrap().language_servers.len(), 2);
    });

    fake_lsp.set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
        Ok(Some(CompletionResponse::Array(vec![lsp::CompletionItem {
            label: "boop".to_string(),
            ..Default::default()
        }])))
    });

    fake_second_lsp.set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
        Ok(Some(CompletionResponse::Array(vec![lsp::CompletionItem {
            label: "beep".to_string(),
            ..Default::default()
        }])))
    });

    let result = project
        .update(cx, |project, cx| {
            project.completions(
                &buffer,
                0,
                CompletionContext {
                    trigger_kind: CompletionTriggerKind::INVOKED,
                    trigger_character: None,
                },
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(
        result
            .into_iter()
            .flat_map(|response| response.completions)
            .map(|c| c.label.text)
            .collect::<Vec<_>>(),
        vec!["boop".to_string(), "beep".to_string()]
    );

    fake_lsp.set_request_handler::<lsp::request::Rename, _, _>(|_, _| async move {
        Ok(Some(lsp::WorkspaceEdit {
            changes: Some(
                [(
                    lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs")).unwrap(),
                    vec![lsp::TextEdit::new(
                        lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 6)),
                        "two".to_string(),
                    )],
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        }))
    });

    project
        .update(cx, |project, cx| {
            project.perform_rename(buffer.clone(), 3, "two".to_string(), None, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(buffer.text(), "fn two() -> usize { 1 }")
    })
}

#[gpui::test(iterations = 10)]
async fn test_remote_format_undo_order(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    // Columns: the row where the client types `X` during the first formatter's request, or `None`
    // if the server's user undoes the whitespace trim then, whether the client undoes `X` until the
    // format ends, whether that request fails, or times out if `None`, the number of requests, and
    // the text of `lib.rs` and `other.rs` after the client then types `Y`, and after each Undo.
    #[rustfmt::skip]
    let scenarios = [
        (Some(0), false, Some(true), 1, vec!["YXaabc\ndef\n\n", "aabc\ndef\n\n", "aabc  \ndef\n\n", "abc  \ndef\n\n"]),
        (Some(0), false, Some(false), 1, vec!["YXaabc\ndef\n\n", "aabc\ndef\n\n", "aabc  \ndef\n\n", "abc  \ndef\n\n"]),
        (Some(0), true, Some(false), 1, vec!["YXaabc\ndef\n\n", "aabc\ndef\n\n", "aabc  \ndef\n\n", "abc  \ndef\n\n"]),
        (Some(3), false, None, 1, vec!["aabc\ndef\n\nYX", "aabc\ndef\n\n", "aabc  \ndef\n\n", "abc  \ndef\n\n"]),
        (Some(3), false, Some(true), 2, vec!["aabc\nfdef\n\nYX", "aabc\nfdef\n\nX", "aabc\nfdef\n\n", "aabc  \ndef\n\n", "abc  \ndef\n\n"]),
        (None, false, Some(true), 1, vec!["Yaabc  \ndef\n\n", "aabc  \ndef\n\n", "abc  \ndef\n\n", "abc  \ndef\n\n"]),
    ];
    let language = rust_lang();
    for (typed_row, undone, outcome, request_count, texts) in scenarios {
        let fails = outcome == Some(true);
        let fs = FakeFs::new(server_cx.executor());
        let files = json!({ "lib.rs": "abc  \ndef\n", "other.rs": "" });
        fs.insert_tree(path!("/code/project"), files).await;
        let (project, headless) = init_test(&fs, cx, server_cx).await;
        let ((buffer, _handle), server_buffer, fake_server) =
            open_buffer_with_formatter(&project, &headless, &language, cx, server_cx).await;
        let worktree_id = buffer.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));
        let other_buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("other.rs")), cx)
            })
            .await
            .expect("buffer should open");
        // Long enough that the interval doesn't separate any edits.
        let group_interval = std::time::Duration::from_secs(10);
        let multi_buffer = cx.new(|cx| {
            let mut multi_buffer = MultiBuffer::new(Capability::ReadWrite);
            for (ix, buffer) in [&buffer, &other_buffer].into_iter().enumerate() {
                let range = Point::zero()..buffer.read(cx).max_point();
                let path = PathKey::sorted(ix as u64);
                multi_buffer.set_excerpts_for_path(path, buffer.clone(), [range], 0, cx);
            }
            multi_buffer.set_group_interval(group_interval, cx);
            multi_buffer
        });
        buffer.update(cx, |buffer, _| buffer.set_group_interval(group_interval));
        let type_at = |row: u32, text: &str, cx: &mut TestAppContext| {
            multi_buffer.update(cx, |multi_buffer, cx| {
                multi_buffer.start_transaction(cx);
                let start = Point::new(row, 0);
                multi_buffer.edit([(start..start, text)], None, cx);
                multi_buffer.end_transaction(cx);
            });
        };
        type_at(0, "a", cx);
        cx.run_until_parked();

        // The test holds this until the buffer has changed during the first request.
        let first_request = Arc::new(futures::lock::Mutex::new(()));
        let formatting_requests = Arc::new(AtomicUsize::new(0));
        fake_server.set_request_handler::<lsp::request::Formatting, _, _>({
            let (first_request, requests) = (first_request.clone(), formatting_requests.clone());
            move |_, _| {
                let first_request = first_request.clone();
                let first = requests.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    drop(first_request.lock().await);
                    anyhow::ensure!(!first || !fails, "the first formatter failed");
                    let start = lsp::Position::new(1, 0);
                    let edit = lsp::TextEdit::new(lsp::Range::new(start, start), "f".into());
                    Ok(Some(vec![edit]))
                }
            }
        });
        let mut first_request = Some(first_request.lock().await);
        let timeout = std::time::Duration::from_secs(5);
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        let format = lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.format_buffers(
                HashSet::from_iter([buffer.clone()]),
                LspFormatTarget::Buffers,
                true,
                FormatTrigger::Manual,
                Some(timeout),
                cx,
            )
        });
        cx.run_until_parked();
        if let Some(row) = typed_row {
            type_at(row, "X", cx);
            if undone {
                multi_buffer.update(cx, |multi_buffer, cx| multi_buffer.undo(cx));
            }
        } else {
            server_buffer.update(server_cx, |buffer, cx| buffer.undo(cx));
        }
        cx.run_until_parked();
        if outcome.is_none() {
            cx.executor().advance_clock(timeout);
        } else {
            first_request.take();
        }

        // The request itself fails if the failed format has no edits to return.
        let formatted = format.await;
        assert_eq!(formatted.is_err(), typed_row.is_none());
        let formatted = formatted.unwrap_or_else(|error| FormattedBuffers {
            error: Some(error),
            ..Default::default()
        });
        let error = formatted.error.map(|error| format!("{error:#}"));
        assert_eq!(
            error.is_some_and(|error| error.contains("the first formatter failed")),
            fails
        );
        let failure = project.read_with(cx, |project, cx| {
            project.last_formatting_failure(cx).map(str::to_string)
        });
        assert_eq!(failure.is_some(), fails);
        // An edit to the buffer during the first formatter skips the second one.
        assert_eq!(formatting_requests.load(Ordering::SeqCst), request_count);
        // Only the client can undo the format.
        assert_eq!(
            server_buffer.update(server_cx, |buffer, cx| buffer.undo(cx)),
            None
        );
        multi_buffer.update(cx, |multi_buffer, cx| {
            multi_buffer.push_transaction(&formatted.transaction.0, cx);
            multi_buffer.redo(cx);
        });
        type_at(typed_row.unwrap_or(0), "Y", cx);
        // The whitespace trim reached the client before it typed `X`, so `X` is undone first. The
        // client can't undo a trim that the server undid.
        multi_buffer.update(cx, |multi_buffer, cx| {
            for text in texts {
                assert_eq!(multi_buffer.read(cx).text(), text);
                multi_buffer.undo(cx);
            }
        });
    }
}

#[gpui::test(iterations = 10)]
async fn test_remote_format_times_out_waiting_for_edits(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    // The client types `X` and formats with a timeout of five seconds. The formatter never replies
    // if `X` is late, and fails otherwise.
    // Columns: whether `X` is late, or otherwise the trim, or `None` if the server's reply is lost,
    // after how many seconds the late edits arrive, after how many seconds the client's format
    // ends, whether that returns the trim, and the text in the end.
    let language = rust_lang();
    for (typing_is_late, arrives_after, ends_after, returned, text) in [
        (Some(false), 7, 6, false, "Xabc\n"),
        (Some(false), 3, 3, true, "Xabc\n"),
        (Some(true), 7, 5, false, "Xabc  \n"),
        (Some(true), 3, 5, true, "Xabc\n"),
        (None, 7, 6, false, "Xabc\n"),
    ] {
        let fs = FakeFs::new(server_cx.executor());
        fs.insert_tree(path!("/code/project"), json!({ "lib.rs": "abc  \n" }))
            .await;
        // The operations of the late updates, once the test starts to hold them.
        let held = Arc::new(parking_lot::Mutex::new(None::<Vec<proto::Operation>>));
        let hold = |from_client: bool| {
            let held = held.clone();
            move |envelope: &mut proto::Envelope| match &mut envelope.payload {
                Some(proto::envelope::Payload::UpdateBuffer(update)) => {
                    if typing_is_late == Some(from_client)
                        && let Some(held) = held.lock().as_mut()
                    {
                        held.append(&mut update.operations);
                    }
                }
                Some(proto::envelope::Payload::FormatBuffersResponse(_))
                    if typing_is_late.is_none() =>
                {
                    envelope.responding_to = None;
                }
                _ => {}
            }
        };
        let (project, headless) =
            init_test_with_connection_config(&fs, cx, server_cx, |options, cx| {
                remote::MockConnection::intercept_messages(options, cx, hold(true), hold(false))
            })
            .await;
        let ((buffer, _handle), server_buffer, fake_server) =
            open_buffer_with_formatter(&project, &headless, &language, cx, server_cx).await;
        fake_server.set_request_handler::<lsp::request::Formatting, _, _>(move |_, _| async move {
            if typing_is_late == Some(true) {
                futures::future::pending::<()>().await;
            }
            anyhow::bail!("formatter failed")
        });
        cx.run_until_parked();

        *held.lock() = Some(Vec::new());
        buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "X")], None, cx));
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        let format = lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.format_buffers(
                HashSet::from_iter([buffer.clone()]),
                LspFormatTarget::Buffers,
                true,
                FormatTrigger::Save,
                Some(std::time::Duration::from_secs(5)),
                cx,
            )
        });
        let mut ended_after = None;
        for seconds in 1..=7 {
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(1));
            if seconds == arrives_after {
                let operations = held.lock().take().unwrap();
                let operations = operations
                    .into_iter()
                    .map(|operation| language::proto::deserialize_operation(operation).unwrap());
                if typing_is_late == Some(true) {
                    server_buffer.update(server_cx, |buffer, cx| buffer.apply_ops(operations, cx));
                } else {
                    buffer.update(cx, |buffer, cx| buffer.apply_ops(operations, cx));
                }
                cx.run_until_parked();
            }
            if format.is_ready() {
                ended_after.get_or_insert(seconds);
            }
        }
        assert_eq!(ended_after, Some(ends_after));
        let formatted = format.await.unwrap();
        assert_eq!(formatted.error.is_some(), typing_is_late == Some(false));
        assert_eq!(formatted.transaction.0.contains_key(&buffer), returned);
        for (buffer, cx) in [(&buffer, &mut *cx), (&server_buffer, &mut *server_cx)] {
            assert_eq!(buffer.read_with(cx, |buffer, _| buffer.text()), text);
        }
    }
}

/// Opens `lib.rs`, whose language server is both its first and its second formatter. Returns the
/// client's buffer with its handle, the server's buffer, and the language server.
async fn open_buffer_with_formatter(
    project: &Entity<Project>,
    headless: &Entity<HeadlessProject>,
    language: &Arc<Language>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (
    (Entity<Buffer>, OpenLspBufferHandle),
    Entity<Buffer>,
    lsp::FakeLanguageServer,
) {
    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                let server = Formatter::LanguageServer(LanguageServerFormatterSpecifier::Current);
                settings.project.all_languages.defaults.formatter =
                    Some(FormatterList::Vec(vec![server.clone(), server]));
            });
        });
    });
    let capabilities = lsp::ServerCapabilities {
        document_formatting_provider: Some(lsp::OneOf::Left(true)),
        ..lsp::ServerCapabilities::default()
    };
    project.update(cx, |project, _| {
        project.languages().add(language.clone());
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName(SharedString::from("rust-analyzer")),
            capabilities,
            None,
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let (buffer, handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .expect("buffer should open with LSP");
    let fake_server = fake_servers.next().await.expect("LSP should start");
    let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());
    let server_buffer = headless.read_with(server_cx, |headless, cx| {
        headless.buffer_store.read(cx).get(buffer_id).unwrap()
    });
    ((buffer, handle), server_buffer, fake_server)
}

#[gpui::test]
async fn test_remote_completions_with_concurrent_edit(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code/project"),
        json!({ "lib.rs": "let x = foo.bar\n" }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let capabilities = lsp::ServerCapabilities {
        completion_provider: Some(lsp::CompletionOptions::default()),
        ..lsp::ServerCapabilities::default()
    };
    project.update(cx, |project, _| {
        project.languages().add(rust_lang());
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName(SharedString::from("rust-analyzer")),
            capabilities,
            Some(Box::new(|fake_server| {
                fake_server.set_request_handler::<lsp::request::Completion, _, _>(
                    |params, _| async move {
                        assert_eq!(
                            params.text_document_position.position,
                            lsp::Position::new(0, 8)
                        );
                        Ok(Some(CompletionResponse::Array(vec![
                            lsp::CompletionItem {
                                label: "boop".to_string(),
                                text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                                    range: lsp::Range::new(
                                        lsp::Position::new(0, 8),
                                        lsp::Position::new(0, 8),
                                    ),
                                    new_text: "boop".to_string(),
                                })),
                                ..lsp::CompletionItem::default()
                            },
                            lsp::CompletionItem {
                                label: "stale".to_string(),
                                ..lsp::CompletionItem::default()
                            },
                        ])))
                    },
                );
            })),
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .expect("buffer should open with LSP");
    fake_servers.next().await.expect("LSP should start");
    cx.run_until_parked();

    let completions = project.update(cx, |project, cx| {
        let completions = project.completions(
            &buffer,
            Point::new(0, 15),
            CompletionContext {
                trigger_kind: CompletionTriggerKind::INVOKED,
                trigger_character: None,
            },
            cx,
        );
        // Edit the buffer before the spawned request task runs, invalidating the requested position.
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(Point::new(0, 8)..Point::new(0, 15), "")], None, cx);
        });
        completions
    });

    let completions = completions.await.expect("completions should succeed");
    assert_eq!(
        completions
            .into_iter()
            .flat_map(|response| response.completions)
            .map(|completion| completion.label.text)
            .collect::<Vec<_>>(),
        vec!["boop".to_string()]
    );
}

#[gpui::test]
async fn test_remote_completion_resolve_edit_ranges(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code/project"),
        json!({ "lib.rs": "test(value1, value2)" }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let capabilities = lsp::ServerCapabilities {
        completion_provider: Some(lsp::CompletionOptions {
            resolve_provider: Some(true),
            ..lsp::CompletionOptions::default()
        }),
        ..lsp::ServerCapabilities::default()
    };
    project.update(cx, |project, _| {
        project.languages().add(rust_lang());
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName(SharedString::from("rust-analyzer")),
            capabilities,
            Some(Box::new(|fake_server| {
                fake_server.set_request_handler::<lsp::request::Completion, _, _>(
                    |params, _| async move {
                        assert_eq!(
                            params.text_document_position.position,
                            lsp::Position::new(0, 13)
                        );
                        Ok(Some(CompletionResponse::Array(vec![lsp::CompletionItem {
                            label: "value2=".to_string(),
                            ..lsp::CompletionItem::default()
                        }])))
                    },
                );
            })),
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .expect("buffer should open with LSP");
    let fake_server = fake_servers.next().await.expect("LSP should start");
    cx.run_until_parked();

    let explicit_replace_range =
        lsp::Range::new(lsp::Position::new(0, 12), lsp::Position::new(0, 19));
    let explicit_insert_range =
        lsp::Range::new(lsp::Position::new(0, 12), lsp::Position::new(0, 13));
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    for (resolved_edit, expected_insert_range, expected_replace_range, expected_text) in [
        (None, Some(13..13), 13..19, "value2="),
        (
            Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                range: explicit_replace_range,
                new_text: " value2=".to_string(),
            })),
            None,
            12..19,
            " value2=",
        ),
        (
            Some(lsp::CompletionTextEdit::InsertAndReplace(
                lsp::InsertReplaceEdit {
                    insert: explicit_insert_range,
                    replace: explicit_replace_range,
                    new_text: " value2=".to_string(),
                },
            )),
            Some(12..13),
            12..19,
            " value2=",
        ),
    ] {
        fake_server.set_request_handler::<lsp::request::ResolveCompletionItem, _, _>(
            move |mut item, _| {
                let resolved_edit = resolved_edit.clone();
                async move {
                    assert_eq!(item.label, "value2=");
                    item.documentation = Some(lsp::Documentation::String("resolved".to_string()));
                    item.text_edit = resolved_edit;
                    Ok(item)
                }
            },
        );
        let completions = project
            .update(cx, |project, cx| {
                project.completions(
                    &buffer,
                    13,
                    CompletionContext {
                        trigger_kind: CompletionTriggerKind::INVOKED,
                        trigger_character: None,
                    },
                    cx,
                )
            })
            .await
            .expect("completions should load")
            .into_iter()
            .flat_map(|response| response.completions)
            .collect::<Vec<_>>();
        assert_eq!(completions.len(), 1);
        buffer.read_with(cx, |buffer, _| {
            let completion = completions.first().expect("completion should exist");
            let CompletionSource::Lsp { insert_range, .. } = &completion.source else {
                panic!("expected LSP completion");
            };
            assert_eq!(
                *insert_range,
                Some(buffer.anchor_before(13)..buffer.anchor_after(13))
            );
            assert_eq!(
                completion.replace_range,
                buffer.anchor_before(13)..buffer.anchor_after(19)
            );
        });
        let completions = Rc::new(RefCell::new(completions.into_boxed_slice()));
        let did_resolve = lsp_store
            .update(cx, |lsp_store, cx| {
                lsp_store.resolve_completions(buffer.clone(), vec![0], completions.clone(), cx)
            })
            .await
            .expect("completion should resolve");
        assert!(did_resolve);
        buffer.read_with(cx, |buffer, _| {
            let completions = completions.borrow();
            let completion = completions.first().expect("completion should exist");
            let CompletionSource::Lsp {
                insert_range,
                resolved,
                lsp_completion,
                ..
            } = &completion.source
            else {
                panic!("expected LSP completion");
            };
            assert!(*resolved);
            assert_eq!(
                lsp_completion.documentation,
                Some(lsp::Documentation::String("resolved".to_string()))
            );
            assert_eq!(
                *insert_range,
                expected_insert_range
                    .map(|range| buffer.anchor_before(range.start)..buffer.anchor_after(range.end))
            );
            assert_eq!(
                completion.replace_range,
                buffer.anchor_before(expected_replace_range.start)
                    ..buffer.anchor_after(expected_replace_range.end)
            );
            assert_eq!(completion.new_text, expected_text);
        });
    }
}

#[gpui::test]
async fn test_remote_completion_context(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/code/project"), json!({ "lib.rs": "a." }))
        .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let capabilities = lsp::ServerCapabilities {
        completion_provider: Some(lsp::CompletionOptions {
            trigger_characters: Some(vec![".".to_string()]),
            ..lsp::CompletionOptions::default()
        }),
        ..lsp::ServerCapabilities::default()
    };
    project.update(cx, |project, _| {
        project.languages().add(rust_lang());
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });
    let contexts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName(SharedString::from("rust-analyzer")),
            capabilities,
            Some(Box::new({
                let contexts = contexts.clone();
                move |fake_server| {
                    let contexts = contexts.clone();
                    fake_server.set_request_handler::<lsp::request::Completion, _, _>(
                        move |params, _| {
                            contexts.lock().unwrap().push(params.context);
                            async move { Ok(None) }
                        },
                    );
                }
            })),
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .expect("buffer should open with LSP");
    fake_servers.next().await.expect("LSP should start");
    cx.run_until_parked();

    let trigger_character = |character: &str| CompletionContext {
        trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
        trigger_character: Some(character.to_string()),
    };
    for context in [trigger_character("."), trigger_character("!")] {
        project
            .update(cx, |project, cx| {
                project.completions(&buffer, 2, context, cx)
            })
            .await
            .expect("completions should load");
    }
    let invoked = CompletionContext {
        trigger_kind: CompletionTriggerKind::INVOKED,
        trigger_character: None,
    };
    assert_eq!(
        *contexts.lock().unwrap(),
        vec![Some(trigger_character(".")), Some(invoked)]
    );
}

#[gpui::test]
async fn test_remote_call_hierarchy(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn main() { helper(); }\nfn helper() {}\n"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: lsp::ServerCapabilities {
                    call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let fake_lsp = fake_lsp.next().await.unwrap();
    let test_uri = lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs")).unwrap();

    fake_lsp.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
        let uri = test_uri.clone();
        move |_, _| {
            let uri = uri.clone();
            async move {
                Ok(Some(vec![lsp::CallHierarchyItem {
                    name: "main".into(),
                    kind: lsp::SymbolKind::FUNCTION,
                    tags: None,
                    detail: Some("fn main()".into()),
                    uri,
                    range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 21)),
                    selection_range: lsp::Range::new(
                        lsp::Position::new(0, 3),
                        lsp::Position::new(0, 7),
                    ),
                    data: None,
                }]))
            }
        }
    });

    fake_lsp.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
        move |_, _| {
            let uri = test_uri.clone();
            async move {
                Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                    to: lsp::CallHierarchyItem {
                        name: "helper".into(),
                        kind: lsp::SymbolKind::FUNCTION,
                        tags: None,
                        detail: Some("fn helper()".into()),
                        uri,
                        range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(1, 13)),
                        selection_range: lsp::Range::new(
                            lsp::Position::new(1, 3),
                            lsp::Position::new(1, 9),
                        ),
                        data: None,
                    },
                    from_ranges: Vec::new(),
                }]))
            }
        }
    });

    let items = project
        .update(cx, |project, cx| {
            project.prepare_call_hierarchy(&buffer, PointUtf16::new(0, 3), cx)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "main");
    assert_eq!(items[0].buffer, buffer);
    items[0].buffer.read_with(cx, |item_buffer, _| {
        assert_eq!(
            items[0].selection_range.to_point(item_buffer),
            Point::new(0, 3)..Point::new(0, 7)
        );
    });

    let outgoing_calls = project
        .update(cx, |project, cx| {
            project.outgoing_calls(items[0].clone(), cx)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outgoing_calls.len(), 1);
    assert_eq!(outgoing_calls[0].to.name, "helper");
    assert_eq!(outgoing_calls[0].to.buffer, buffer);
    outgoing_calls[0].to.buffer.read_with(cx, |item_buffer, _| {
        assert_eq!(
            outgoing_calls[0].to.selection_range.to_point(item_buffer),
            Point::new(1, 3)..Point::new(1, 9)
        );
    });
}

#[gpui::test]
async fn test_remote_code_action_resolve(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
    });

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
            lsp::CodeActionOptions {
                resolve_provider: Some(true),
                ..lsp::CodeActionOptions::default()
            },
        )),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new(|fake_lsp| {
                fake_lsp.set_request_handler::<lsp::request::CodeActionRequest, _, _>(
                    |_, _| async move {
                        Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(
                            lsp::CodeAction {
                                title: "Use two".to_string(),
                                data: Some(serde_json::json!({ "id": "action" })),
                                ..lsp::CodeAction::default()
                            },
                        )]))
                    },
                );
                fake_lsp.set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>(
                    |mut action, _| async move {
                        action.edit = Some(lsp::WorkspaceEdit {
                            changes: Some(
                                [(
                                    lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs"))
                                        .unwrap(),
                                    vec![lsp::TextEdit::new(
                                        lsp::Range::new(
                                            lsp::Position::new(0, 3),
                                            lsp::Position::new(0, 6),
                                        ),
                                        "two".to_string(),
                                    )],
                                )]
                                .into_iter()
                                .collect(),
                            ),
                            ..lsp::WorkspaceEdit::default()
                        });
                        Ok(action)
                    },
                );
            })),
        );
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let cx = cx.add_empty_window();
    let workspace = cx.new_window_entity(|window, cx| {
        workspace::Workspace::test_new(project.clone(), window, cx)
    });
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
    });
    cx.run_until_parked();

    editor.update_in(cx, |editor, window, cx| {
        editor.change_selections(SelectionEffects::default(), window, cx, |s| {
            s.select_ranges([Point::new(0, 0)..Point::new(0, 0)]);
        });
    });
    cx.executor()
        .advance_clock(editor::CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
    cx.run_until_parked();

    editor.update_in(cx, |editor, window, cx| {
        editor.toggle_code_actions(
            &ToggleCodeActions {
                deployed_from: None,
                quick_launch: false,
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();

    editor.update(cx, |editor, _| assert!(editor.context_menu_visible()));

    let confirm_action = editor
        .update_in(cx, |editor, window, cx| {
            Editor::confirm_code_action(editor, &ConfirmCodeAction { item_ix: Some(0) }, window, cx)
        })
        .unwrap();
    confirm_action.await.unwrap();

    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "fn two() -> usize { 1 }");
    });
}

#[gpui::test]
async fn test_remote_code_lens_fetch_after_lsp_starts(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: None,
        }),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    // Prime the code lens cache while no LSP server exists on the host.
    // This simulates the race where the editor fetches code lenses during
    // initial paint before the language server has started.
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let initial_actions = lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap();
    assert_eq!(
        initial_actions.map(|a| a.len()),
        Some(0),
        "Before any LSP starts, code lenses should be empty"
    );

    // Now register the LSP on the host. This triggers server startup and
    // buffer registration, propagating capabilities to the client.
    server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new(|fake_lsp| {
                fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
                    |_, _| async move {
                        Ok(Some(vec![lsp::CodeLens {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 9),
                            ),
                            command: Some(lsp::Command {
                                title: "1 reference".to_string(),
                                command: "lens_cmd".to_string(),
                                arguments: None,
                            }),
                            data: None,
                        }]))
                    },
                );
            })),
        );
    });

    // Trigger re-evaluation of language servers for the already-open buffer.
    server_cx.update_entity(&headless, |headless, cx| {
        headless.lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.restart_all_language_servers(cx);
        });
    });
    cx.run_until_parked();

    // A subsequent fetch must bypass the stale (empty) cache now that a
    // new server is available.
    let actions = lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap();
    let actions = actions.expect("Should have code lens actions after LSP starts");
    assert_eq!(
        actions.len(),
        1,
        "Should have fetched one code lens from the newly started LSP"
    );
    assert_eq!(
        actions.values().next().unwrap().lsp_action.title(),
        "1 reference",
    );
}

#[gpui::test]
async fn test_remote_code_lens_refetch_after_refresh(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: None,
        }),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    let lens_generation = Arc::new(AtomicUsize::new(0));
    let mut fake_lsp_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new({
                let lens_generation = lens_generation.clone();
                move |fake_lsp| {
                    let lens_generation = lens_generation.clone();
                    fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
                        move |_, _| {
                            let generation = lens_generation.load(Ordering::Acquire);
                            async move {
                                Ok(Some(vec![lsp::CodeLens {
                                    range: lsp::Range::new(
                                        lsp::Position::new(0, 0),
                                        lsp::Position::new(0, 9),
                                    ),
                                    command: Some(lsp::Command {
                                        title: format!("{generation} references"),
                                        command: "lens_cmd".to_string(),
                                        arguments: None,
                                    }),
                                    data: None,
                                }]))
                            }
                        },
                    );
                }
            })),
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    let fake_lsp = fake_lsp_servers.next().await.unwrap();
    cx.run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let actions = lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap()
        .expect("Should have code lens actions after the initial fetch");
    assert_eq!(
        actions
            .values()
            .map(|action| action.lsp_action.title().to_owned())
            .collect::<Vec<_>>(),
        vec!["0 references".to_string()],
        "Expected the initial code lens data on the client",
    );

    lens_generation.store(1, Ordering::Release);
    fake_lsp
        .request::<lsp::request::CodeLensRefresh>((), DEFAULT_LSP_REQUEST_TIMEOUT)
        .await
        .into_response()
        .unwrap();
    cx.run_until_parked();

    let actions = lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap()
        .expect("Should have code lens actions after the refresh");
    assert_eq!(
        actions
            .values()
            .map(|action| action.lsp_action.title().to_owned())
            .collect::<Vec<_>>(),
        vec!["1 references".to_string()],
        "Expected the client to re-fetch code lens data after the server-initiated refresh, without any buffer edits",
    );
}

#[gpui::test]
async fn test_remote_lsp_data_cache_converges_with_multiple_servers(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                ".git": {},
                "src": {
                    "lib.rs": "fn two() -> usize { 2 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: None,
        }),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    let queried_uris = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut fake_lsp_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new({
                let queried_uris = queried_uris.clone();
                move |fake_lsp| {
                    let queried_uris = queried_uris.clone();
                    fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
                        move |params, _| {
                            queried_uris.lock().unwrap().push(params.text_document.uri);
                            async move {
                                Ok(Some(vec![lsp::CodeLens {
                                    range: lsp::Range::new(
                                        lsp::Position::new(0, 0),
                                        lsp::Position::new(0, 9),
                                    ),
                                    command: Some(lsp::Command {
                                        title: "the lens".to_string(),
                                        command: "lens_cmd".to_string(),
                                        arguments: None,
                                    }),
                                    data: None,
                                }]))
                            }
                        },
                    );
                }
            })),
        )
    });

    cx.run_until_parked();

    project.update(cx, |project, cx| {
        project.languages().add(rust_lang());
        cx.notify();
    });
    let mut buffers = Vec::new();
    let mut fake_lsps = Vec::new();
    for project_root in [path!("/code/project1"), path!("/code/project2")] {
        let worktree_id = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(project_root, true, cx)
            })
            .await
            .unwrap()
            .0
            .read_with(cx, |worktree, _| worktree.id());
        cx.run_until_parked();
        buffers.push(
            project
                .update(cx, |project, cx| {
                    project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
                })
                .await
                .unwrap(),
        );
        fake_lsps.push(fake_lsp_servers.next().await.unwrap());
        cx.run_until_parked();
    }
    let (buffer_1, _handle_1) = &buffers[0];
    let queried_lib_1 = vec![lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs")).unwrap()];

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.code_lens_actions(buffer_1, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        *queried_uris.lock().unwrap(),
        queried_lib_1,
        "Expected the initial fetch to query the buffer's own language server only",
    );

    lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.code_lens_actions(buffer_1, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        *queried_uris.lock().unwrap(),
        queried_lib_1,
        "Expected a repeated fetch to be served from the cache, despite the other worktree's server \
        never answering for this buffer",
    );

    let (buffer_1, _) = &buffers[0];
    buffer_1.update(cx, |buffer, cx| buffer.set_language(None, cx));
    cx.run_until_parked();
    let actions = lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.code_lens_actions(buffer_1, cx)
        })
        .await
        .unwrap()
        .expect("Should have code lens actions cached");
    assert_eq!(
        actions
            .values()
            .map(|action| action.lsp_action.title().to_owned())
            .collect::<Vec<_>>(),
        vec!["the lens".to_string()],
        "Expected the cached data to survive an empty relevant server set (buffer without a language)",
    );
    assert_eq!(
        *queried_uris.lock().unwrap(),
        queried_lib_1,
        "Expected no new queries for the buffer without a language",
    );
}

#[gpui::test]
async fn test_remote_per_server_refresh_queries_only_the_refreshed_server(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.fake": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: None,
        }),
        ..lsp::ServerCapabilities::default()
    };

    // Both the client and the headless registries need the language and the adapters:
    // the client filters relevant servers by adapter names, while the headless one
    // detects the buffer's language and starts the servers.
    let fake_language_config = || LanguageConfig {
        name: "Fake".into(),
        matcher: Arc::new(LanguageMatcher {
            path_suffixes: vec!["fake".into()],
            ..LanguageMatcher::default()
        }),
        ..LanguageConfig::default()
    };
    let fake_adapter =
        |server_name: &'static str, capabilities: &lsp::ServerCapabilities| FakeLspAdapter {
            name: server_name,
            capabilities: capabilities.clone(),
            ..FakeLspAdapter::default()
        };
    cx.update_entity(&project, |project, _| {
        project
            .languages()
            .register_test_language(fake_language_config());
        for server_name in ["server-a", "server-b"] {
            project
                .languages()
                .register_fake_lsp_adapter("Fake", fake_adapter(server_name, &capabilities));
        }
    });

    let request_counter = |fake_lsp: &mut lsp::FakeLanguageServer, counter: &Arc<AtomicUsize>| {
        let counter = counter.clone();
        fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(move |_, _| {
            counter.fetch_add(1, Ordering::Release);
            async move { Ok(Some(Vec::new())) }
        });
    };
    let lens_requests_a = Arc::new(AtomicUsize::new(0));
    let lens_requests_b = Arc::new(AtomicUsize::new(0));
    let (mut fake_lsp_servers_a, mut fake_lsp_servers_b) = server_cx.update(|cx| {
        let languages = &headless.read(cx).languages;
        languages.register_test_language(fake_language_config());
        for server_name in ["server-a", "server-b"] {
            languages.register_fake_lsp_adapter("Fake", fake_adapter(server_name, &capabilities));
        }
        let fake_lsp_servers_a = languages.register_fake_lsp_server(
            LanguageServerName("server-a".into()),
            capabilities.clone(),
            Some(Box::new({
                let lens_requests_a = lens_requests_a.clone();
                move |fake_lsp| request_counter(fake_lsp, &lens_requests_a)
            })),
        );
        let fake_lsp_servers_b = languages.register_fake_lsp_server(
            LanguageServerName("server-b".into()),
            capabilities.clone(),
            Some(Box::new({
                let lens_requests_b = lens_requests_b.clone();
                move |fake_lsp| request_counter(fake_lsp, &lens_requests_b)
            })),
        );
        (fake_lsp_servers_a, fake_lsp_servers_b)
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.fake")), cx)
        })
        .await
        .unwrap();
    let fake_lsp_a = fake_lsp_servers_a.next().await.unwrap();
    let _fake_lsp_b = fake_lsp_servers_b.next().await.unwrap();
    cx.run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap();
    assert_eq!(
        (
            lens_requests_a.load(Ordering::Acquire),
            lens_requests_b.load(Ordering::Acquire),
        ),
        (1, 1),
        "Expected the initial fetch to query both servers",
    );

    fake_lsp_a
        .request::<lsp::request::CodeLensRefresh>((), DEFAULT_LSP_REQUEST_TIMEOUT)
        .await
        .into_response()
        .unwrap();
    cx.run_until_parked();

    lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap();
    assert_eq!(
        (
            lens_requests_a.load(Ordering::Acquire),
            lens_requests_b.load(Ordering::Acquire),
        ),
        (2, 1),
        "Expected the refetch after a per-server refresh to query the refreshed server only",
    );
}

#[gpui::test]
async fn test_remote_code_lens_resolve(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.editor.code_lens = Some(settings::CodeLens::Menu);
            });
        });
    });

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: Some(true),
        }),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new(|fake_lsp| {
                fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
                    |_, _| async move {
                        Ok(Some(vec![lsp::CodeLens {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 9),
                            ),
                            command: None,
                            data: Some(serde_json::json!({ "id": "lens" })),
                        }]))
                    },
                );
                fake_lsp.set_request_handler::<lsp::request::CodeLensResolve, _, _>(
                    |lens, _| async move {
                        Ok(lsp::CodeLens {
                            command: Some(lsp::Command {
                                title: "1 reference".to_string(),
                                command: "noop".to_string(),
                                arguments: None,
                            }),
                            ..lens
                        })
                    },
                );
            })),
        );
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let cx = cx.add_empty_window();
    let workspace = cx.new_window_entity(|window, cx| {
        workspace::Workspace::test_new(project.clone(), window, cx)
    });
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
    });

    editor.update_in(cx, |editor, window, cx| {
        editor.change_selections(SelectionEffects::default(), window, cx, |s| {
            s.select_ranges([Point::new(0, 0)..Point::new(0, 0)]);
        });
    });
    cx.executor()
        .advance_clock(editor::CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
    cx.run_until_parked();

    editor.update_in(cx, |editor, window, cx| {
        editor.toggle_code_actions(
            &ToggleCodeActions {
                deployed_from: None,
                quick_launch: false,
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();

    editor.update(cx, |editor, _| {
        assert!(editor.context_menu_visible());
        let menu = editor.context_menu().borrow();
        let actions_menu = match menu.as_ref() {
            Some(CodeContextMenu::CodeActions(m)) => m,
            _ => panic!("Expected code actions menu to be visible"),
        };
        let item = actions_menu
            .actions
            .get(0)
            .expect("Expected at least one item in menu");
        assert_eq!(item.label(), "1 reference");
    });
}

#[gpui::test]
async fn test_remote_cancel_language_server_work(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                ..Default::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            Default::default(),
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let mut fake_lsp = fake_lsp.next().await.unwrap();

    // Cancelling all language server work for a given buffer
    {
        // Two operations, one cancellable and one not.
        fake_lsp
            .start_progress_with(
                "another-token",
                lsp::WorkDoneProgressBegin {
                    cancellable: Some(false),
                    ..Default::default()
                },
                DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await;

        let progress_token = "the-progress-token";
        fake_lsp
            .start_progress_with(
                progress_token,
                lsp::WorkDoneProgressBegin {
                    cancellable: Some(true),
                    ..Default::default()
                },
                DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await;

        cx.executor().run_until_parked();

        project.update(cx, |project, cx| {
            project.cancel_language_server_work_for_buffers([buffer.clone()], cx)
        });

        cx.executor().run_until_parked();

        // Verify the cancellation was received on the server side
        let cancel_notification = fake_lsp
            .receive_notification::<lsp::notification::WorkDoneProgressCancel>()
            .await;
        assert_eq!(
            cancel_notification.token,
            lsp::NumberOrString::String(progress_token.into())
        );
    }

    // Cancelling work by server_id and token
    {
        let server_id = fake_lsp.server.server_id();
        let progress_token = "the-progress-token";

        fake_lsp
            .start_progress_with(
                progress_token,
                lsp::WorkDoneProgressBegin {
                    cancellable: Some(true),
                    ..Default::default()
                },
                DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await;

        cx.executor().run_until_parked();

        project.update(cx, |project, cx| {
            project.cancel_language_server_work(
                server_id,
                Some(ProgressToken::String(SharedString::from(progress_token))),
                cx,
            )
        });

        cx.executor().run_until_parked();

        // Verify the cancellation was received on the server side
        let cancel_notification = fake_lsp
            .receive_notification::<lsp::notification::WorkDoneProgressCancel>()
            .await;
        assert_eq!(
            cancel_notification.token,
            lsp::NumberOrString::String(progress_token.to_owned())
        );
    }
}

#[gpui::test]
async fn test_remote_reload(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    let worktree_id = cx.update(|cx| worktree.read(cx).id());

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    fs.save(
        &PathBuf::from(path!("/code/project1/src/lib.rs")),
        &("bangles".to_string().into()),
        LineEnding::Unix,
    )
    .await
    .unwrap();

    cx.run_until_parked();

    buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "bangles");
        buffer.edit([(0..0, "a")], None, cx);
    });

    fs.save(
        &PathBuf::from(path!("/code/project1/src/lib.rs")),
        &("bloop".to_string().into()),
        LineEnding::Unix,
    )
    .await
    .unwrap();

    cx.run_until_parked();
    cx.update(|cx| {
        assert!(buffer.read(cx).has_conflict());
    });

    project
        .update(cx, |project, cx| {
            project.reload_buffers([buffer.clone()].into_iter().collect(), false, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    cx.update(|cx| {
        assert!(!buffer.read(cx).has_conflict());
    });
}

#[gpui::test]
async fn test_remote_resolve_path_in_buffer(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    // Even though we are not testing anything from project1, it is necessary to test if project2 is picking up correct worktree
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                ".git": {},
                "README.md": "# project 2",
                "src": {
                    "lib.rs": "fn two() -> usize { 2 }"
                }
            }
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;

    let _ = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    let (worktree2, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project2"), true, cx)
        })
        .await
        .unwrap();

    let worktree2_id = cx.update(|cx| worktree2.read(cx).id());

    cx.run_until_parked();

    let buffer2 = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree2_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    let path = project
        .update(cx, |project, cx| {
            project.resolve_path_in_buffer(path!("/code/project2/README.md"), &buffer2, cx)
        })
        .await
        .unwrap();
    assert!(path.is_file());
    assert_eq!(path.abs_path().unwrap(), path!("/code/project2/README.md"));

    let path = project
        .update(cx, |project, cx| {
            project.resolve_path_in_buffer("../README.md", &buffer2, cx)
        })
        .await
        .unwrap();
    assert!(path.is_file());
    assert_eq!(
        path.project_path().unwrap().clone(),
        (worktree2_id, rel_path("README.md")).into()
    );

    let path = project
        .update(cx, |project, cx| {
            project.resolve_path_in_buffer("../src", &buffer2, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        path.project_path().unwrap().clone(),
        (worktree2_id, rel_path("src")).into()
    );
    assert!(path.is_dir());
}

#[gpui::test]
async fn test_remote_resolve_abs_path(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                "README.md": "# project 2",
            },
        }),
    )
    .await;
    fs.insert_symlink(
        path!("/code/project1/linked"),
        PathBuf::from(path!("/code/project2")),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;

    let path = project
        .update(cx, |project, cx| {
            project.resolve_abs_path(path!("/code/project1/README.md"), cx)
        })
        .await
        .unwrap();

    assert!(path.is_file());
    assert_eq!(path.abs_path().unwrap(), path!("/code/project1/README.md"));

    let path = project
        .update(cx, |project, cx| {
            project.resolve_abs_path(path!("/code/project1/src"), cx)
        })
        .await
        .unwrap();

    assert!(path.is_dir());
    assert_eq!(path.abs_path().unwrap(), path!("/code/project1/src"));

    let path = project
        .update(cx, |project, cx| {
            project.resolve_abs_path(path!("/code/project1/DOESNOTEXIST"), cx)
        })
        .await;
    assert!(path.is_none());

    for path in [
        path!("/code/project1/../project2/README.md"),
        path!("/code/project1/linked/README.md"),
    ] {
        let resolved_path = project
            .update(cx, |project, cx| project.resolve_abs_path(path, cx))
            .await
            .expect("existing path should resolve without canonicalization");
        assert_eq!(resolved_path.abs_path(), Some(path));
        let resolved_file_path = project
            .update(cx, |project, cx| project.resolve_abs_file_path(path, cx))
            .await
            .expect("existing file path should resolve without canonicalization");
        assert_eq!(resolved_file_path.abs_path(), Some(path));
    }
}

#[gpui::test]
async fn test_resolve_abs_file_path_canonical(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {},
            "project2": {"README.md": "# project 2"},
        }),
    )
    .await;
    fs.insert_symlink(
        path!("/code/project1/linked"),
        PathBuf::from(path!("/code/project2")),
    )
    .await;

    let (remote_project, _headless) = init_test(&fs, cx, server_cx).await;
    let local_project = Project::test(fs, [], cx).await;
    for project in [remote_project, local_project] {
        let path = path!("/code/project1/linked/README.md");
        let resolved_path = project
            .update(cx, |project, cx| project.resolve_abs_path(path, cx))
            .await
            .expect("existing path should resolve without canonicalization");
        assert_eq!(resolved_path.abs_path(), Some(path));

        for path in [
            path!("/code/project1/linked"),
            path!("/code/project1/linked/missing.md"),
        ] {
            let resolved_path = project
                .update(cx, |project, cx| {
                    project.resolve_abs_file_path_canonical(path, cx)
                })
                .await
                .expect("missing files and directories should not cause resolution errors");
            assert!(resolved_path.is_none(), "{path}");
        }

        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/code/project2/README.md"), false, cx)
            })
            .await
            .expect("canonical file worktree should open");
        worktree.read_with(cx, |worktree, _| {
            assert!(!worktree.is_visible());
            assert!(worktree.is_single_file());
        });

        for path in [
            path!("/code/project1/../project2/README.md"),
            path!("/code/project1/linked/README.md"),
        ] {
            let resolved_path = project
                .update(cx, |project, cx| {
                    project.resolve_abs_file_path_canonical(path, cx)
                })
                .await
                .expect("existing file path should canonicalize without errors")
                .expect("existing path should resolve");
            assert!(resolved_path.is_file());
            assert_eq!(
                resolved_path.abs_path(),
                Some(path!("/code/project2/README.md")),
                "{path}"
            );
            let (opened_worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(
                        resolved_path.abs_path().expect("path should be absolute"),
                        false,
                        cx,
                    )
                })
                .await
                .expect("resolved file worktree should open");
            assert!(relative_path.is_empty());
            opened_worktree.read_with(cx, |opened_worktree, cx| {
                assert_eq!(opened_worktree.id(), worktree.read(cx).id(), "{path}");
                assert_eq!(project.read(cx).worktrees(cx).count(), 1);
            });
        }

        let (project_worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/code/project1"), true, cx)
            })
            .await
            .unwrap();
        let alias = project_worktree.read_with(cx, |worktree, _| {
            ProjectPath::from((worktree.id(), rel_path("linked/README.md")))
        });
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(alias.clone(), cx))
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "unsaved ")], None, cx);
        });

        let resolved = project
            .update(cx, |project, cx| {
                project.resolve_abs_file_link(path!("/code/project1//linked/README.md"), cx)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.project_path(), Some(&alias));
        let reopened = project
            .update(cx, |project, cx| {
                project.open_buffer(resolved.project_path().unwrap().clone(), cx)
            })
            .await
            .unwrap();
        assert_eq!(reopened, buffer);
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(buffer.text(), "unsaved # project 2");
            assert!(buffer.is_dirty());
        });
        project.read_with(cx, |project, cx| {
            assert_eq!(project.worktrees(cx).count(), 2);
        });
    }
}

#[gpui::test(iterations = 10)]
async fn test_canceling_buffer_opening(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();
    let worktree_id = worktree.read_with(cx, |tree, _| tree.id());

    // Open a buffer on the client but cancel after a random amount of time.
    let buffer = project.update(cx, |p, cx| {
        p.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
    });
    cx.executor().simulate_random_delay().await;
    drop(buffer);

    // Try opening the same buffer again as the client, and ensure we can
    // still do it despite the cancellation above.
    let buffer = project
        .update(cx, |p, cx| {
            p.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    buffer.read_with(cx, |buf, _| {
        assert_eq!(buf.text(), "fn one() -> usize { 1 }")
    });
}

#[gpui::test]
async fn test_removing_remote_worktree_keeps_remaining_repository_active(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "remaining": { ".git": {}, "file.txt": "remaining" },
            "active": { ".git": {}, "file.txt": "active" },
            "other": { ".git": {}, "file.txt": "other" },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let mut worktree_ids = HashMap::default();
    for name in ["remaining", "active", "other"] {
        let root = Path::new(path!("/code")).join(name);
        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(root, true, cx)
            })
            .await
            .expect("open remote worktree");
        worktree_ids.insert(name, worktree.read_with(cx, |worktree, _| worktree.id()));
    }
    cx.run_until_parked();

    let git_store = project.read_with(cx, |project, _| project.git_store().clone());
    let repository_for_name = |name: &str, cx: &mut TestAppContext| {
        let root = Path::new(path!("/code")).join(name);
        git_store.read_with(cx, |git_store, cx| {
            git_store
                .repositories()
                .values()
                .find(|repository| repository.read(cx).work_directory_abs_path.as_ref() == root)
                .cloned()
                .expect("remote repository is available")
        })
    };
    let active_repository = repository_for_name("active", cx);
    let remaining_repository = repository_for_name("remaining", cx);
    active_repository.update(cx, |repository, cx| repository.set_as_active_repository(cx));

    for (name, expected_repository, expected_count) in [
        ("other", Some(active_repository), 2),
        ("active", Some(remaining_repository), 1),
        ("remaining", None, 0),
    ] {
        let worktree_id = *worktree_ids.get(name).expect("remote worktree exists");
        project.update(cx, |project, cx| project.remove_worktree(worktree_id, cx));
        cx.run_until_parked();

        git_store.read_with(cx, |git_store, _| {
            assert_eq!(git_store.repositories().len(), expected_count);
            assert_eq!(
                git_store.active_repository(),
                expected_repository,
                "removing {name} should preserve a remaining active repository"
            );
        });
    }
}

#[gpui::test]
async fn test_adding_then_removing_then_adding_worktrees(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                "README.md": "# project 2",
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    let (worktree_2, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project2"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id_2 = worktree_2.read_with(cx, |tree, _| tree.id());

    project.update(cx, |project, cx| project.remove_worktree(worktree_id_2, cx));

    let (worktree_2, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project2"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();
    worktree_2.update(cx, |worktree, _cx| {
        assert!(worktree.is_visible());
        let entries = worktree.entries(true, 0).collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].path.as_unix_str(), "README.md")
    })
}

#[gpui::test]
async fn test_removing_missing_worktree_does_not_send_project_update(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "README.md": "# project 1",
            },
            "outside.txt": "not part of the project",
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    let (outside_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/outside.txt"), false, cx)
        })
        .await
        .unwrap();
    let outside_worktree_id = outside_worktree.read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let server_worktree_store =
        headless.read_with(server_cx, |headless, _| headless.worktree_store.clone());
    server_worktree_store.read_with(server_cx, |worktree_store, cx| {
        assert!(
            worktree_store
                .worktree_for_id(outside_worktree_id, cx)
                .is_some()
        );
    });

    // Releasing the client's handle removes the worktree on the server.
    cx.update(|_| drop(outside_worktree));
    cx.run_until_parked();
    server_worktree_store.read_with(server_cx, |worktree_store, cx| {
        assert!(
            worktree_store
                .worktree_for_id(outside_worktree_id, cx)
                .is_none()
        );
    });

    let project_updates_sent = Arc::new(AtomicUsize::new(0));
    let _subscription = server_cx.update(|cx| {
        let project_updates_sent = project_updates_sent.clone();
        cx.subscribe(&server_worktree_store, move |_, event, _| {
            if matches!(event, WorktreeStoreEvent::WorktreeUpdateSent(_)) {
                project_updates_sent.fetch_add(1, Ordering::SeqCst);
            }
        })
    });

    // The client asks for the same removal again whenever it releases a handle
    // that it re-created from a project update sent before the removal.
    let proto_client = project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    proto_client
        .request(proto::RemoveWorktree {
            worktree_id: outside_worktree_id.to_proto(),
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        project_updates_sent.load(Ordering::SeqCst),
        0,
        "removing a worktree that is already gone must not announce the unchanged worktrees again"
    );
}

#[gpui::test]
async fn test_open_server_settings(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let buffer = project.update(cx, |project, cx| project.open_server_settings(cx));
    cx.executor().run_until_parked();

    let buffer = buffer.await.unwrap();

    cx.update(|cx| {
        assert_eq!(
            buffer.read(cx).text(),
            initial_server_settings_content()
                .to_string()
                .replace("\r\n", "\n")
        )
    })
}

#[gpui::test(iterations = 10)]
async fn test_quit_disconnects_released_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let connection = project.read_with(cx, |project, cx| {
        let client = project.remote_client().unwrap();
        Arc::downgrade(&client.read(cx).connection().unwrap())
    });
    // The quit timeout is otherwise random, and can be too short for the shutdown to finish.
    cx.executor().set_block_on_ticks(1000..=1000);

    cx.update(|_| drop(project));
    // Quitting must wait whether or not the task holding the quit subscription has run yet.
    if cx.executor().rng().random_bool(0.5) {
        cx.run_until_parked();
    }
    assert!(connection.upgrade().is_some());
    cx.quit();

    assert!(connection.upgrade().is_none());
}

#[gpui::test(iterations = 20)]
async fn test_reconnect(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "fn one() -> usize { 1 }");
        let ix = buffer.text().find('1').unwrap();
        buffer.edit([(ix..ix + 1, "100")], None, cx);
    });

    let client = cx.read(|cx| project.read(cx).remote_client().unwrap());
    let reconnected = Arc::new(AtomicBool::new(false));
    let _subscription = cx.update(|cx| {
        let reconnected = reconnected.clone();
        cx.subscribe(&client, move |_client, event, _cx| {
            if matches!(event, RemoteClientEvent::Reconnected) {
                reconnected.store(true, Ordering::SeqCst);
            }
        })
    });
    client
        .update(cx, |client, cx| client.simulate_disconnect(cx))
        .detach();

    project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .unwrap();

    assert_eq!(
        fs.load(path!("/code/project1/src/lib.rs").as_ref())
            .await
            .unwrap(),
        "fn one() -> usize { 100 }"
    );

    cx.run_until_parked();
    assert!(
        reconnected.load(Ordering::SeqCst),
        "a successful reconnect should emit RemoteClientEvent::Reconnected"
    );
}

#[gpui::test]
async fn test_remote_root_rename(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;

    let (project, _) = init_test(&fs, cx, server_cx).await;

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    fs.rename(
        &PathBuf::from("/code/project1"),
        &PathBuf::from("/code/project2"),
        Default::default(),
    )
    .await
    .unwrap();

    cx.run_until_parked();
    worktree.update(cx, |worktree, _| {
        assert_eq!(worktree.root_name(), "project2")
    })
}

#[gpui::test]
async fn test_remote_private_file_redaction(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({
            ".env": "TOKEN=secret\n",
            "nested": { ".env.local": "TOKEN=secret\n" },
            "custom.env": "TOKEN=secret\n",
            "public.env": "TOKEN=secret\n",
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;
    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_server_settings(r#"{"private_files": ["...", "**/custom.env"]}"#, cx)
                .expect("valid server settings");
        });
    });
    let env_language = headless
        .read_with(server_cx, |headless, _| {
            headless.languages.language_for_name("Env")
        })
        .await
        .expect("env language");
    cx.update(|cx| {
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
    });

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .expect("open remote worktree");
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let cx = cx.add_empty_window();

    for (path, is_private) in [
        (".env", true),
        ("nested/.env.local", true),
        ("custom.env", true),
        ("public.env", false),
    ] {
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path(path)), cx)
            })
            .await
            .expect("open remote buffer");
        buffer.update(cx, |buffer, cx| {
            assert_eq!(buffer.file().expect("remote file").is_private(), is_private);
            buffer.set_language(Some(env_language.clone()), cx);
        });
        buffer
            .read_with(cx, |buffer, _| buffer.parsing_idle())
            .await;
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer, Some(project.clone()), window, cx)
        });

        for enabled in [true, false] {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.editor.redact_private_values = Some(enabled);
                    });
                });
            });
            editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let ranges =
                    editor.redacted_ranges(editor::Anchor::Min..editor::Anchor::Max, &snapshot, cx);
                let points = ranges
                    .iter()
                    .map(|range| range.start.to_point(&snapshot)..range.end.to_point(&snapshot))
                    .collect::<Vec<_>>();
                let expected = if is_private && enabled {
                    vec![Point::new(0, 6)..Point::new(0, 12)]
                } else {
                    vec![]
                };
                assert_eq!(points, expected, "{path}, redaction enabled: {enabled}");
            });
        }
    }
}

#[gpui::test]
async fn test_remote_private_file_rename(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({".env": "TOKEN=secret\n"}))
        .await;
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .expect("open remote worktree");
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/project/.env"), cx)
        })
        .await
        .expect("open remote env file");
    buffer.read_with(cx, |buffer, _| {
        assert!(buffer.file().expect("remote file").is_private());
    });

    for (from, to, is_private) in [
        (path!("/project/.env"), path!("/project/public.env"), false),
        (path!("/project/public.env"), path!("/project/.env"), true),
    ] {
        fs.rename(Path::new(from), Path::new(to), Default::default())
            .await
            .expect("rename remote file");
        cx.run_until_parked();
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(buffer.file().expect("remote file").is_private(), is_private);
        });
    }
}

#[gpui::test]
async fn test_remote_rename_entry(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;

    let (project, _) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let entry = project
        .update(cx, |project, cx| {
            let worktree = worktree.read(cx);
            let entry = worktree.entry_for_path(rel_path("README.md")).unwrap();
            project.rename_entry(entry.id, (worktree.id(), rel_path("README.rst")).into(), cx)
        })
        .await
        .unwrap()
        .into_included()
        .unwrap();

    cx.run_until_parked();

    worktree.update(cx, |worktree, _| {
        assert_eq!(
            worktree.entry_for_path(rel_path("README.rst")).unwrap().id,
            entry.id
        )
    });
}

#[gpui::test]
async fn test_remote_rename_entry_onto_existing_path(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "README.rst": "existing",
            },
        }),
    )
    .await;

    let (project, _) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let err = project
        .update(cx, |project, cx| {
            let worktree = worktree.read(cx);
            let entry = worktree.entry_for_path(rel_path("README.md")).unwrap();
            project.rename_entry(entry.id, (worktree.id(), rel_path("README.rst")).into(), cx)
        })
        .await
        .unwrap_err();

    assert_eq!(
        err.error_code(),
        ErrorCode::AlreadyExists,
        "the collision should survive the trip from the server: {err:#}"
    );

    // Nothing was overwritten on the server.
    assert_eq!(
        fs.load("/code/project1/README.md".as_ref()).await.unwrap(),
        "# project 1"
    );
    assert_eq!(
        fs.load("/code/project1/README.rst".as_ref()).await.unwrap(),
        "existing"
    );
}

#[gpui::test]
async fn test_copy_file_into_remote_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let remote_fs = FakeFs::new(server_cx.executor());
    remote_fs
        .insert_tree(
            path!("/code"),
            json!({
                "project1": {
                    ".git": {},
                    "README.md": "# project 1",
                    "src": {
                        "main.rs": ""
                    }
                },
            }),
        )
        .await;

    let (project, _) = init_test(&remote_fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let local_fs = project
        .read_with(cx, |project, _| project.fs().clone())
        .as_fake();
    local_fs
        .insert_tree(
            path!("/local-code"),
            json!({
                "dir1": {
                    "file1": "file 1 content",
                    "dir2": {
                        "file2": "file 2 content",
                        "dir3": {
                            "file3": ""
                        },
                        "dir4": {}
                    },
                    "dir5": {}
                },
                "file4": "file 4 content"
            }),
        )
        .await;

    worktree
        .update(cx, |worktree, cx| {
            worktree.copy_external_entries(
                rel_path("src").into(),
                vec![
                    Path::new(path!("/local-code/dir1/file1")).into(),
                    Path::new(path!("/local-code/dir1/dir2")).into(),
                ],
                local_fs.clone(),
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(
        remote_fs.paths(true),
        vec![
            PathBuf::from(path!("/")),
            PathBuf::from(path!("/code")),
            PathBuf::from(path!("/code/project1")),
            PathBuf::from(path!("/code/project1/.git")),
            PathBuf::from(path!("/code/project1/README.md")),
            PathBuf::from(path!("/code/project1/src")),
            PathBuf::from(path!("/code/project1/src/dir2")),
            PathBuf::from(path!("/code/project1/src/file1")),
            PathBuf::from(path!("/code/project1/src/main.rs")),
            PathBuf::from(path!("/code/project1/src/dir2/dir3")),
            PathBuf::from(path!("/code/project1/src/dir2/dir4")),
            PathBuf::from(path!("/code/project1/src/dir2/file2")),
            PathBuf::from(path!("/code/project1/src/dir2/dir3/file3")),
        ]
    );
    assert_eq!(
        remote_fs
            .load(path!("/code/project1/src/file1").as_ref())
            .await
            .unwrap(),
        "file 1 content"
    );
    assert_eq!(
        remote_fs
            .load(path!("/code/project1/src/dir2/file2").as_ref())
            .await
            .unwrap(),
        "file 2 content"
    );
    assert_eq!(
        remote_fs
            .load(path!("/code/project1/src/dir2/dir3/file3").as_ref())
            .await
            .unwrap(),
        ""
    );
}

#[gpui::test]
async fn test_remote_root_repo_common_dir(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "main_repo": {
                ".git": {},
                "file.txt": "content",
            },
            "no_git": {
                "file.txt": "content",
            },
        }),
    )
    .await;

    // Create a linked worktree that points back to main_repo's .git.
    fs.add_linked_worktree_for_repo(
        Path::new("/code/main_repo/.git"),
        false,
        GitWorktree {
            path: PathBuf::from("/code/linked_worktree"),
            ref_name: Some("refs/heads/feature-branch".into()),
            sha: "abc123".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;

    // Main repo: root_repo_common_dir should be the .git directory itself.
    let (worktree_main, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/main_repo", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let (common_dir, is_linked_worktree) = worktree_main.read_with(cx, |worktree, _| {
        (
            worktree.snapshot().root_repo_common_dir().cloned(),
            worktree.snapshot().root_repo_is_linked_worktree(),
        )
    });
    assert_eq!(
        common_dir.as_deref(),
        Some(Path::new("/code/main_repo/.git")),
    );
    assert!(!is_linked_worktree);

    // Linked worktree: root_repo_common_dir should point to the main repo's .git.
    let (worktree_linked, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/linked_worktree", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let (common_dir, is_linked_worktree) = worktree_linked.read_with(cx, |worktree, _| {
        (
            worktree.snapshot().root_repo_common_dir().cloned(),
            worktree.snapshot().root_repo_is_linked_worktree(),
        )
    });
    assert_eq!(
        common_dir.as_deref(),
        Some(Path::new("/code/main_repo/.git")),
    );
    assert!(is_linked_worktree);

    let main_worktree_paths = project.read_with(cx, |project, cx| {
        project
            .worktree_paths(cx)
            .main_worktree_path_list()
            .ordered_paths()
            .map(|path| path.to_path_buf())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        main_worktree_paths,
        vec![
            PathBuf::from("/code/main_repo"),
            PathBuf::from("/code/main_repo"),
        ]
    );

    // No git repo: root_repo_common_dir should be None.
    let (worktree_no_git, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/no_git", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let (common_dir, is_linked_worktree) = worktree_no_git.read_with(cx, |worktree, _| {
        (
            worktree.snapshot().root_repo_common_dir().cloned(),
            worktree.snapshot().root_repo_is_linked_worktree(),
        )
    });
    assert_eq!(common_dir, None);
    assert!(!is_linked_worktree);
}

#[gpui::test]
async fn test_remote_search_commits_streams_proto_chunks(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    const COMMIT_COUNT: usize = 900;
    const RESPONSE_MAX_SIZE: usize = 100;

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "file.txt": "content",
            },
        }),
    )
    .await;

    let commit_data = (0..COMMIT_COUNT)
        .map(|index| {
            let sha = Oid::from_str(&format!("{:040x}", index + 1)).unwrap();
            (
                CommitData {
                    sha,
                    parents: Default::default(),
                    author_name: SharedString::from("Author"),
                    author_email: SharedString::from("author@example.com"),
                    commit_timestamp: index as i64,
                    subject: SharedString::from(format!("Subject {index}")),
                    message: SharedString::from(format!("needle commit {index}")),
                },
                false,
            )
        })
        .collect::<Vec<_>>();
    let expected_shas = commit_data
        .iter()
        .map(|(commit_data, _)| commit_data.sha.to_string())
        .collect::<HashSet<_>>();
    fs.set_commit_data(Path::new(path!("/code/project1/.git")), commit_data);

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    server_cx.run_until_parked();
    cx.run_until_parked();
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (remote_client, repository_id) = project.read_with(cx, |project, cx| {
        let repository = project
            .active_repository(cx)
            .expect("remote project should have an active repository");
        let repository_id = repository.read(cx).snapshot().id;
        let remote_client = project
            .remote_client()
            .expect("project should have a remote client");
        (remote_client, repository_id)
    });
    let proto_client = remote_client.read_with(cx, |remote_client, _| remote_client.proto_client());
    let mut stream = proto_client
        .request_stream(proto::SearchCommits {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            repository_id: repository_id.to_proto(),
            log_source: Some(proto::GitLogSource {
                source: Some(proto::git_log_source::Source::All(
                    proto::GitLogSourceAll {},
                )),
            }),
            query: "needle".to_string(),
            case_sensitive: true,
        })
        .await
        .expect("search commits stream should start");

    let mut chunks = Vec::new();
    while let Some(response) = futures::StreamExt::next(&mut stream).await {
        chunks.push(response.expect("search commits chunk should succeed").shas);
    }

    assert!(
        chunks.len() > 1,
        "expected search results to stream in multiple chunks"
    );
    for chunk in chunks.iter().take(chunks.len() - 1) {
        assert!(
            chunk.len() <= RESPONSE_MAX_SIZE,
            "non-final chunks should meet the target byte size"
        );
    }

    let actual_shas = chunks.into_iter().flatten().collect::<HashSet<_>>();
    assert_eq!(actual_shas, expected_shas);
}

#[gpui::test]
async fn test_remote_archive_git_operations_are_supported(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {},
            "file.txt": "content",
        }),
    )
    .await;
    fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    fs.set_head_for_repo(
        Path::new("/project/.git"),
        &[("file.txt", "content".into())],
        "head-sha",
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/project"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    let head_sha = cx
        .update(|cx| repository.update(cx, |repository, _| repository.head_sha()))
        .await
        .expect("head_sha request should complete")
        .expect("head_sha should succeed")
        .expect("HEAD should exist");

    cx.run_until_parked();

    cx.update(|cx| {
        repository.update(cx, |repository, _| {
            repository.update_ref("refs/zed-tests/archive-checkpoint".to_string(), head_sha)
        })
    })
    .await
    .expect("update_ref request should complete")
    .expect("update_ref should succeed for remote repository");

    cx.run_until_parked();

    cx.update(|cx| {
        repository.update(cx, |repository, _| {
            repository.delete_ref("refs/zed-tests/archive-checkpoint".to_string())
        })
    })
    .await
    .expect("delete_ref request should complete")
    .expect("delete_ref should succeed for remote repository");

    cx.run_until_parked();

    cx.update(|cx| repository.update(cx, |repository, _| repository.repair_worktrees()))
        .await
        .expect("repair_worktrees request should complete")
        .expect("repair_worktrees should succeed for remote repository");

    cx.run_until_parked();

    let (staged_commit_sha, unstaged_commit_sha) = cx
        .update(|cx| repository.update(cx, |repository, _| repository.create_archive_checkpoint()))
        .await
        .expect("create_archive_checkpoint request should complete")
        .expect("create_archive_checkpoint should succeed for remote repository");

    cx.run_until_parked();

    cx.update(|cx| {
        repository.update(cx, |repository, _| {
            repository.restore_archive_checkpoint(staged_commit_sha, unstaged_commit_sha)
        })
    })
    .await
    .expect("restore_archive_checkpoint request should complete")
    .expect("restore_archive_checkpoint should succeed for remote repository");
}

#[gpui::test]
async fn test_add_path_to_gitignore_in_remote_repository(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {},
            ".gitignore": "existing\n",
            "logs": {
                "app.log": ""
            },
            "tmp.txt": "",
        }),
    )
    .await;
    fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    fs.set_head_for_repo(
        Path::new("/project/.git"),
        &[(".gitignore", "existing\n".into())],
        "head-sha",
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/project"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    for (path, is_dir) in [("tmp.txt", false), ("logs", true), ("tmp.txt", false)] {
        let repo_path = RepoPath::new(path).expect("path should be a valid repo path");
        cx.update(|cx| {
            repository.update(cx, |repository, _| {
                repository.add_path_to_gitignore(&repo_path, is_dir)
            })
        })
        .await
        .expect("add to .gitignore request should complete")
        .expect("add to .gitignore should succeed for remote repository");
    }

    server_cx.run_until_parked();
    cx.run_until_parked();

    assert_eq!(
        fs.load(Path::new("/project/.gitignore"))
            .await
            .expect(".gitignore should be readable"),
        "existing\ntmp.txt\nlogs/\n"
    );
}

#[gpui::test]
async fn test_add_path_to_git_info_exclude_in_remote_repository(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {},
            "logs": {
                "app.log": ""
            },
            "tmp.txt": "",
        }),
    )
    .await;
    fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    fs.set_head_for_repo(Path::new("/project/.git"), &[], "head-sha");

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/project"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    for (path, is_dir) in [("tmp.txt", false), ("logs", true), ("tmp.txt", false)] {
        let repo_path = RepoPath::new(path).expect("path should be a valid repo path");
        cx.update(|cx| {
            repository.update(cx, |repository, _| {
                repository.add_path_to_git_info_exclude(&repo_path, is_dir)
            })
        })
        .await
        .expect("add to info/exclude request should complete")
        .expect("add to info/exclude should succeed for remote repository");
    }

    server_cx.run_until_parked();
    cx.run_until_parked();

    assert_eq!(
        fs.load(Path::new("/project/.git/info/exclude"))
            .await
            .expect("info/exclude should be readable"),
        "tmp.txt\nlogs/\n"
    );
}

#[gpui::test]
async fn test_add_path_to_git_info_exclude_in_remote_linked_worktree(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {
                "HEAD": "ref: refs/heads/main",
                "config": "[core]\n\tbare = false\n",
                "info": {
                    "exclude": "existing\n",
                },
                "worktrees": {
                    "linked": {
                        "HEAD": "ref: refs/heads/linked",
                        "commondir": "../..",
                        "gitdir": "/worktree/.git",
                    },
                },
            },
        }),
    )
    .await;
    fs.insert_tree(
        "/worktree",
        json!({
            ".git": "gitdir: ../project/.git/worktrees/linked\n",
            "logs": {
                "app.log": "",
            },
            "tmp.txt": "",
        }),
    )
    .await;
    let repository_dir = Path::new("/project/.git/worktrees/linked");
    fs.set_branch_name(repository_dir, Some("linked"));
    fs.set_head_for_repo(repository_dir, &[], "head-sha");

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/worktree"), true, cx)
        })
        .await
        .expect("should open remote linked worktree");
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote linked worktree should have an active repository")
    });

    for (path, is_dir) in [("tmp.txt", false), ("logs", true), ("tmp.txt", false)] {
        let repo_path = RepoPath::new(path).expect("path should be a valid repo path");
        cx.update(|cx| {
            repository.update(cx, |repository, _| {
                repository.add_path_to_git_info_exclude(&repo_path, is_dir)
            })
        })
        .await
        .expect("add to info/exclude request should complete")
        .expect("add to info/exclude should succeed for remote linked worktree");
    }

    server_cx.run_until_parked();
    cx.run_until_parked();

    assert_eq!(
        fs.load(Path::new("/project/.git/info/exclude"))
            .await
            .expect("shared info/exclude should be readable"),
        "existing\ntmp.txt\nlogs/\n"
    );
    assert!(
        fs.metadata(&repository_dir.join("info/exclude"))
            .await
            .expect("worktree-specific info/exclude metadata should be readable")
            .is_none(),
        "the action should not create a worktree-specific info/exclude"
    );
}

#[gpui::test]
async fn test_remote_git_diffs(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let text_2 = "
        fn one() -> usize {
            1
        }
    "
    .unindent();
    let text_1 = "
        fn one() -> usize {
            0
        }
    "
    .unindent();

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": text_2
                },
                "README.md": "# project 1",
            },
        }),
    )
    .await;
    fs.set_index_for_repo(
        Path::new("/code/project1/.git"),
        &[("src/lib.rs", text_1.clone())],
    );
    fs.set_head_for_repo(
        Path::new("/code/project1/.git"),
        &[("src/lib.rs", text_1.clone())],
        "deadbeef",
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();
    let worktree_id = cx.update(|cx| worktree.read(cx).id());
    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    let diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_1);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_1
        );
    });

    // stage the current buffer's contents
    fs.set_index_for_repo(
        Path::new("/code/project1/.git"),
        &[("src/lib.rs", text_2.clone())],
    );

    cx.executor().run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_1);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_2
        );
    });

    // commit the current buffer's contents
    fs.set_head_for_repo(
        Path::new("/code/project1/.git"),
        &[("src/lib.rs", text_2.clone())],
        "deadbeef",
    );

    cx.executor().run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_2);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_2
        );
    });
}

#[gpui::test]
async fn test_remote_git_diffs_when_recv_update_repository_delay(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
    });

    use editor::Editor;
    use gpui::VisualContext;
    let text_2 = "
        fn one() -> usize {
            1
        }
    "
    .unindent();
    let text_1 = "
        fn one() -> usize {
            0
        }
    "
    .unindent();

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "src": {
                    "lib.rs": text_2
                },
                "README.md": "# project 1",
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id = cx.update(|cx| worktree.read(cx).id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    let buffer_id = cx.update(|cx| buffer.read(cx).remote_id());

    let cx = cx.add_empty_window();
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer, Some(project.clone()), window, cx)
    });

    // Remote server will send proto::UpdateRepository after the instance of Editor create.
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
            },
        }),
    )
    .await;

    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", text_1.clone())],
    );
    fs.set_head_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", text_1.clone())],
        "sha",
    );

    cx.executor().run_until_parked();
    let diff = editor
        .read_with(cx, |editor, cx| {
            editor
                .buffer()
                .read_with(cx, |buffer, _| buffer.diff_for(buffer_id))
        })
        .unwrap();

    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_1);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_1
        );
    });

    // stage the current buffer's contents
    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", text_2.clone())],
    );

    cx.executor().run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_1);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_2
        );
    });

    // commit the current buffer's contents
    fs.set_head_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", text_2.clone())],
        "sha",
    );

    cx.executor().run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_2);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_2
        );
    });
}

#[gpui::test]
async fn test_remote_git_branches(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;

    let (project, headless_project) = init_test(&fs, cx, server_cx).await;
    let branches = ["main", "dev", "feature-1"];
    let branches_set = branches
        .iter()
        .map(ToString::to_string)
        .collect::<HashSet<_>>();
    fs.insert_branches(Path::new(path!("/code/project1/.git")), &branches);

    let (_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    // Give the worktree a bit of time to index the file system
    cx.run_until_parked();

    let repository = project.update(cx, |project, cx| project.active_repository(cx).unwrap());

    let remote_branches = repository
        .update(cx, |repository, _| repository.branches())
        .await
        .unwrap()
        .unwrap()
        .branches;

    let new_branch = branches[2];

    let remote_branches = remote_branches
        .into_iter()
        .map(|branch| branch.name().to_string())
        .collect::<HashSet<_>>();

    assert_eq!(&remote_branches, &branches_set);

    cx.update(|cx| {
        repository.update(cx, |repository, _cx| {
            repository.change_branch(new_branch.to_string())
        })
    })
    .await
    .unwrap()
    .unwrap();

    cx.run_until_parked();

    let server_branch = server_cx.update(|cx| {
        headless_project.update(cx, |headless_project, cx| {
            headless_project.git_store.update(cx, |git_store, cx| {
                git_store
                    .repositories()
                    .values()
                    .next()
                    .unwrap()
                    .read(cx)
                    .branch
                    .as_ref()
                    .unwrap()
                    .clone()
            })
        })
    });

    assert_eq!(server_branch.name(), branches[2]);

    // Also try creating a new branch
    cx.update(|cx| {
        repository.update(cx, |repo, _cx| {
            repo.create_branch("totally-new-branch".to_string(), None)
        })
    })
    .await
    .unwrap()
    .unwrap();

    cx.update(|cx| {
        repository.update(cx, |repo, _cx| {
            repo.change_branch("totally-new-branch".to_string())
        })
    })
    .await
    .unwrap()
    .unwrap();

    cx.run_until_parked();

    let server_branch = server_cx.update(|cx| {
        headless_project.update(cx, |headless_project, cx| {
            headless_project.git_store.update(cx, |git_store, cx| {
                git_store
                    .repositories()
                    .values()
                    .next()
                    .unwrap()
                    .read(cx)
                    .branch
                    .as_ref()
                    .unwrap()
                    .clone()
            })
        })
    });

    assert_eq!(server_branch.name(), "totally-new-branch");

    let default_branch = cx
        .update(|cx| repository.update(cx, |repository, _cx| repository.default_branch(false)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(default_branch.as_deref(), Some("main"));

    let default_branch_with_remote = cx
        .update(|cx| repository.update(cx, |repository, _cx| repository.default_branch(true)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(default_branch_with_remote.as_deref(), Some("origin/main"));
    assert_eq!(
        cx.read(|cx| repository.read(cx).remote_default_branch.clone())
            .as_deref(),
        Some("origin/main")
    );
}

#[gpui::test]
async fn test_remote_agent_fs_tool_calls(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({
            "a.txt": "A",
            "b.txt": "B",
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();

    let action_log = cx.new(|_| action_log::ActionLog::new(project.clone()));

    let input = ReadFileToolInput {
        path: "project/b.txt".into(),
        start_line: None,
        end_line: None,
    };
    let read_tool = Arc::new(ReadFileTool::new(project, action_log, true));
    let (event_stream, _) = ToolCallEventStream::test();

    let exists_result = cx.update(|cx| {
        read_tool
            .clone()
            .run(ToolInput::resolved(input), event_stream.clone(), cx)
    });
    let output = exists_result.await.unwrap();
    assert_eq!(
        output,
        LanguageModelToolResultContent::Text("     1\tB".into())
    );

    let input = ReadFileToolInput {
        path: "project/c.txt".into(),
        start_line: None,
        end_line: None,
    };
    let does_not_exist_result =
        cx.update(|cx| read_tool.run(ToolInput::resolved(input), event_stream, cx));
    does_not_exist_result.await.unwrap_err();
}

#[gpui::test]
async fn test_adding_remote_skill(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    use acp_thread::AgentConnection as _;

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({
            ".agents": {
                "skills": {
                    "test-skill": {
                        "SKILL.md": "---\nname: test-skill\ndescription: test description\n---\ntest body"
                    }
                }
            }
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    cx.update(|cx| {
        LanguageModelRegistry::test(cx);
    });
    let (_worktree, _rel_path) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));
    let _acp_thread = cx
        .update(|cx| {
            connection.clone().new_session(
                project.clone(),
                PathList::new(&[Path::new("/project")]),
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let skill_tool = Arc::new(SkillTool::with_body_resolver(
        skills_resolver_for_project(agent.downgrade(), project.entity_id()),
        skill_body_resolver_for_project(project.clone(), fs.clone()),
    ));
    let (event_stream, mut event_stream_rx) = ToolCallEventStream::test();

    let input = SkillToolInput {
        name: "test-skill".into(),
    };
    let task = cx.update(|cx| {
        skill_tool
            .clone()
            .run(ToolInput::resolved(input), event_stream.clone(), cx)
    });

    // The project-local skill is not a built-in, so the tool requests
    // authorization. Approve it so the tool can proceed.
    let authorization = event_stream_rx.expect_authorization().await;
    authorization
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            agent_client_protocol::v2::schema::PermissionOptionId::new("allow"),
            agent_client_protocol::v2::schema::PermissionOptionKind::AllowOnce,
        ))
        .unwrap();

    let output = task.await.unwrap();
    cx.run_until_parked();
    let expected = format!(
        concat!(
            "<skill_content name=\"test-skill\">\n",
            "<source>project-local</source>\n",
            "<worktree>project</worktree>\n",
            "<directory>{}</directory>\n",
            "Relative paths in this skill resolve against <directory>.\n",
            "\n",
            "test body\n",
            "</skill_content>\n",
        ),
        path!("/project/.agents/skills/test-skill"),
    );
    assert_eq!(output, SkillToolOutput::Found { rendered: expected });

    fs.create_dir(Path::new(path!("/project/.agents/skills/test-2")))
        .await
        .unwrap();
    fs.insert_file(
        path!("/project/.agents/skills/test-2/SKILL.md"),
        "---\nname: test-2\ndescription: test description\n---\ntest body"
            .as_bytes()
            .into(),
    )
    .await;

    cx.run_until_parked();
    cx.update(|cx| connection.refresh_skills_for_project(project, cx));
    cx.run_until_parked();

    let input2 = SkillToolInput {
        name: "test-2".into(),
    };
    let task = cx.update(|cx| {
        skill_tool
            .clone()
            .run(ToolInput::resolved(input2), event_stream.clone(), cx)
    });

    let authorization = event_stream_rx.expect_authorization().await;
    authorization
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            agent_client_protocol::v2::schema::PermissionOptionId::new("allow"),
            agent_client_protocol::v2::schema::PermissionOptionKind::AllowOnce,
        ))
        .unwrap();

    let output = task.await.unwrap();
    let expected2 = format!(
        concat!(
            "<skill_content name=\"test-2\">\n",
            "<source>project-local</source>\n",
            "<worktree>project</worktree>\n",
            "<directory>{}</directory>\n",
            "Relative paths in this skill resolve against <directory>.\n",
            "\n",
            "test body\n",
            "</skill_content>\n",
        ),
        path!("/project/.agents/skills/test-2"),
    );
    assert_eq!(
        output,
        SkillToolOutput::Found {
            rendered: expected2
        }
    );
}

struct RemoteSkillsTest {
    project: Entity<Project>,
    agent: Entity<NativeAgent>,
    connection: Rc<NativeAgentConnection>,
    acp_thread: Entity<acp_thread::AcpThread>,
    server_fs: Arc<FakeFs>,
    project_root: &'static Path,
    skills_dir: PathBuf,
}

impl RemoteSkillsTest {
    /// With no `remote_skills`, the remote has no `~/.agents/skills`.
    async fn new(
        remote_skills: &[&str],
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> Self {
        use acp_thread::AgentConnection as _;

        let project_root = Path::new(path!("/project"));
        let skills_dir = agent_skills::global_skills_dir();
        let server_fs = FakeFs::new(server_cx.executor());
        server_fs.insert_tree(project_root, json!({})).await;
        for name in remote_skills {
            server_fs
                .insert_tree(skills_dir.join(name), skill_dir(name))
                .await;
        }
        // The same path on this machine holds a different skill.
        let local_fs = FakeFs::new(cx.executor());
        local_fs
            .insert_tree(skills_dir.join("local-skill"), skill_dir("local-skill"))
            .await;

        let (project, _headless_project) = init_test(&server_fs, cx, server_cx).await;
        cx.update(|cx| {
            LanguageModelRegistry::test(cx);
        });
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(project_root, true, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), local_fs, cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[project_root]), cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        Self {
            project,
            agent,
            connection,
            acp_thread,
            server_fs,
            project_root,
            skills_dir,
        }
    }

    async fn add_remote_skill(&self, name: &str, cx: &mut TestAppContext) {
        self.server_fs
            .insert_tree(self.skills_dir.join(name), skill_dir(name))
            .await;
        cx.run_until_parked();
    }

    /// Like focusing the agent input.
    fn refresh(&self, cx: &mut TestAppContext) {
        cx.update(|cx| {
            self.connection
                .refresh_skills_for_project(self.project.clone(), cx)
        });
        cx.run_until_parked();
    }

    /// The remote's skills have different names than the local `local-skill`.
    fn global_skills(&self, cx: &mut TestAppContext) -> Vec<String> {
        let session_id = self
            .acp_thread
            .read_with(cx, |thread, _| thread.session_id().clone());
        cx.update(|cx| {
            self.connection
                .available_skills(&session_id, cx)
                .into_iter()
                .filter(|skill| skill.source == "global")
                .map(|skill| skill.name)
                .collect()
        })
    }

    /// Runs the `skill` tool the way the model would, and returns the
    /// rendered skill.
    async fn run_skill_tool(&self, name: &str, cx: &mut TestAppContext) -> String {
        let skill_tool = Arc::new(SkillTool::with_body_resolver(
            skills_resolver_for_project(self.agent.downgrade(), self.project.entity_id()),
            skill_body_resolver_for_project(self.project.clone(), FakeFs::new(cx.executor())),
        ));
        let (event_stream, mut event_stream_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            skill_tool.run(
                ToolInput::resolved(SkillToolInput { name: name.into() }),
                event_stream,
                cx,
            )
        });
        allow_tool_call(&mut event_stream_rx).await;
        let SkillToolOutput::Found { rendered } = task.await.unwrap() else {
            panic!("{name} should be found");
        };
        rendered
    }
}

fn skill_dir(name: &str) -> serde_json::Value {
    json!({ "SKILL.md": format!("---\nname: {name}\ndescription: test skill\n---\n{name} body") })
}

#[gpui::test]
async fn test_remote_global_skills_come_from_the_remote(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;

    assert_eq!(test.global_skills(cx), ["remote-skill"]);
    cx.update(|cx| {
        let index = cx.global::<SkillIndex>();
        assert!(index.global_skills.is_empty());
        let remote_skills = &index.remote_global_skills[&test.project.entity_id()];
        assert_eq!(remote_skills.len(), 1);
        assert_eq!(remote_skills[0].name, "remote-skill");
    });

    let rendered = test.run_skill_tool("remote-skill", cx).await;
    assert!(rendered.contains("remote-skill body"), "got: {rendered}");

    test.add_remote_skill("added-skill", cx).await;
    assert_eq!(test.global_skills(cx), ["added-skill", "remote-skill"]);

    // Closing the window drops the thread, agent and project.
    let RemoteSkillsTest {
        project,
        agent,
        connection,
        acp_thread,
        ..
    } = test;
    let project_id = project.entity_id();
    let weak_project = project.downgrade();
    let weak_agent = agent.downgrade();
    drop((acp_thread, connection, agent, project));
    // Dropped entities are only freed when effects are next flushed.
    cx.update(|_| {});
    cx.run_until_parked();
    weak_agent.assert_released();
    weak_project.assert_released();
    cx.update(|cx| {
        assert!(
            !cx.global::<SkillIndex>()
                .remote_global_skills
                .contains_key(&project_id),
            "a closed project's remote global skills should be removed"
        );
    });
}

#[gpui::test]
async fn test_remote_global_skill_frontmatter_comes_from_the_remote(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    let long_description = "a".repeat(agent_skills::MAX_SKILL_DESCRIPTION_LEN + 1);
    test.server_fs
        .insert_tree(
            test.skills_dir.join("hidden-skill"),
            json!({
                "SKILL.md": format!(
                    "---\nname: hidden-skill\ndescription: {long_description}\ndisable-model-invocation: true\n---\nbody"
                )
            }),
        )
        .await;
    cx.run_until_parked();

    cx.update(|cx| {
        let index = cx.global::<SkillIndex>();
        let skill = index.remote_global_skills[&test.project.entity_id()]
            .iter()
            .find(|skill| skill.name == "hidden-skill")
            .expect("the remote's new skill should be listed");
        assert!(skill.disable_model_invocation);
        assert_eq!(skill.directory_path, test.skills_dir.join("hidden-skill"));
        assert_eq!(
            skill.skill_file_path,
            test.skills_dir.join("hidden-skill").join("SKILL.md")
        );
        assert_eq!(
            skill.load_warnings,
            [agent_skills::SkillLoadWarning::DescriptionTooLong {
                actual_len: agent_skills::MAX_SKILL_DESCRIPTION_LEN + 1,
                max_len: agent_skills::MAX_SKILL_DESCRIPTION_LEN,
            }]
        );
    });
}

#[gpui::test]
async fn test_remote_global_skill_load_errors_come_from_the_remote(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    let issues = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let issues = issues.clone();
        cx.subscribe(
            &test.agent,
            move |_, event: &agent::SkillLoadingIssuesUpdated, _| {
                *issues.borrow_mut() = event.issues.clone();
            },
        )
    });
    test.server_fs
        .insert_tree(
            test.skills_dir.join("broken-skill"),
            json!({ "SKILL.md": "no frontmatter" }),
        )
        .await;
    cx.run_until_parked();

    assert_eq!(test.global_skills(cx), ["remote-skill"]);
    let issues = issues.borrow();
    let [issue] = issues.as_slice() else {
        panic!("expected one loading issue, got {issues:?}");
    };
    assert_eq!(issue.kind, agent::SkillLoadingIssueKind::LoadFailed);
    assert_eq!(
        issue.path,
        test.skills_dir.join("broken-skill").join("SKILL.md")
    );
}

#[gpui::test]
async fn test_remote_global_skills_dir_deleted_and_recreated(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    assert_eq!(test.global_skills(cx), ["remote-skill"]);

    test.server_fs
        .remove_dir(
            &test.skills_dir,
            fs::RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .unwrap();
    cx.run_until_parked();
    assert!(test.global_skills(cx).is_empty());

    // The watch ended with the dir, so a refresh is what finds the recreated
    // dir and watches it again.
    test.add_remote_skill("new-skill", cx).await;
    test.refresh(cx);
    assert_eq!(test.global_skills(cx), ["new-skill"]);

    test.add_remote_skill("another-skill", cx).await;
    assert_eq!(test.global_skills(cx), ["another-skill", "new-skill"]);
}

#[gpui::test]
async fn test_agent_file_tools_reach_remote_global_skill_files(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    let remote_skill_dir = test.skills_dir.join("remote-skill");
    test.server_fs
        .insert_tree(
            remote_skill_dir.join("references"),
            json!({ "api.md": "remote reference" }),
        )
        .await;
    // This machine has its own skill at the same path, which must not be read.
    let local_fs = test
        .project
        .read_with(cx, |project, _| project.fs().clone())
        .as_fake();
    local_fs
        .insert_tree(
            test.skills_dir.join("local-only"),
            json!({ "SKILL.md": "local skill" }),
        )
        .await;

    let action_log = cx.new(|_| action_log::ActionLog::new(test.project.clone()));
    let read_tool = Arc::new(ReadFileTool::new(test.project.clone(), action_log, false));
    let read = |path: &str, cx: &mut TestAppContext| {
        let (event_stream, _) = ToolCallEventStream::test();
        let input = ReadFileToolInput {
            path: path.to_string(),
            start_line: None,
            end_line: None,
        };
        cx.update(|cx| {
            read_tool
                .clone()
                .run(ToolInput::resolved(input), event_stream, cx)
        })
    };
    assert_eq!(
        read("~/.agents/skills/remote-skill/references/api.md", cx)
            .await
            .unwrap(),
        LanguageModelToolResultContent::Text("     1\tremote reference".into())
    );
    read("~/.agents/skills/local-only/SKILL.md", cx)
        .await
        .expect_err("a skill only on this machine isn't in the remote project");

    let list_tool = Arc::new(ListDirectoryTool::new(test.project.clone()));
    let (event_stream, _) = ToolCallEventStream::test();
    let listing = cx
        .update(|cx| {
            list_tool.run(
                ToolInput::resolved(ListDirectoryToolInput {
                    path: remote_skill_dir.to_string_lossy().into_owned(),
                }),
                event_stream,
                cx,
            )
        })
        .await
        .unwrap();
    assert!(
        listing.contains(
            &remote_skill_dir
                .join("references")
                .to_string_lossy()
                .into_owned()
        ) && listing.contains(
            &remote_skill_dir
                .join("SKILL.md")
                .to_string_lossy()
                .into_owned()
        ),
        "got: {listing}"
    );
}

/// Answers a tool's permission prompt with "allow once".
async fn allow_tool_call(events: &mut ToolCallEventStreamReceiver) {
    events
        .expect_authorization()
        .await
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            agent_client_protocol::v2::schema::PermissionOptionId::new("allow"),
            agent_client_protocol::v2::schema::PermissionOptionKind::AllowOnce,
        ))
        .unwrap();
}

/// Runs a tool that asks before touching agent skills, and allows it.
async fn run_tool_allowing_skill_access<T: AgentTool>(
    tool: Arc<T>,
    input: T::Input,
    cx: &mut TestAppContext,
) -> Result<T::Output, T::Output> {
    let (event_stream, mut events) = ToolCallEventStream::test();
    let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));
    if T::NAME == WriteFileTool::NAME {
        events.expect_update_fields().await;
    }
    allow_tool_call(&mut events).await;
    task.await
}

/// Creates, writes, copies, moves and deletes a remote global skill, naming
/// the skills directory as `skills_dir`. Every tool must ask first.
async fn run_write_tools_on_remote_global_skills(
    test: &RemoteSkillsTest,
    skills_dir: &str,
    cx: &mut TestAppContext,
) {
    let local_fs = test
        .project
        .read_with(cx, |project, _| project.fs().clone())
        .as_fake();
    let new_skill_dir = test.skills_dir.join("new-skill");

    let create_directory = Arc::new(CreateDirectoryTool::new(test.project.clone()));
    run_tool_allowing_skill_access(
        create_directory,
        serde_json::from_value(json!({ "path": format!("{skills_dir}/new-skill") })).unwrap(),
        cx,
    )
    .await
    .unwrap();
    assert!(test.server_fs.is_dir(&new_skill_dir).await);
    assert!(
        !local_fs.is_dir(&new_skill_dir).await,
        "the skill must not be created on this machine"
    );

    let session_id = test
        .acp_thread
        .read_with(cx, |thread, _| thread.session_id().clone());
    let thread = cx
        .update(|cx| test.connection.thread(&session_id, cx))
        .unwrap();
    let action_log = cx.new(|_| action_log::ActionLog::new(test.project.clone()));
    let language_registry = test
        .project
        .read_with(cx, |project, _| project.languages().clone());
    let write_file = Arc::new(WriteFileTool::new(
        test.project.clone(),
        thread.downgrade(),
        action_log.clone(),
        language_registry,
    ));
    run_tool_allowing_skill_access(
        write_file,
        WriteFileToolInput {
            path: PathBuf::from(format!("{skills_dir}/new-skill/SKILL.md")),
            content: "new skill\n".into(),
        },
        cx,
    )
    .await
    .unwrap();
    assert_eq!(
        test.server_fs
            .load(&new_skill_dir.join("SKILL.md"))
            .await
            .unwrap()
            .replace("\r\n", "\n"),
        "new skill\n"
    );

    let copied_dir = test.project_root.join("copied");
    let copy_path = Arc::new(CopyPathTool::new(test.project.clone()));
    run_tool_allowing_skill_access(
        copy_path,
        CopyPathToolInput {
            source_path: format!("{skills_dir}/new-skill"),
            destination_path: copied_dir.to_string_lossy().into_owned(),
        },
        cx,
    )
    .await
    .unwrap();
    assert_eq!(
        test.server_fs
            .load(&copied_dir.join("SKILL.md"))
            .await
            .unwrap()
            .replace("\r\n", "\n"),
        "new skill\n"
    );

    let renamed_dir = test.skills_dir.join("renamed");
    let move_path = Arc::new(MovePathTool::new(test.project.clone()));
    run_tool_allowing_skill_access(
        move_path,
        MovePathToolInput {
            source_path: format!("{skills_dir}/new-skill"),
            destination_path: format!("{skills_dir}/renamed"),
        },
        cx,
    )
    .await
    .unwrap();
    assert!(!test.server_fs.is_dir(&new_skill_dir).await);
    assert!(test.server_fs.is_file(&renamed_dir.join("SKILL.md")).await);

    let delete_path = Arc::new(DeletePathTool::new(test.project.clone(), action_log));
    let (event_stream, mut events) = ToolCallEventStream::test();
    let task = cx.update(|cx| {
        delete_path.clone().run(
            ToolInput::resolved(DeletePathToolInput {
                path: format!("{skills_dir}/renamed"),
            }),
            event_stream,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(
        test.server_fs.is_dir(&renamed_dir).await,
        "the skill must not be deleted before the user allows it"
    );
    allow_tool_call(&mut events).await;
    task.await.unwrap();
    assert!(!test.server_fs.is_dir(&renamed_dir).await);

    let (event_stream, _) = ToolCallEventStream::test();
    cx.update(|cx| {
        delete_path.run(
            ToolInput::resolved(DeletePathToolInput {
                path: skills_dir.to_string(),
            }),
            event_stream,
            cx,
        )
    })
    .await
    .expect_err("the skills directory itself can't be deleted");
    assert!(
        test.server_fs
            .is_dir(&test.skills_dir.join("remote-skill"))
            .await
    );
}

#[gpui::test]
async fn test_agent_write_tools_reach_remote_global_skill_files(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    run_write_tools_on_remote_global_skills(&test, "~/.agents/skills", cx).await;
}

#[gpui::test]
async fn test_always_allowed_tools_still_ask_before_touching_remote_global_skills(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{ "agent": { "tool_permissions": { "default": "allow" } } }"#,
                    cx,
                )
                .unwrap();
        });
    });
    // Only the remote, which resolves `..`, can tell this is the skills dir.
    let skills_dir = test
        .skills_dir
        .parent()
        .unwrap()
        .join("other")
        .join("..")
        .join("skills");
    run_write_tools_on_remote_global_skills(&test, &skills_dir.to_string_lossy(), cx).await;
}

#[gpui::test]
async fn test_remote_global_skills_leave_the_index_when_their_agent_is_dropped(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    let project_id = test.project.entity_id();

    // A second agent that lists the project's skills without a session, as
    // the settings page's refresh does while an external agent is selected.
    let local_fs = test
        .project
        .read_with(cx, |project, _| project.fs().clone());
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), local_fs, cx));
    let connection = NativeAgentConnection(agent.clone());
    let RemoteSkillsTest {
        project,
        agent: session_agent,
        connection: session_connection,
        acp_thread,
        ..
    } = test;
    drop((session_agent, session_connection, acp_thread));
    cx.update(|cx| {
        cx.default_global::<SkillIndex>()
            .remote_global_skills
            .clear()
    });
    cx.update(|cx| connection.refresh_skills_for_project(project.clone(), cx));
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(
            cx.global::<SkillIndex>()
                .remote_global_skills
                .contains_key(&project_id)
        );
    });

    drop((agent, connection));
    // Dropped entities are only freed when effects are next flushed.
    cx.update(|_| {});
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(
            !cx.global::<SkillIndex>()
                .remote_global_skills
                .contains_key(&project_id),
            "a dropped agent's remote skills must leave the index"
        );
    });
}

#[gpui::test]
async fn test_create_and_trash_remote_global_skills(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use fs::Fs as _;

    let test = RemoteSkillsTest::new(&[], cx, server_cx).await;
    assert!(test.global_skills(cx).is_empty());

    let create = |name: &str, cx: &mut TestAppContext| {
        cx.update(|cx| {
            agent::create_remote_global_skill(&test.project, name, "test skill", "body", false, cx)
        })
    };
    let skill_file_path = create("new-skill", cx).await.unwrap();
    assert_eq!(
        skill_file_path,
        test.skills_dir.join("new-skill").join("SKILL.md")
    );
    assert!(test.server_fs.is_file(&skill_file_path).await);
    test.refresh(cx);
    assert_eq!(test.global_skills(cx), ["new-skill"]);

    let error = create("new-skill", cx).await.unwrap_err();
    // The skill creator shows this message as is.
    assert!(
        error
            .to_string()
            .starts_with("A skill named \"new-skill\" already exists"),
        "got: {error:#}"
    );
    let error = create("../escape", cx).await.unwrap_err();
    assert!(
        !test
            .server_fs
            .is_dir(&paths::home_dir().join(".agents").join("escape"))
            .await,
        "an invalid name must not write outside the skills dir: {error:#}"
    );

    let client = test.project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    for directory_name in ["..", "../.agents", "new-skill/SKILL.md", ""] {
        client
            .request(proto::TrashGlobalSkill {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                directory_name: directory_name.to_string(),
            })
            .await
            .expect_err("only a direct child of the skills dir can be trashed");
    }
    assert!(test.server_fs.is_file(&skill_file_path).await);

    cx.update(|cx| {
        agent::trash_remote_global_skill(&test.project, &test.skills_dir.join("new-skill"), cx)
    })
    .await
    .unwrap();
    assert!(
        !test
            .server_fs
            .is_dir(&test.skills_dir.join("new-skill"))
            .await
    );
    cx.run_until_parked();
    assert!(test.global_skills(cx).is_empty());
}

#[gpui::test]
async fn test_remote_external_agent_server(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    let names = project.update(cx, |project, cx| {
        project
            .agent_server_store()
            .read(cx)
            .external_agents()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(names, Vec::<String>::new());
    server_cx.update_global::<SettingsStore, _>(|settings_store, cx| {
        settings_store
            .set_server_settings(
                &json!({
                    "agent_servers": {
                        "foo": {
                            "type": "custom",
                            "command": "foo-cli",
                            "args": ["--flag"],
                            "env": {
                                "VAR": "val"
                            }
                        }
                    }
                })
                .to_string(),
                cx,
            )
            .unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();
    let names = project.update(cx, |project, cx| {
        project
            .agent_server_store()
            .read(cx)
            .external_agents()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(names, ["foo"]);
    let command = project
        .update(cx, |project, cx| {
            project.agent_server_store().update(cx, |store, cx| {
                store
                    .get_external_agent(&"foo".into())
                    .unwrap()
                    .get_command(
                        vec![],
                        HashMap::from_iter([("OTHER_VAR".into(), "other-val".into())]),
                        &mut cx.to_async(),
                    )
            })
        })
        .await
        .unwrap()
        .command;
    assert_eq!(
        command,
        AgentServerCommand {
            path: "foo-cli".into(),
            args: vec!["--flag".into()],
            env: Some(HashMap::from_iter([
                ("NO_BROWSER".into(), "1".into()),
                ("VAR".into(), "val".into()),
                ("OTHER_VAR".into(), "other-val".into())
            ]))
        }
    );
}

#[cfg(not(windows))]
#[gpui::test]
async fn test_remote_external_agent_receives_env_over_stdin(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;
    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().allow_parking();

    let output_dir = tempfile::tempdir().unwrap();
    let output_path = output_dir.path().join("launch");
    let args = stdio_launch_args(
        &output_path,
        r#"{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}"#,
    );
    server_cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store
            .set_server_settings(
                &json!({
                    "agent_servers": {
                        "foo": {
                            "type": "custom",
                            "command": "/bin/sh",
                            "args": args,
                            "env": { "AGENT_TOKEN": "agent-secret-sentinel" }
                        }
                    }
                })
                .to_string(),
                cx,
            )
            .unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();

    let agent_server_store =
        project.read_with(cx, |project, _| project.agent_server_store().clone());
    let command = agent_server_store
        .update(cx, |store, cx| {
            store
                .get_external_agent(&"foo".into())
                .unwrap()
                .get_command(vec![], HashMap::default(), &mut cx.to_async())
        })
        .await
        .unwrap();
    let connection = agent_servers::AcpConnection::stdio(
        AgentId::new("foo"),
        project.clone(),
        command,
        agent_server_store.downgrade(),
        None,
        HashMap::default(),
        &mut cx.to_async(),
    )
    .await
    .unwrap();

    let (launched, first_message) = read_stdio_launch(&output_path);
    assert_eq!(launched.program, "/bin/sh");
    assert_eq!(launched.args, args);
    assert_eq!(
        launched.env,
        HashMap::from_iter([
            (String::from("NO_BROWSER"), String::from("1")),
            (
                String::from("AGENT_TOKEN"),
                String::from("agent-secret-sentinel")
            ),
        ])
    );
    assert_eq!(launched.working_dir.as_deref(), Some(path!("/project")));
    assert_eq!(first_message["method"], "initialize");
    drop(connection);
}

#[cfg(not(windows))]
#[gpui::test]
async fn test_remote_context_server_receives_env_over_stdin(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;
    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().allow_parking();

    let store = project.read_with(cx, |project, _| project.context_server_store());
    let (status_tx, mut status_rx) = futures::channel::mpsc::unbounded();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&store, move |_, event: &ServerStatusChangedEvent, _| {
            status_tx.unbounded_send(event.status.clone()).ok();
        })
    });

    let output_dir = tempfile::tempdir().unwrap();
    let output_path = output_dir.path().join("launch");
    let args = stdio_launch_args(
        &output_path,
        r#"{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"test-server","version":"1.0.0"}}"#,
    );
    let settings = json!({
        "context_servers": {
            "mcp": {
                "source": "custom",
                "remote": true,
                "command": "/bin/sh",
                "args": args,
                "env": { "MCP_TOKEN": "mcp-secret-sentinel" }
            }
        }
    })
    .to_string();
    server_cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store.set_server_settings(&settings, cx).unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();
    cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store.set_user_settings(&settings, cx).unwrap();
    });

    let statuses = async {
        let mut statuses = Vec::new();
        while let Some(status) = status_rx.next().await {
            let starting = status == ContextServerStatus::Starting;
            statuses.push(status);
            if !starting {
                break;
            }
        }
        statuses
    }
    .fuse();
    let timeout = cx
        .background_executor
        .timer(std::time::Duration::from_secs(30))
        .fuse();
    futures::pin_mut!(statuses, timeout);
    let statuses = futures::select! {
        statuses = statuses => statuses,
        _ = timeout => panic!("timed out waiting for the context server status"),
    };
    assert_eq!(
        statuses,
        [ContextServerStatus::Starting, ContextServerStatus::Running]
    );

    let (launched, first_message) = read_stdio_launch(&output_path);
    assert_eq!(launched.program, "/bin/sh");
    assert_eq!(launched.args, args);
    assert_eq!(
        launched.env,
        HashMap::from_iter([(
            String::from("MCP_TOKEN"),
            String::from("mcp-secret-sentinel")
        )])
    );
    assert_eq!(launched.working_dir.as_deref(), Some(path!("/project")));
    assert_eq!(first_message["method"], "initialize");
}

#[gpui::test]
async fn test_remote_apply_code_action_skips_unadvertised_command(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                ..Default::default()
            },
        )
    });

    // Register the fake LSP with an empty execute_command_provider and a handler that panics
    // if it is ever reached: commands not advertised by the server must be rejected by
    // `apply_code_action` before dispatching to the language server.
    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                execute_command_provider: Some(lsp::ExecuteCommandOptions {
                    commands: Vec::new(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Some(Box::new(|fake| {
                fake.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                    |params, _| async move {
                        panic!(
                            "Unadvertised command {} must not reach the language server",
                            params.command
                        );
                    },
                );
            })),
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let _fake_lsp = fake_lsp.next().await.unwrap();

    let server_id = server_cx.read(|cx| {
        *headless
            .read(cx)
            .lsp_store
            .read(cx)
            .as_local()
            .unwrap()
            .language_servers
            .keys()
            .next()
            .unwrap()
    });
    let buffer_id = cx.read(|cx| buffer.read(cx).remote_id());

    let action = project::CodeAction {
        server_id,
        range: language::Anchor::min_min_range_for_buffer(buffer_id),
        lsp_action: project::LspAction::Command(lsp::Command {
            title: "\u{25b6}\u{fe0e} Run Tests".into(),
            command: "rust-analyzer.runSingle".into(),
            arguments: Some(vec![json!({"label": "test-mod tests"})]),
        }),
        resolved: true,
    };

    let transaction = project
        .update(cx, |project, cx| {
            project.apply_code_action(buffer.clone(), action, true, cx)
        })
        .await
        .expect("Unadvertised command must not be forwarded to executeCommand");
    assert_eq!(transaction.0.len(), 0);
}

#[gpui::test]
async fn test_remote_lsp_show_document(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }",
                    "other.rs": "fn two() -> usize { 2 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities::default(),
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let fake_lsp = fake_lsp.next().await.unwrap();

    let shown_uri = lsp::Uri::from_file_path(path!("/code/project1/src/other.rs")).unwrap();
    let shown_selection = lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 6));
    let handled_requests = Arc::new(AtomicUsize::new(0));
    cx.update({
        let project = project.clone();
        let shown_uri = shown_uri.clone();
        let handled_requests = handled_requests.clone();
        move |cx| {
            cx.subscribe(&project, move |_, event, _| {
                if let project::Event::LanguageServerShowDocument(request) = event {
                    assert_eq!(request.uri, shown_uri);
                    assert_eq!(request.selection, Some(shown_selection));
                    assert_eq!((request.external, request.take_focus), (false, true));
                    handled_requests.fetch_add(1, Ordering::Release);
                    request.clone().respond(true);
                }
            })
            .detach();
        }
    });

    let response = fake_lsp
        .request::<lsp::request::ShowDocument>(
            lsp::ShowDocumentParams {
                uri: shown_uri,
                external: None,
                take_focus: Some(true),
                selection: Some(shown_selection),
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .expect("show document request should not error");
    assert_eq!(response, lsp::ShowDocumentResult { success: true });
    assert_eq!(handled_requests.load(Ordering::Acquire), 1);
}

#[gpui::test]
async fn test_remote_execute_lsp_command(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                execute_command_provider: Some(lsp::ExecuteCommandOptions {
                    commands: vec!["the-command".to_string()],
                    ..lsp::ExecuteCommandOptions::default()
                }),
                ..lsp::ServerCapabilities::default()
            },
            Some(Box::new(|fake| {
                fake.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                    |params, _| async move {
                        assert_eq!(params.command, "the-command");
                        assert_eq!(params.arguments, vec![json!("foo"), json!(42)]);
                        Ok(Some(json!({"answer": 3})))
                    },
                );
            })),
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let _fake_lsp = fake_lsp.next().await.unwrap();

    let server_id = cx.read(|cx| {
        project
            .read(cx)
            .language_server_statuses(cx)
            .next()
            .expect("a language server should be running")
            .0
    });

    let result = project
        .update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                lsp_store.execute_lsp_command(
                    server_id,
                    "the-command".to_string(),
                    vec![json!("foo"), json!(42)],
                    cx,
                )
            })
        })
        .await
        .expect("executing an advertised command should succeed");
    assert_eq!(result, Some(json!({"answer": 3})));

    let unadvertised = project
        .update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                lsp_store.execute_lsp_command(
                    server_id,
                    "unadvertised-command".to_string(),
                    Vec::new(),
                    cx,
                )
            })
        })
        .await;
    assert_eq!(
        unadvertised
            .err()
            .map(|error| format!("{error:#}").contains("not advertised")),
        Some(true),
        "unadvertised commands should be rejected"
    );
}

#[gpui::test]
async fn test_remote_restore_unstaged_hunk_clears_diff(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
    });

    use editor::Editor;
    use gpui::VisualContext;

    let base_text = "
        fn one() -> usize {
            1
        }
    "
    .unindent();
    let modified_text = "
        fn one() -> usize {
            100
        }
    "
    .unindent();

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": modified_text
                },
            },
        }),
    )
    .await;
    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", base_text.clone())],
    );
    fs.set_head_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", base_text.clone())],
        "deadbeef",
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let worktree_id = {
        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/code/project1"), true, cx)
            })
            .await
            .unwrap();
        cx.update(|cx| worktree.read(cx).id())
    };
    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    let cx = cx.add_empty_window();
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer, Some(project.clone()), window, cx)
    });
    cx.executor().run_until_parked();

    editor.update_in(cx, |editor, window, cx| {
        let snapshot = editor.snapshot(window, cx);
        let hunks: Vec<_> = editor
            .diff_hunks_in_ranges(
                &[editor::Anchor::Min..editor::Anchor::Max],
                &snapshot.buffer_snapshot(),
            )
            .collect();
        assert!(!hunks.is_empty(), "should have diff hunks before restore");
    });

    cx.update_window_entity(&editor, |editor, window, cx| {
        editor.select_all(&editor::actions::SelectAll, window, cx);
        editor.git_restore(&git::Restore, window, cx);
    });
    cx.executor().run_until_parked();

    editor.update_in(cx, |editor, _window, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        assert_eq!(
            snapshot.text(),
            base_text,
            "buffer text should match base after restoring all hunks"
        );

        let hunks: Vec<_> = editor
            .diff_hunks_in_ranges(&[editor::Anchor::Min..editor::Anchor::Max], &snapshot)
            .collect();
        assert!(hunks.is_empty(), "should have no diff hunks after restore");
    });
}

#[gpui::test]
async fn test_remote_load_commit_template(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());

    fs.insert_tree(
        path!("/root"),
        json!({
            "project": {
                ".git": {},
                "README.md": "# Project's README"
            }
        }),
    )
    .await;

    fs.with_git_state(Path::new(path!("/root/project/.git")), false, |state| {
        state.commit_template = Some(GitCommitTemplate {
            template: "chore: commit template".to_string(),
        })
    })
    .expect("Should successfully update repository state");

    let (project, _) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/project"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let repository = project.update(cx, |project, cx| project.active_repository(cx).unwrap());
    let commit_template = repository
        .update(cx, |repository, _| repository.load_commit_template_text())
        .await
        .unwrap()
        .unwrap()
        .expect("Loading commit template in remote should work");

    assert_eq!(commit_template.template, "chore: commit template");
}

#[gpui::test]
async fn test_remote_delete_project_entry_with_trash(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());

    fs.insert_tree(
        path!("/root"),
        json!({
            "zed": {
                "file_a.txt": "File A"
            }
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    let (worktree, _path) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/zed"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let entry_id = worktree.update(cx, |worktree, _cx| {
        worktree.entry_for_path(rel_path("file_a.txt")).unwrap().id
    });

    let remote_client = project.read_with(cx, |project, _cx| {
        project
            .remote_client()
            .expect("project should have a remote client")
    });

    let proto_client =
        remote_client.read_with(cx, |remote_client, _cx| remote_client.proto_client());

    proto_client
        .request(proto::DeleteProjectEntry {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            entry_id: entry_id.to_proto(),
            #[allow(deprecated)]
            use_trash: true,
        })
        .await
        .unwrap();

    assert_eq!(
        fs.trashed_paths(),
        vec![PathBuf::from(path!("/root/zed/file_a.txt"))]
    );
}

#[gpui::test]
async fn test_remote_trash_restore(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());

    fs.insert_tree(
        path!("/root"),
        json!({
            "zed": {
                "file_a.txt": "File A"
            }
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    let (worktree, _path) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/zed"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let worktree_id = worktree.update(cx, |worktree, _cx| worktree.id());
    let entry_id = worktree.update(cx, |worktree, _cx| {
        worktree.entry_for_path(rel_path("file_a.txt")).unwrap().id
    });

    let trash_id = project
        .update(cx, |project, cx| project.trash_entry(entry_id, cx))
        .unwrap()
        .await
        .unwrap();
    cx.run_until_parked();

    worktree.update(cx, |worktree, _cx| {
        assert!(worktree.entry_for_path(rel_path("file_a.txt")).is_none());
    });

    project
        .update(cx, |project, cx| {
            project.restore_entry(worktree_id, trash_id, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    worktree.update(cx, |worktree, _cx| {
        assert!(worktree.entry_for_path(rel_path("file_a.txt")).is_some());
    });
}

#[gpui::test]
async fn test_remote_project_creation_notifies_new_entity_observers(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let server_fs = Arc::new(FakeFs::new(server_cx.executor()));
    server_fs
        .insert_tree(
            path!("/project"),
            json!({
                "src": {
                    "main.rs": "fn main() {}",
                },
                "README.md": "# Test Project",
            }),
        )
        .await;

    let observer_invocations = Arc::new(AtomicUsize::new(0));
    cx.update(|cx| {
        let observer_invocations = observer_invocations.clone();
        cx.observe_new::<Project>(move |project, _window, cx| {
            let Some(client) = project.remote_client() else {
                return;
            };
            assert_eq!(
                client.read(cx).connection_state(),
                ConnectionState::Connected
            );
            observer_invocations.fetch_add(1, Ordering::SeqCst);
        })
        .detach();
    });

    let (project, _headless) = init_test(&server_fs, cx, server_cx).await;

    assert_eq!(
        observer_invocations.load(Ordering::SeqCst),
        1,
        "creating a remote project should notify new-entity observers with a connected remote client exactly once"
    );
    assert!(project.read_with(cx, |project, _| project.is_remote()));
}

#[gpui::test]
async fn test_remote_log_streams_follow_aggregate_demand(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let server_fs = Arc::new(FakeFs::new(server_cx.executor()));
    server_fs
        .insert_tree(path!("/code"), json!({ "project1": { "README.md": "" } }))
        .await;
    let (project, headless) = init_test(&server_fs, cx, server_cx).await;

    let server_id = LanguageServerId(42);
    let remote_server_key = LanguageServerLogKey::new(
        LanguageServerKind::Remote {
            project: project.downgrade(),
        },
        server_id,
    );
    let local_log_store = cx.new(|cx| LogStore::new(false, cx));
    local_log_store.update(cx, |log_store, cx| {
        log_store.add_project(&project, cx);
        log_store.add_language_server(
            remote_server_key.kind.clone(),
            server_id,
            Some(LanguageServerName::new_static("test-server")),
            None,
            None,
            cx,
        );
    });

    let headless_lsp_store =
        headless.read_with(server_cx, |headless, _| headless.lsp_store.downgrade());
    let headless_server_key = LanguageServerLogKey::new(
        LanguageServerKind::LocalSsh {
            lsp_store: headless_lsp_store,
        },
        server_id,
    );
    let headless_log_store = server_cx.update(|cx| cx.global::<GlobalLogStore>().0.clone());
    headless_log_store.update(server_cx, |log_store, cx| {
        log_store.add_language_server(
            headless_server_key.kind.clone(),
            server_id,
            Some(LanguageServerName::new_static("test-server")),
            None,
            None,
            cx,
        );
    });

    let peer_id = proto::PeerId { owner_id: 1, id: 1 };
    local_log_store.update(cx, |log_store, cx| {
        log_store.retain_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(headless_log_store.read_with(server_cx, |log_store, _| {
        log_store
            .language_servers
            .get(&headless_server_key)
            .is_some_and(|state| state.rpc_state.is_some())
    }));

    project.update(cx, |_, cx| {
        cx.emit(project::Event::ToggleLspLogs {
            peer_id,
            server_id,
            enabled: true,
            toggled_log_kind: LogKind::Rpc,
        });
    });
    local_log_store.update(cx, |log_store, cx| {
        log_store.release_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_some())
        }),
        "releasing a local view must preserve downstream demand on the remote host"
    );

    let other_project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    local_log_store.update(cx, |log_store, cx| {
        log_store.add_project(&other_project, cx);
    });
    for event in [project::Event::Rejoined, project::Event::HostReshared] {
        // Forget upstream ownership without changing the remaining downstream demand.
        headless_log_store.update(server_cx, |log_store, cx| {
            assert!(
                log_store
                    .language_servers
                    .remove(&headless_server_key)
                    .is_some()
            );
            log_store.add_language_server(
                headless_server_key.kind.clone(),
                server_id,
                None,
                None,
                None,
                cx,
            );
        });
        other_project.update(cx, |_, cx| cx.emit(event.clone()));
        cx.run_until_parked();
        server_cx.run_until_parked();
        assert!(
            headless_log_store.read_with(server_cx, |log_store, _| {
                log_store
                    .language_servers
                    .get(&headless_server_key)
                    .is_some_and(|state| state.rpc_state.is_none())
            }),
            "reconnecting another project must not replay this project's streams"
        );

        for _ in 0..2 {
            project.update(cx, |_, cx| cx.emit(event.clone()));
            cx.run_until_parked();
            server_cx.run_until_parked();
            assert!(
                headless_log_store.read_with(server_cx, |log_store, _| {
                    log_store
                        .language_servers
                        .get(&headless_server_key)
                        .is_some_and(|state| state.rpc_state.is_some())
                }),
                "{event:?} must replay downstream-only demand without a local view"
            );
        }
    }

    project.update(cx, |_, cx| {
        cx.emit(project::Event::CollaboratorLeft(peer_id));
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(headless_log_store.read_with(server_cx, |log_store, _| {
        log_store
            .language_servers
            .get(&headless_server_key)
            .is_some_and(|state| state.rpc_state.is_none())
    }));

    project.update(cx, |_, cx| {
        cx.emit(project::Event::ToggleLspLogs {
            peer_id,
            server_id,
            enabled: true,
            toggled_log_kind: LogKind::Rpc,
        });
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_some())
        }),
        "downstream demand must enable the stream on the remote host"
    );

    local_log_store.update(cx, |log_store, cx| {
        log_store.retain_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
    });
    project.update(cx, |_, cx| {
        cx.emit(project::Event::ToggleLspLogs {
            peer_id,
            server_id,
            enabled: false,
            toggled_log_kind: LogKind::Rpc,
        });
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_some())
        }),
        "releasing downstream demand must preserve a local view on the remote host"
    );

    local_log_store.update(cx, |log_store, cx| {
        log_store.release_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(headless_log_store.read_with(server_cx, |log_store, _| {
        log_store
            .language_servers
            .get(&headless_server_key)
            .is_some_and(|state| state.rpc_state.is_none())
    }));
    project.update(cx, |_, cx| {
        cx.emit(project::Event::Rejoined);
        cx.emit(project::Event::HostReshared);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_none())
        }),
        "reconnecting must not replay streams without any remaining demand"
    );

    for has_local_view in [false, true] {
        project
            .update(cx, |project, cx| project.shared(1, cx))
            .expect("project should be shareable");
        if has_local_view {
            local_log_store.update(cx, |log_store, cx| {
                log_store.retain_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
            });
        }
        project.update(cx, |_, cx| {
            cx.emit(project::Event::ToggleLspLogs {
                peer_id,
                server_id,
                enabled: true,
                toggled_log_kind: LogKind::Rpc,
            });
        });
        cx.run_until_parked();
        server_cx.run_until_parked();
        assert!(headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_some())
        }));

        project
            .update(cx, |project, cx| project.unshare(cx))
            .expect("shared project should unshare");
        cx.run_until_parked();
        server_cx.run_until_parked();
        assert_eq!(
            headless_log_store.read_with(server_cx, |log_store, _| {
                log_store
                    .language_servers
                    .get(&headless_server_key)
                    .map(|state| state.rpc_state.is_some())
            }),
            Some(has_local_view),
            "unsharing must release downstream demand while preserving local views"
        );

        if has_local_view {
            local_log_store.update(cx, |log_store, cx| {
                log_store.release_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
            });
            cx.run_until_parked();
            server_cx.run_until_parked();
            assert!(headless_log_store.read_with(server_cx, |log_store, _| {
                log_store
                    .language_servers
                    .get(&headless_server_key)
                    .is_some_and(|state| state.rpc_state.is_none())
            }));
        }
    }
}

#[gpui::test]
async fn test_log_store_keys_remote_events_by_primary_kind_on_supplementary_id_collision(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let server_fs = Arc::new(FakeFs::new(server_cx.executor()));
    server_fs
        .insert_tree(path!("/code"), json!({ "project1": { "README.md": "" } }))
        .await;
    let (project, _headless) = init_test(&server_fs, cx, server_cx).await;

    let log_store = cx.new(|cx| LogStore::new(false, cx));
    log_store.update(cx, |log_store, cx| log_store.add_project(&project, cx));

    // A supplementary server (e.g. Copilot) allocates its ID from the local
    // registry, which may collide numerically with a host-side server ID.
    let server_id = LanguageServerId(42);
    let supplementary_server_key = LanguageServerLogKey::new(
        LanguageServerKind::Supplementary {
            project: project.downgrade(),
        },
        server_id,
    );
    log_store.update(cx, |log_store, cx| {
        log_store.add_language_server(
            LanguageServerKind::Supplementary {
                project: project.downgrade(),
            },
            server_id,
            Some(LanguageServerName::new_static("copilot")),
            None,
            None,
            cx,
        );
    });

    project.update(cx, |_, cx| {
        cx.emit(project::Event::LanguageServerLog(
            server_id,
            LanguageServerLogType::Log(lsp::MessageType::LOG),
            "host server log".to_string(),
        ));
    });
    cx.run_until_parked();

    let remote_server_key = LanguageServerLogKey::new(
        LanguageServerKind::Remote {
            project: project.downgrade(),
        },
        server_id,
    );
    log_store.read_with(cx, |log_store, _| {
        assert_eq!(
            log_store.server_logs(&remote_server_key).map(|logs| {
                logs.iter()
                    .map(|log| log.as_ref().to_string())
                    .collect::<Vec<_>>()
            }),
            Some(vec!["host server log".to_string()]),
            "host server logs should be keyed by the remote server kind"
        );
        assert_eq!(
            log_store
                .server_logs(&supplementary_server_key)
                .map(|logs| logs.len()),
            Some(0),
            "host server logs should not leak into the supplementary server with the same ID"
        );
    });
}

#[gpui::test]
async fn managed_resource_approvals_reach_the_client(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use managed_resources::{
        ExecutionBillRoot, ManagedResource, ManagedResourceCommand, NpmResourceId,
        ResourceAccessError, ResourceAcquisition, ResourceExecutionBill, ResourceId,
    };

    struct ManagementProbe;
    impl ManagedResource for ManagementProbe {
        type Key = String;
        type Context = ();
        type CommandKind = managed_resources::NpmCommandKind;
        fn context(_: &mut gpui::App) -> gpui::Task<anyhow::Result<std::rc::Rc<()>>> {
            gpui::Task::ready(Ok(std::rc::Rc::new(())))
        }
        fn id(key: &String) -> ResourceId {
            ResourceId::Npm {
                payload: NpmResourceId { name: key.clone() },
            }
        }
        async fn obtain(
            _: &String,
            _: &(),
            _: managed_resources::AuthorizeResourceCommand,
        ) -> anyhow::Result<ResourceAcquisition<Self>> {
            Ok(ResourceAcquisition::RequiresAction(Box::new(|| {
                async { anyhow::bail!("management attempt reached") }.boxed_local()
            })))
        }
    }
    impl ManagedResourceCommand<Self> for ManagementProbe {
        type Output = ();
        fn command_kind(&self) -> managed_resources::NpmCommandKind {
            managed_resources::NpmCommandKind::Run
        }
        fn permission_command(&self) -> managed_resources::ResourceCommand {
            panic!("management did not return a resource")
        }
        async fn run(self, _: &Self, _: &gpui::BackgroundExecutor) {
            panic!("management did not return a resource")
        }
    }

    let fs = FakeFs::new(server_cx.executor());
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let store = headless.read_with(server_cx, |project, _| project.managed_resources.clone());
    cx.update(|cx| theme_settings::init(theme::LoadThemes::JustBase, cx));
    let (workspace, cx) = cx
        .add_window_view(|window, cx| workspace::Workspace::test_new(project.clone(), window, cx));
    for (settings, answer, denied) in [
        (r#"{}"#, None, false),
        (
            r#"{"experimental":{"permissions":{"management":"ask"}}}"#,
            Some("Deny"),
            true,
        ),
        (
            r#"{"experimental":{"permissions":{"management":"ask"}}}"#,
            Some("Allow"),
            false,
        ),
        (
            r#"{"experimental":{"permissions":{"default":"allowed","resources":[{"resource":"npm","management":"ask"}]}}}"#,
            Some("Deny"),
            true,
        ),
        (
            r#"{"experimental":{"permissions":{"management":"never"}}}"#,
            None,
            true,
        ),
    ] {
        server_cx.update_global(|store: &mut SettingsStore, cx| {
            store
                .set_server_settings(settings, cx)
                .expect("server settings");
        });
        server_cx.run_until_parked();
        let mut task = store.update(server_cx, |store, cx| {
            store.execute_command::<ManagementProbe, _>(
                "remote-runtime".into(),
                Rc::new(()),
                ResourceExecutionBill {
                    root: ExecutionBillRoot::Extension {
                        id: "remote-extension".into(),
                    },
                    reasoning: vec!["Install dependencies".into()],
                    source: None,
                },
                ManagementProbe,
                cx,
            )
        });
        if let Some(answer) = answer {
            cx.run_until_parked();
            assert!(
                (&mut task).now_or_never().is_none(),
                "must wait for the client"
            );
            assert!(!cx.has_pending_prompt());
            workspace.read_with(cx, |workspace, _| {
                assert_eq!(workspace.notification_views().len(), 1)
            });
            let bounds = cx.debug_bounds(answer).expect("approval button");
            cx.simulate_click(
                gpui::point(bounds.left() + gpui::px(12.), bounds.center().y),
                gpui::Modifiers::none(),
            );
        }
        let result = task.await;
        if denied {
            assert!(matches!(result, Err(ResourceAccessError::Denied)));
        } else {
            assert!(
                matches!(result, Err(ResourceAccessError::Obtain(_))),
                "approval must reach the deferred management attempt"
            );
        }
        assert!(!cx.has_pending_prompt());
    }
}

#[gpui::test]
async fn ssh_always_approvals_use_desktop_user_settings(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use managed_resources::{
        ExecutionBillRoot, ManagedResource, ManagedResourceCommand, NpmResourceId,
        ResourceAcquisition, ResourceCommand, ResourceExecutionBill, ResourceId,
        ResourcePermission, ResourcePermissionRequest, RunNpmSubcommand,
    };

    struct InstallProbe;
    impl ManagedResource for InstallProbe {
        type Key = String;
        type Context = ();
        type CommandKind = managed_resources::NpmCommandKind;
        fn context(_: &mut gpui::App) -> gpui::Task<anyhow::Result<Rc<()>>> {
            gpui::Task::ready(Ok(Rc::new(())))
        }
        fn id(key: &String) -> ResourceId {
            ResourceId::Npm {
                payload: NpmResourceId { name: key.clone() },
            }
        }
        async fn obtain(
            _: &String,
            _: &(),
            _: managed_resources::AuthorizeResourceCommand,
        ) -> anyhow::Result<ResourceAcquisition<Self>> {
            Ok(ResourceAcquisition::Ready {
                resource: Self,
                action: None,
            })
        }
    }
    impl ManagedResourceCommand<Self> for InstallProbe {
        type Output = bool;
        fn command_kind(&self) -> managed_resources::NpmCommandKind {
            managed_resources::NpmCommandKind::Install
        }
        fn permission_command(&self) -> ResourceCommand {
            ResourceCommand::RunNpmSubcommand(RunNpmSubcommand {
                directory: Some("/remote/project".into()),
                subcommand: "install".into(),
                args: vec!["example-server@1.2.3".into()],
            })
        }
        async fn run(self, _: &Self, _: &gpui::BackgroundExecutor) -> bool {
            true
        }
    }

    let server_fs = FakeFs::new(server_cx.executor());
    let approvals = Arc::new(AtomicUsize::new(0));
    let (project, headless) = init_test_with_connection_config(&server_fs, cx, server_cx, {
        let approvals = approvals.clone();
        move |options, cx| {
            remote::MockConnection::intercept_messages(
                options,
                cx,
                |_| {},
                move |envelope| {
                    if matches!(
                        &envelope.payload,
                        Some(proto::envelope::Payload::ResourceApprovalRequest(_))
                    ) {
                        approvals.fetch_add(1, Ordering::SeqCst);
                    }
                },
            )
        }
    })
    .await;
    let initial_settings =
        r#"{"proxy":"http://desktop:1234","experimental":{"permissions":{"default":"prompt"}}}"#;
    cx.update_global(|settings: &mut SettingsStore, cx| {
        settings.set_user_settings(initial_settings, cx)
    })
    .expect("initial desktop settings");
    server_cx
        .update_global(|settings: &mut SettingsStore, cx| {
            settings.set_server_settings(
                r#"{"experimental":{"permissions":{"management":"never"}}}"#,
                cx,
            )
        })
        .expect("management-only host override");
    cx.update(|cx| theme_settings::init(theme::LoadThemes::JustBase, cx));
    let session = headless.read_with(server_cx, |project, _| project.session.clone());
    let client_fs = project.read_with(cx, |project, _| project.fs().clone());
    client_fs
        .create_dir(paths::settings_file().parent().expect("settings directory"))
        .await
        .expect("create settings directory");
    client_fs
        .atomic_write(paths::settings_file().clone(), initial_settings.into())
        .await
        .expect("initial user settings");
    let (workspace, cx) = cx
        .add_window_view(|window, cx| workspace::Workspace::test_new(project.clone(), window, cx));

    for (index, (management, answer, allowed)) in [
        (false, "Allow", true),
        (false, "Deny", false),
        (false, "Allow Always", true),
        (false, "Deny Always", false),
        (true, "Allow Always", true),
        (true, "Deny Always", false),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("remote-runtime-{index}");
        let resource = ResourceId::Npm {
            payload: NpmResourceId { name: name.clone() },
        };
        let bill = ResourceExecutionBill {
            root: ExecutionBillRoot::LanguageServer {
                name: "remote-server".into(),
            },
            reasoning: vec!["Install the remote language server".into()],
            source: None,
        };
        let request = if management {
            ResourcePermissionRequest::Manage { resource, bill }
        } else {
            ResourcePermissionRequest::ExecuteCommand {
                resource,
                command: ResourceCommand::RunNpmSubcommand(RunNpmSubcommand {
                    directory: Some("/remote/project".into()),
                    subcommand: "install".into(),
                    args: vec!["example-server@1.2.3".into()],
                }),
                bill,
            }
        };
        let before = client_fs
            .load(paths::settings_file())
            .await
            .expect("user settings");
        let mut response = session
            .request(proto::ResourceApprovalRequest {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                request_json: serde_json::to_string(&request).expect("serialize request"),
            })
            .boxed_local();
        assert!((&mut response).now_or_never().is_none());
        cx.run_until_parked();
        assert!((&mut response).now_or_never().is_none());
        assert!(!cx.has_pending_prompt());
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.notification_views().len(), 1)
        });
        let bounds = cx.debug_bounds(answer).expect("approval button");
        let position = if answer.ends_with("Always") {
            bounds.center()
        } else {
            gpui::point(bounds.left() + px(12.), bounds.center().y)
        };
        cx.simulate_click(position, gpui::Modifiers::none());
        assert_eq!(response.await.expect("approval response").allowed, allowed);
        cx.run_until_parked();
        assert_eq!(approvals.load(Ordering::SeqCst), index + 1);
        let saved = client_fs
            .load(paths::settings_file())
            .await
            .expect("saved user settings");
        if !answer.ends_with("Always") {
            assert_eq!(saved, before, "one-shot decisions must not persist");
            continue;
        }
        let saved: serde_json::Value = serde_json::from_str(&saved).expect("settings JSON");
        assert_eq!(saved["proxy"], "http://desktop:1234");
        let rule = saved["experimental"]["permissions"]["resources"]
            .as_array()
            .expect("rules")
            .iter()
            .find(|rule| rule["resource"]["payload"]["name"] == name)
            .expect("remembered resource");
        if management {
            assert_eq!(
                rule["management"],
                if allowed { "automatic" } else { "never" }
            );
        } else {
            assert_eq!(
                rule["commands"],
                serde_json::json!([{"command":"install","permission":if allowed {"allowed"} else {"denied"}}])
            );
        }
        assert!(
            !server_fs.is_file(paths::settings_file()).await,
            "desktop approvals must not write a host settings file"
        );
        if !management && answer == "Allow Always" {
            let store =
                headless.read_with(server_cx, |project, _| project.managed_resources.clone());
            assert_eq!(
                store.read_with(server_cx, |store, _| store
                    .permissions()
                    .into_content()
                    .default),
                Some(ResourcePermission::Prompt),
                "retry must rely on the remembered rule, not an allow-by-default policy"
            );
            assert_eq!(
                store.read_with(server_cx, |store, _| store
                    .permission(&InstallProbe::id(&name))),
                Some(ResourcePermission::Denied),
                "host management override must remain in force"
            );
            let requests_before = approvals.load(Ordering::SeqCst);
            let mut retry = store.update(server_cx, |store, cx| {
                store.execute_command::<InstallProbe, _>(
                    name.clone(),
                    Rc::new(()),
                    ResourceExecutionBill {
                        root: ExecutionBillRoot::LanguageServer {
                            name: "remote-server".into(),
                        },
                        reasoning: vec!["Retry installation".into()],
                        source: None,
                    },
                    InstallProbe,
                    cx,
                )
            });
            cx.run_until_parked();
            assert_eq!(
                approvals.load(Ordering::SeqCst),
                requests_before,
                "remembered Install must not send another approval RPC"
            );
            assert!(
                workspace.read_with(cx, |workspace, _| workspace.notification_views().is_empty())
            );
            assert!(
                (&mut retry)
                    .now_or_never()
                    .expect("retry must not await approval")
                    .expect("remembered Install permission"),
                "host command must execute"
            );
        }
    }
}

#[gpui::test]
async fn managed_resource_snapshots_use_server_settings(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use managed_resources::{NpmResourceId, ResourceId, ResourcePermission, StateUpdated};

    let fs = FakeFs::new(server_cx.executor());
    let (_project, headless) = init_test(&fs, cx, server_cx).await;
    let store = headless.read_with(server_cx, |project, _| project.managed_resources.clone());
    fs.create_dir(paths::settings_file().parent().expect("settings directory"))
        .await
        .expect("create settings directory");
    let initial = r#"{"proxy":"http://remote:1234","experimental":{"permissions":{"default":"allowed","resources":[]}}}"#;
    fs.insert_file(paths::settings_file(), initial.as_bytes().to_vec())
        .await;
    server_cx.update_global(|settings: &mut SettingsStore, cx| {
        settings
            .set_server_settings(initial, cx)
            .expect("server settings");
    });
    server_cx.run_until_parked();
    let user_settings = server_cx.read(|cx| {
        serde_json::to_value(cx.global::<SettingsStore>().raw_user_settings())
            .expect("user settings")
    });
    let id = ResourceId::Npm {
        payload: NpmResourceId {
            name: "remote-runtime".into(),
        },
    };
    assert_eq!(
        store.read_with(server_cx, |store, _| store.permission(&id)),
        Some(ResourcePermission::Allowed)
    );
    store.update(server_cx, |store, cx| {
        store.set_permission(id.clone(), ResourcePermission::Denied, cx)
    });
    server_cx.run_until_parked();
    let persisted: serde_json::Value = serde_json::from_str(
        &fs.load(paths::settings_file())
            .await
            .expect("persisted settings"),
    )
    .expect("valid settings");
    assert_eq!(persisted["proxy"], "http://remote:1234");
    assert_eq!(
        persisted["experimental"]["permissions"],
        serde_json::to_value(store.read_with(server_cx, |store, _| store.permissions()))
            .expect("snapshot")
    );
    server_cx.read(|cx| {
        assert_eq!(
            serde_json::to_value(cx.global::<SettingsStore>().raw_user_settings())
                .expect("user settings"),
            user_settings,
            "server writes must not overwrite client user settings"
        )
    });

    let updates = Rc::new(RefCell::new(0));
    let _subscription = server_cx.update(|cx| {
        cx.subscribe(&store, {
            let updates = updates.clone();
            move |_, _: &StateUpdated, _| *updates.borrow_mut() += 1
        })
    });
    server_cx.update_global(|settings: &mut SettingsStore, cx| {
        settings
            .set_server_settings(initial, cx)
            .expect("external server edit");
    });
    server_cx.run_until_parked();
    assert_eq!(
        store.read_with(server_cx, |store, _| store.permission(&id)),
        Some(ResourcePermission::Allowed)
    );
    assert_eq!(*updates.borrow(), 0, "incoming snapshots must not echo");
}

pub async fn init_test(
    server_fs: &Arc<FakeFs>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Entity<Project>, Entity<HeadlessProject>) {
    init_test_with_connection_config(server_fs, cx, server_cx, |_, _| {}).await
}

async fn init_test_with_connection_config(
    server_fs: &Arc<FakeFs>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
    configure: impl FnOnce(&remote::RemoteConnectionOptions, &mut gpui::App),
) -> (Entity<Project>, Entity<HeadlessProject>) {
    let server_fs = server_fs.clone();
    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    let (opts, ssh_server_client, _) = RemoteClient::fake_server(cx, server_cx);
    cx.update(|cx| configure(&opts, cx));
    let http_client = Arc::new(BlockedHttpClient);
    let languages = Arc::new(LanguageRegistry::new(cx.executor()));
    let proxy = Arc::new(ExtensionHostProxy::new());
    server_cx.update(HeadlessProject::init);
    let headless = server_cx.new(|cx| {
        HeadlessProject::new(
            crate::HeadlessAppState {
                session: ssh_server_client.clone(),
                fs: server_fs.clone(),
                http_client,
                managed_resources: HeadlessProject::create_managed_resources(ssh_server_client, cx),
                languages,
                extension_host_proxy: proxy,
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });

    let ssh = RemoteClient::connect_mock(opts, cx).await;
    let project = build_project(ssh, cx);
    project
        .update(cx, {
            let headless = headless.clone();
            |_, cx| cx.on_release(|_, _| drop(headless))
        })
        .detach();
    (project, headless)
}

#[ctor::ctor(unsafe)]
fn init_logger() {
    zlog::init_test();
}

#[cfg(not(windows))]
fn stdio_launch_args(output_path: &Path, initialize_result: &str) -> Vec<String> {
    let script = format!(
        r#"printf '%s\n' "${MOCK_STDIO_FRAME_HEX}" > "$1"
IFS= read -r line
printf '%s\n' "$line" >> "$1"
id=$(printf '%s' "$line" | sed -nE 's/^\{{"jsonrpc":"2.0","id":("[^"]*"|[0-9]+),.*/\1/p')
printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$2"
exec cat >/dev/null"#
    );
    vec![
        String::from("-c"),
        script,
        String::from("sh"),
        output_path.display().to_string(),
        String::from(initialize_result),
    ]
}

#[cfg(not(windows))]
fn read_stdio_launch(output_path: &Path) -> (RemoteCommand, serde_json::Value) {
    let output = std::fs::read_to_string(output_path).unwrap();
    let (frame_hex, first_line) = output.trim_end().split_once('\n').unwrap();
    let frame = (0..frame_hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&frame_hex[index..index + 2], 16).unwrap())
        .collect::<Vec<_>>();
    let mut frame = &frame[..];
    let command = RemoteCommand::read(&mut frame).unwrap();
    assert_eq!(frame, b"");
    (command, serde_json::from_str(first_line).unwrap())
}

fn build_project(ssh: Entity<RemoteClient>, cx: &mut TestAppContext) -> Entity<Project> {
    cx.update(|cx| {
        if !cx.has_global::<SettingsStore>() {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        }
    });

    let client = cx.update(|cx| {
        Client::new(
            Arc::new(FakeSystemClock::new()),
            FakeHttpClient::with_404_response(),
            cx,
        )
    });

    let node = cx.new(|_| managed_resources::ManagedResourceStore::default());
    let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
    let languages = Arc::new(LanguageRegistry::test(cx.executor()));
    let fs = FakeFs::new(cx.executor());

    cx.update(|cx| {
        Project::init(&client, cx);
    });

    cx.update(|cx| Project::remote(ssh, client, node, user_store, languages, fs, false, cx))
}
