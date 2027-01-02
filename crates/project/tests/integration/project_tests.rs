#![allow(clippy::format_collect)]

mod agent_registry_store;
mod bookmark_store;
mod color_extractor;
mod context_server_store;
mod debugger;
mod dynamic_registration;
mod git_store;
mod image_store;
mod lsp_command;
mod lsp_store;
mod manifest_tree;
mod project_search;
mod search;
mod search_history;
mod signature_help;
mod task_inventory;
mod trusted_worktrees;
mod yarn;

use anyhow::Result;
use async_trait::async_trait;
use buffer_diff::{
    BufferDiff, DiffHunkSecondaryStatus, DiffHunkStatus, DiffHunkStatusKind, assert_hunks,
};
use collections::{BTreeSet, HashMap, HashSet};
use fs::{FakeFs, PathEventKind, RealFs, RenameOptions};
use futures::{FutureExt as _, StreamExt, channel::oneshot, future};
use git::{
    GitHostingProviderRegistry,
    repository::{RepoPath, repo_path},
    status::{DiffStat, FileStatus, StatusCode, TrackedStatus},
};
use gpui::{
    App, AppContext, BackgroundExecutor, BorrowAppContext, Entity, FutureExt, SharedString, Task,
    TestAppContext, UpdateGlobal,
};
use itertools::Itertools;
use language::{
    Bias, Buffer, BufferEvent, Diagnostic, DiagnosticEntry, DiagnosticEntryRef, DiagnosticMessage,
    DiagnosticSet, DiagnosticSourceKind, DiskState, FakeLspAdapter, Language, LanguageAwareStyling,
    LanguageConfig, LanguageConfigOverride, LanguageMatcher, LanguageName, LineEnding,
    ManifestName, ManifestProvider, ManifestQuery, OffsetRangeExt, Override, Point, ToPoint,
    Toolchain, ToolchainList, ToolchainLister, ToolchainMetadata,
    language_settings::{
        Formatter, FormatterList, LanguageSettings, LanguageSettingsContent, LineEndingSetting,
    },
    markdown_lang, rust_lang, tree_sitter_typescript,
};
use lsp::{
    CodeActionKind, DEFAULT_LSP_REQUEST_TIMEOUT, DiagnosticSeverity, DocumentChanges,
    FileOperationFilter, LanguageServerId, LanguageServerName, NumberOrString, TextDocumentEdit,
    Uri, WillRenameFiles, notification::DidRenameFiles,
};
use parking_lot::Mutex;
use paths::{config_dir, global_gitignore_path, tasks_file};
use postage::stream::Stream as _;
use pretty_assertions::{assert_eq, assert_matches};
use project::{
    Event, TaskContexts,
    git_store::{GitStoreEvent, Repository, RepositoryEvent, StatusEntry, pending_op},
    search::{SearchQuery, SearchResult, SearchScope},
    task_store::{TaskSettingsLocation, TaskStore},
    *,
};
use rand::{Rng as _, rngs::StdRng};
use serde_json::json;
use settings::{GlobalLspSettingsContent, SettingsStore, SplicingVec};
#[cfg(target_os = "linux")]
use settings::{LocalSettingsKind, LocalSettingsPath};
#[cfg(not(windows))]
use std::os;
use std::{
    cell::RefCell,
    env, mem,
    num::NonZeroU32,
    ops::Range,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    str::FromStr,
    sync::{Arc, OnceLock, atomic},
    task::Poll,
    time::Duration,
};
#[cfg(target_os = "linux")]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};
#[cfg(unix)]
use std::{
    fs::OpenOptions,
    sync::mpsc::{self, RecvTimeoutError},
};
use sum_tree::SumTree;
use task::{ResolvedTask, ShellKind, TaskContext};
use text::{Anchor, PointUtf16, ReplicaId, ToOffset, Unclipped};
use unindent::Unindent as _;
#[cfg(unix)]
use util::ResultExt as _;
use util::{
    RandomCharIter, TryFutureExt as _, assert_set_eq, maybe, path,
    paths::{PathMatcher, PathStyle},
    rel_path::{RelPath, rel_path},
    test::{TempTree, marked_text_offsets},
    uri,
};
use worktree::WorktreeModelHandle as _;

#[gpui::test]
async fn test_block_via_channel(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();

    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    let _thread = std::thread::spawn(move || {
        #[cfg(not(target_os = "windows"))]
        std::fs::metadata("/tmp").unwrap();
        #[cfg(target_os = "windows")]
        std::fs::metadata("C:/Windows").unwrap();
        std::thread::sleep(Duration::from_millis(1000));
        tx.unbounded_send(1).unwrap();
    });
    rx.next().await.unwrap();
}

#[gpui::test]
async fn test_block_via_smol(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();

    let io_task = smol::unblock(move || {
        println!("sleeping on thread {:?}", std::thread::current().id());
        std::thread::sleep(Duration::from_millis(10));
        1
    });

    let task = cx.foreground_executor().spawn(async move {
        io_task.await;
    });

    task.await;
}

#[gpui::test]
async fn test_default_session_work_dirs_prefers_directory_worktrees_over_single_file_parents(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "dir-project": {
                "src": {
                    "main.rs": "fn main() {}"
                }
            },
            "single-file.rs": "fn helper() {}"
        }),
    )
    .await;

    let project = Project::test(
        fs,
        [
            Path::new(path!("/root/single-file.rs")),
            Path::new(path!("/root/dir-project")),
        ],
        cx,
    )
    .await;

    let work_dirs = project.read_with(cx, |project, cx| project.default_path_list(cx));
    let ordered_paths = work_dirs.ordered_paths().cloned().collect::<Vec<_>>();

    assert_eq!(
        ordered_paths,
        vec![
            PathBuf::from(path!("/root/dir-project")),
            PathBuf::from(path!("/root")),
        ]
    );
}

#[gpui::test]
async fn test_default_session_work_dirs_falls_back_to_home_for_empty_project(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs, [], cx).await;

    let work_dirs = project.read_with(cx, |project, cx| project.default_path_list(cx));
    let ordered_paths = work_dirs.ordered_paths().cloned().collect::<Vec<_>>();

    assert_eq!(ordered_paths, vec![paths::home_dir().to_path_buf()]);
}

// NOTE:
// While POSIX symbolic links are somewhat supported on Windows, they are an opt in by the user, and thus
// we assume that they are not supported out of the box.
#[cfg(not(windows))]
#[gpui::test]
async fn test_symlinks(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let dir = TempTree::new(json!({
        "root": {
            "apple": "",
            "banana": {
                "carrot": {
                    "date": "",
                    "endive": "",
                }
            },
            "fennel": {
                "grape": "",
            }
        }
    }));

    let root_link_path = dir.path().join("root_link");
    os::unix::fs::symlink(dir.path().join("root"), &root_link_path).unwrap();
    os::unix::fs::symlink(
        dir.path().join("root/fennel"),
        dir.path().join("root/finnochio"),
    )
    .unwrap();

    let project = Project::test(
        RealFs::new(None, cx.executor()),
        [root_link_path.as_ref()],
        cx,
    )
    .await;

    project.update(cx, |project, cx| {
        let tree = project.worktrees(cx).next().unwrap().read(cx);
        assert_eq!(tree.file_count(), 5);
        assert_eq!(
            tree.entry_for_path(rel_path("fennel/grape")).unwrap().inode,
            tree.entry_for_path(rel_path("finnochio/grape"))
                .unwrap()
                .inode
        );
    });
}

#[cfg(not(windows))]
#[gpui::test]
async fn test_resolve_abs_file_link_project_aliases(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(vec!["**/hidden".to_string()]));
            });
        });
    });

    let directory = TempTree::new(json!({
        "project": {
            "sub": {},
            "hidden": {"unopened.rs": "unindexed"},
        },
        "outside": {
            "child": {},
            "target.rs": "saved",
            "link.rs": "actual outside target",
        },
    }));
    let root = directory.path().join("project");
    let target = directory.path().join("outside/target.rs");
    os::unix::fs::symlink(&target, root.join("link.rs")).unwrap();
    os::unix::fs::symlink(root.join("sub"), root.join("hop")).unwrap();
    os::unix::fs::symlink(directory.path().join("outside/child"), root.join("escape")).unwrap();
    let outside_alias = directory.path().join("outside/alias.rs");
    os::unix::fs::symlink(&target, &outside_alias).unwrap();

    let project = Project::test(RealFs::new(None, cx.executor()), [root.as_path()], cx).await;
    let alias = project.read_with(cx, |project, cx| {
        project
            .project_path_for_absolute_path(&root.join("link.rs"), cx)
            .unwrap()
    });
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(alias.clone(), cx))
        .await
        .unwrap();
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "unsaved ")], None, cx);
    });

    for relative_path in ["hop/../link.rs", "hidden/../link.rs"] {
        let path = root.join(relative_path);
        let resolved = project
            .update(cx, |project, cx| {
                project.resolve_abs_file_link(path.to_str().unwrap(), cx)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.project_path(), Some(&alias), "{relative_path}");
        let reopened = project
            .update(cx, |project, cx| {
                project.open_buffer(resolved.project_path().unwrap().clone(), cx)
            })
            .await
            .unwrap();
        assert_eq!(reopened, buffer);
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(buffer.text(), "unsaved saved");
            assert!(buffer.is_dirty());
        });
    }

    let unindexed_path = root.join("hidden/unopened.rs");
    let unindexed_alias = project.read_with(cx, |project, cx| {
        let path = project
            .project_path_for_absolute_path(&unindexed_path, cx)
            .unwrap();
        assert!(project.entry_for_path(&path, cx).is_none());
        assert!(project.get_open_buffer(&path, cx).is_none());
        assert!(
            project
                .entry_for_path(&(alias.worktree_id, rel_path("hidden")).into(), cx)
                .is_none()
        );
        path
    });
    let resolved = project
        .update(cx, |project, cx| {
            project.resolve_abs_file_link(unindexed_path.to_str().unwrap(), cx)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.project_path(), Some(&unindexed_alias));

    for (input, expected) in [
        (
            root.join("escape/../link.rs"),
            directory.path().join("outside/link.rs"),
        ),
        (outside_alias, target),
    ] {
        let resolved = project
            .update(cx, |project, cx| {
                project.resolve_abs_file_link(input.to_str().unwrap(), cx)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.abs_path(), expected.to_str());
    }
    let missing = root.join("missing/../link.rs");
    let resolved = project
        .update(cx, |project, cx| {
            project.resolve_abs_file_link(missing.to_str().unwrap(), cx)
        })
        .await
        .unwrap();
    assert!(resolved.is_none());
    project.read_with(cx, |project, cx| {
        assert_eq!(project.worktrees(cx).count(), 1);
        assert_eq!(project.get_open_buffer(&alias, cx), Some(buffer));
    });
}

#[cfg(target_os = "linux")]
#[gpui::test]
async fn test_resolve_abs_file_link_rejects_non_utf8_target(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    let directory = TempTree::new(json!({}));
    let target = directory.path().join(OsStr::from_bytes(b"\xff.rs"));
    std::fs::write(&target, "actual target").unwrap();
    std::fs::write(directory.path().join("�.rs"), "replacement-character decoy").unwrap();
    let alias = directory.path().join("alias.rs");
    os::unix::fs::symlink(&target, &alias).unwrap();
    let project = Project::test(RealFs::new(None, cx.executor()), [], cx).await;
    let error = project
        .update(cx, |project, cx| {
            project.resolve_abs_file_link(alias.to_str().unwrap(), cx)
        })
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "canonical file path is not valid UTF-8");
    project.read_with(cx, |project, cx| {
        assert_eq!(project.worktrees(cx).count(), 0);
    });
}

#[gpui::test]
async fn test_editorconfig_support(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let dir = TempTree::new(json!({
        ".editorconfig": r#"
        root = true
        [*.rs]
            indent_style = tab
            indent_size = 3
            end_of_line = lf
            insert_final_newline = true
            trim_trailing_whitespace = true
            max_line_length = 120
        [*.js]
            tab_width = 10
            trim_trailing_whitespace = false
            max_line_length = off
        [*.json]
            trim_trailing_whitespace = true
        "#,
        ".zed": {
            "settings.json": r#"{
                "tab_size": 8,
                "hard_tabs": false,
                "ensure_final_newline_on_save": false,
                "remove_trailing_whitespace_on_save": false,
                "preferred_line_length": 64,
                "soft_wrap": "editor_width",
                "languages": {
                    "JavaScript": {
                        "remove_trailing_whitespace_on_save": true,
                    },
                    "JSON": {
                        "remove_trailing_whitespace_on_save": true,
                    },
                    "Markdown": {
                        "remove_trailing_whitespace_on_save": true,
                    },
                },
            }"#,
        },
        "a.rs": "fn a() {\n    A\n}",
        "b": {
            ".editorconfig": r#"
            [*.rs]
                indent_size = 2
                max_line_length = off,
            "#,
            "b.rs": "fn b() {\n    B\n}",
        },
        "c.js": "def c\n  C\nend",
        "d": {
            ".editorconfig": r#"
            [*.rs]
                indent_size = 1
            "#,
            "d.rs": "fn d() {\n    D\n}",
        },
        "e": {
            ".editorconfig": r#"
            [*.rs]
                indent_size = 5
                indent_style = space
                max_line_length =
            "#,
            "e.rs": "fn e() {\n    E\n}",
        },
        "README.json": "tabs are better\n",
        "README.md": "spaces are meaningful  \n",
    }));

    let path = dir.path();
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree_from_real_fs(path, path).await;
    let project = Project::test(fs, [path], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(js_lang());
    language_registry.add(json_lang());
    language_registry.add(markdown_lang());
    language_registry.add(rust_lang());

    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();

    let settings_for = async |path: &str, cx: &mut TestAppContext| -> Arc<LanguageSettings> {
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree.read(cx).id(), rel_path(path)), cx)
            })
            .await
            .unwrap();
        cx.update(|cx| LanguageSettings::for_buffer(&buffer.read(cx), cx))
    };

    let settings_a = settings_for("a.rs", cx).await;
    let settings_b = settings_for("b/b.rs", cx).await;
    let settings_c = settings_for("c.js", cx).await;
    let settings_d = settings_for("d/d.rs", cx).await;
    let settings_e = settings_for("e/e.rs", cx).await;
    let settings_readme = settings_for("README.json", cx).await;
    let settings_markdown = settings_for("README.md", cx).await;
    // .editorconfig overrides .zed/settings
    assert_eq!(Some(settings_a.tab_size), NonZeroU32::new(3));
    assert_eq!(settings_a.hard_tabs, true);
    assert_eq!(settings_a.ensure_final_newline_on_save, true);
    // .editorconfig can disable trailing whitespace removal, but should not
    // re-enable it when Zed settings have disabled it.
    assert_eq!(settings_a.remove_trailing_whitespace_on_save, false);
    assert_eq!(settings_a.line_ending, LineEndingSetting::EnforceLf);
    assert_eq!(settings_a.preferred_line_length, 120);

    // .editorconfig in b/ overrides .editorconfig in root
    assert_eq!(Some(settings_b.tab_size), NonZeroU32::new(2));

    // .editorconfig in subdirectory overrides .editorconfig in root
    assert_eq!(Some(settings_d.tab_size), NonZeroU32::new(1));

    // Non-empty values in e/ are parsed and applied as usual.
    assert_eq!(Some(settings_e.tab_size), NonZeroU32::new(5));
    assert_eq!(settings_e.hard_tabs, false);
    // An empty value opts out of the inherited `max_line_length = 120`,
    // falling back to .zed/settings.json instead of rejecting the whole file.
    assert_eq!(settings_e.preferred_line_length, 64);

    // "indent_size" is not set, so "tab_width" is used
    assert_eq!(Some(settings_c.tab_size), NonZeroU32::new(10));
    assert_eq!(settings_c.remove_trailing_whitespace_on_save, false);
    assert_eq!(settings_readme.remove_trailing_whitespace_on_save, true);
    assert_eq!(settings_markdown.remove_trailing_whitespace_on_save, true);

    // When max_line_length is "off", default to .zed/settings.json
    assert_eq!(settings_b.preferred_line_length, 64);
    assert_eq!(settings_c.preferred_line_length, 64);

    // README.md should not be affected by .editorconfig's globe "*.rs"
    assert_eq!(Some(settings_readme.tab_size), NonZeroU32::new(8));
}

#[gpui::test]
async fn test_external_editorconfig_support(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/grandparent"),
        json!({
            ".editorconfig": "[*]\nindent_size = 4\n",
            "parent": {
                ".editorconfig": "[*.rs]\nindent_size = 2\n",
                "worktree": {
                    ".editorconfig": "[*.md]\nindent_size = 3\n",
                    "main.rs": "fn main() {}",
                    "README.md": "# README",
                    "other.txt": "other content",
                }
            }
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/grandparent/parent/worktree").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    language_registry.add(markdown_lang());

    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();
    let settings_for = async |path: &str, cx: &mut TestAppContext| -> Arc<LanguageSettings> {
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree.read(cx).id(), rel_path(path)), cx)
            })
            .await
            .unwrap();
        cx.update(|cx| LanguageSettings::for_buffer(&buffer.read(cx), cx))
    };

    let settings_rs = settings_for("main.rs", cx).await;
    let settings_md = settings_for("README.md", cx).await;
    let settings_txt = settings_for("other.txt", cx).await;

    // main.rs gets indent_size = 2 from parent's external .editorconfig
    assert_eq!(Some(settings_rs.tab_size), NonZeroU32::new(2));

    // README.md gets indent_size = 3 from internal worktree .editorconfig
    assert_eq!(Some(settings_md.tab_size), NonZeroU32::new(3));

    // other.txt gets indent_size = 4 from grandparent's external .editorconfig
    assert_eq!(Some(settings_txt.tab_size), NonZeroU32::new(4));
}

#[gpui::test]
async fn test_internal_editorconfig_root_stops_traversal(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/worktree"),
        json!({
            ".editorconfig": "[*]\nindent_size = 99\n",
            "src": {
                ".editorconfig": "root = true\n[*]\nindent_size = 2\n",
                "file.rs": "fn main() {}",
            }
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/worktree").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree.read(cx).id(), rel_path("src/file.rs")), cx)
        })
        .await
        .unwrap();
    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(2));
    });
}

#[gpui::test]
async fn test_external_editorconfig_root_stops_traversal(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/parent"),
        json!({
            ".editorconfig": "[*]\nindent_size = 99\n",
            "worktree": {
                ".editorconfig": "root = true\n[*]\nindent_size = 2\n",
                "file.rs": "fn main() {}",
            }
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/parent/worktree").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree.read(cx).id(), rel_path("file.rs")), cx)
        })
        .await
        .unwrap();

    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

        // file.rs gets indent_size = 2 from worktree's root config, NOT 99 from parent
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(2));
    });
}

#[gpui::test]
async fn test_external_editorconfig_root_in_parent_stops_traversal(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/grandparent"),
        json!({
            ".editorconfig": "[*]\nindent_size = 99\n",
            "parent": {
                ".editorconfig": "root = true\n[*]\nindent_size = 4\n",
                "worktree": {
                    "file.rs": "fn main() {}",
                }
            }
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/grandparent/parent/worktree").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree.read(cx).id(), rel_path("file.rs")), cx)
        })
        .await
        .unwrap();

    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

        // file.rs gets indent_size = 4 from parent's root config, NOT 99 from grandparent
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(4));
    });
}

#[gpui::test]
async fn test_external_editorconfig_shared_across_worktrees(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/parent"),
        json!({
            ".editorconfig": "root = true\n[*]\nindent_size = 5\n",
            "worktree_a": {
                "file.rs": "fn a() {}",
                ".editorconfig": "[*]\ninsert_final_newline = true\n",
            },
            "worktree_b": {
                "file.rs": "fn b() {}",
                ".editorconfig": "[*]\ninsert_final_newline = false\n",
            }
        }),
    )
    .await;

    let project = Project::test(
        fs,
        [
            path!("/parent/worktree_a").as_ref(),
            path!("/parent/worktree_b").as_ref(),
        ],
        cx,
    )
    .await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    cx.executor().run_until_parked();

    let worktrees: Vec<_> = cx.update(|cx| project.read(cx).worktrees(cx).collect());
    assert_eq!(worktrees.len(), 2);

    for worktree in worktrees {
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree.read(cx).id(), rel_path("file.rs")), cx)
            })
            .await
            .unwrap();

        cx.update(|cx| {
            let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

            // Both worktrees should get indent_size = 5 from shared parent .editorconfig
            assert_eq!(Some(settings.tab_size), NonZeroU32::new(5));
        });
    }
}

#[gpui::test]
async fn test_external_editorconfig_not_loaded_without_internal_config(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/parent"),
        json!({
            ".editorconfig": "[*]\nindent_size = 99\n",
            "worktree": {
                "file.rs": "fn main() {}",
            }
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/parent/worktree").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree.read(cx).id(), rel_path("file.rs")), cx)
        })
        .await
        .unwrap();

    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

        // file.rs should have default tab_size = 4, NOT 99 from parent's external .editorconfig
        // because without an internal .editorconfig, external configs are not loaded
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(4));
    });
}

#[gpui::test]
async fn test_external_editorconfig_modification_triggers_refresh(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/parent"),
        json!({
            ".editorconfig": "[*]\nindent_size = 4\n",
            "worktree": {
                ".editorconfig": "[*]\n",
                "file.rs": "fn main() {}",
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/parent/worktree").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree.read(cx).id(), rel_path("file.rs")), cx)
        })
        .await
        .unwrap();

    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

        // Test initial settings: tab_size = 4 from parent's external .editorconfig
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(4));
    });

    fs.atomic_write(
        PathBuf::from(path!("/parent/.editorconfig")),
        "[*]\nindent_size = 8\n".to_owned(),
    )
    .await
    .unwrap();

    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree.read(cx).id(), rel_path("file.rs")), cx)
        })
        .await
        .unwrap();

    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

        // Test settings updated: tab_size = 8
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(8));
    });
}

#[gpui::test]
async fn test_adding_worktree_discovers_external_editorconfigs(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/parent"),
        json!({
            ".editorconfig": "root = true\n[*]\nindent_size = 7\n",
            "existing_worktree": {
                ".editorconfig": "[*]\n",
                "file.rs": "fn a() {}",
            },
            "new_worktree": {
                ".editorconfig": "[*]\n",
                "file.rs": "fn b() {}",
            }
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/parent/existing_worktree").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            let id = project.worktrees(cx).next().unwrap().read(cx).id();
            project.open_buffer((id, rel_path("file.rs")), cx)
        })
        .await
        .unwrap();

    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

        // Test existing worktree has tab_size = 7
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(7));
    });

    let (new_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/parent/new_worktree"), true, cx)
        })
        .await
        .unwrap();

    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((new_worktree.read(cx).id(), rel_path("file.rs")), cx)
        })
        .await
        .unwrap();

    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

        // Verify new worktree also has tab_size = 7 from shared parent editorconfig
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(7));
    });
}

#[gpui::test]
async fn test_removing_worktree_cleans_up_external_editorconfig(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/parent"),
        json!({
            ".editorconfig": "[*]\nindent_size = 6\n",
            "worktree": {
                ".editorconfig": "[*]\n",
                "file.rs": "fn main() {}",
            }
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/parent/worktree").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let worktree_id = worktree.read_with(cx, |tree, _| tree.id());

    cx.executor().run_until_parked();

    cx.update(|cx| {
        let store = cx.global::<SettingsStore>();
        let (worktree_ids, external_paths, watcher_paths) =
            store.editorconfig_store.read(cx).test_state();

        // Test external config is loaded
        assert!(worktree_ids.contains(&worktree_id));
        assert!(!external_paths.is_empty());
        assert!(!watcher_paths.is_empty());
    });

    project.update(cx, |project, cx| {
        project.remove_worktree(worktree_id, cx);
    });

    cx.executor().run_until_parked();

    cx.update(|cx| {
        let store = cx.global::<SettingsStore>();
        let (worktree_ids, external_paths, watcher_paths) =
            store.editorconfig_store.read(cx).test_state();

        // Test worktree state, external configs, and watchers all removed
        assert!(!worktree_ids.contains(&worktree_id));
        assert!(external_paths.is_empty());
        assert!(watcher_paths.is_empty());
    });
}

#[gpui::test]
async fn test_shared_external_editorconfig_cleanup_with_multiple_worktrees(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/parent"),
        json!({
            ".editorconfig": "root = true\n[*]\nindent_size = 5\n",
            "worktree_a": {
                ".editorconfig": "[*]\n",
                "file.rs": "fn a() {}",
            },
            "worktree_b": {
                ".editorconfig": "[*]\n",
                "file.rs": "fn b() {}",
            }
        }),
    )
    .await;

    let project = Project::test(
        fs,
        [
            path!("/parent/worktree_a").as_ref(),
            path!("/parent/worktree_b").as_ref(),
        ],
        cx,
    )
    .await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    cx.executor().run_until_parked();

    let (worktree_a_id, worktree_b, worktree_b_id) = cx.update(|cx| {
        let worktrees: Vec<_> = project.read(cx).worktrees(cx).collect();
        assert_eq!(worktrees.len(), 2);

        let worktree_a = &worktrees[0];
        let worktree_b = &worktrees[1];
        let worktree_a_id = worktree_a.read(cx).id();
        let worktree_b_id = worktree_b.read(cx).id();
        (worktree_a_id, worktree_b.clone(), worktree_b_id)
    });

    cx.update(|cx| {
        let store = cx.global::<SettingsStore>();
        let (worktree_ids, external_paths, _) = store.editorconfig_store.read(cx).test_state();

        // Test both worktrees have settings and share external config
        assert!(worktree_ids.contains(&worktree_a_id));
        assert!(worktree_ids.contains(&worktree_b_id));
        assert_eq!(external_paths.len(), 1); // single shared external config
    });

    project.update(cx, |project, cx| {
        project.remove_worktree(worktree_a_id, cx);
    });

    cx.executor().run_until_parked();

    cx.update(|cx| {
        let store = cx.global::<SettingsStore>();
        let (worktree_ids, external_paths, watcher_paths) =
            store.editorconfig_store.read(cx).test_state();

        // Test worktree_a is gone but external config remains for worktree_b
        assert!(!worktree_ids.contains(&worktree_a_id));
        assert!(worktree_ids.contains(&worktree_b_id));
        // External config should still exist because worktree_b uses it
        assert_eq!(external_paths.len(), 1);
        assert_eq!(watcher_paths.len(), 1);
    });

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_b.read(cx).id(), rel_path("file.rs")), cx)
        })
        .await
        .unwrap();

    cx.update(|cx| {
        let settings = LanguageSettings::for_buffer(&buffer.read(cx), cx);

        // Test worktree_b still has correct settings
        assert_eq!(Some(settings.tab_size), NonZeroU32::new(5));
    });
}

#[gpui::test]
async fn test_git_provider_project_setting(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        GitHostingProviderRegistry::default_global(cx);
        git_hosting_providers::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    let str_path = path!("/dir");
    let path = Path::new(str_path);

    fs.insert_tree(
        path!("/dir"),
        json!({
            ".zed": {
                "settings.json": r#"{
                    "git_hosting_providers": [
                        {
                            "provider": "gitlab",
                            "base_url": "https://google.com",
                            "name": "foo"
                        }
                    ]
                }"#
            },
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let (_worktree, _) =
        project.read_with(cx, |project, cx| project.find_worktree(path, cx).unwrap());
    cx.executor().run_until_parked();

    cx.update(|cx| {
        let provider = GitHostingProviderRegistry::global(cx);
        assert!(
            provider
                .list_hosting_providers()
                .into_iter()
                .any(|provider| provider.name() == "foo")
        );
    });

    fs.atomic_write(
        Path::new(path!("/dir/.zed/settings.json")).to_owned(),
        "{}".into(),
    )
    .await
    .unwrap();

    cx.run_until_parked();

    cx.update(|cx| {
        let provider = GitHostingProviderRegistry::global(cx);
        assert!(
            !provider
                .list_hosting_providers()
                .into_iter()
                .any(|provider| provider.name() == "foo")
        );
    });
}

#[gpui::test]
async fn test_managing_project_specific_settings(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    TaskStore::init(None);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".zed": {
                "settings.json": r#"{ "tab_size": 8 }"#,
                "tasks.json": r#"[{
                    "label": "cargo check all",
                    "command": "cargo",
                    "args": ["check", "--all"]
                },]"#,
            },
            "a": {
                "a.rs": "fn a() {\n    A\n}"
            },
            "b": {
                ".zed": {
                    "settings.json": r#"{ "tab_size": 2 }"#,
                    "tasks.json": r#"[{
                        "label": "cargo check",
                        "command": "cargo",
                        "args": ["check"]
                    },]"#,
                },
                "b.rs": "fn b() {\n  B\n}"
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();
    let worktree_id = cx.update(|cx| {
        project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        })
    });

    let mut task_contexts = TaskContexts::default();
    task_contexts.active_worktree_context = Some((worktree_id, TaskContext::default()));
    let task_contexts = Arc::new(task_contexts);

    let topmost_local_task_source_kind = TaskSourceKind::Worktree {
        id: worktree_id,
        directory_in_worktree: rel_path(".zed").into(),
        id_base: "local worktree tasks from directory \".zed\"".into(),
    };

    let buffer_a = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree.read(cx).id(), rel_path("a/a.rs")), cx)
        })
        .await
        .unwrap();
    let buffer_b = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree.read(cx).id(), rel_path("b/b.rs")), cx)
        })
        .await
        .unwrap();
    cx.update(|cx| {
        let settings_a = LanguageSettings::for_buffer(&buffer_a.read(cx), cx);
        let settings_b = LanguageSettings::for_buffer(&buffer_b.read(cx), cx);

        assert_eq!(settings_a.tab_size.get(), 8);
        assert_eq!(settings_b.tab_size.get(), 2);
    });

    let all_tasks = cx
        .update(|cx| get_all_tasks(&project, task_contexts.clone(), cx))
        .await
        .into_iter()
        .map(|(source_kind, task)| {
            let resolved = task.resolved;
            (
                source_kind,
                task.resolved_label,
                resolved.args,
                resolved.env,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        all_tasks,
        vec![
            (
                TaskSourceKind::Worktree {
                    id: worktree_id,
                    directory_in_worktree: rel_path("b/.zed").into(),
                    id_base: "local worktree tasks from directory \"b/.zed\"".into()
                },
                "cargo check".to_string(),
                vec!["check".to_string()],
                HashMap::default(),
            ),
            (
                topmost_local_task_source_kind.clone(),
                "cargo check all".to_string(),
                vec!["check".to_string(), "--all".to_string()],
                HashMap::default(),
            ),
        ]
    );

    let (_, resolved_task) = cx
        .update(|cx| get_all_tasks(&project, task_contexts.clone(), cx))
        .await
        .into_iter()
        .find(|(source_kind, _)| source_kind == &topmost_local_task_source_kind)
        .expect("should have one global task");
    project.update(cx, |project, cx| {
        let task_inventory = project
            .task_store()
            .read(cx)
            .task_inventory()
            .cloned()
            .unwrap();
        task_inventory.update(cx, |inventory, _| {
            inventory.task_scheduled(topmost_local_task_source_kind.clone(), resolved_task);
            inventory
                .update_file_based_tasks(
                    TaskSettingsLocation::Global(tasks_file()),
                    Some(
                        &json!([{
                            "label": "cargo check unstable",
                            "command": "cargo",
                            "args": [
                                "check",
                                "--all",
                                "--all-targets"
                            ],
                            "env": {
                                "RUSTFLAGS": "-Zunstable-options"
                            }
                        }])
                        .to_string(),
                    ),
                )
                .unwrap();
        });
    });
    cx.run_until_parked();

    let all_tasks = cx
        .update(|cx| get_all_tasks(&project, task_contexts.clone(), cx))
        .await
        .into_iter()
        .map(|(source_kind, task)| {
            let resolved = task.resolved;
            (
                source_kind,
                task.resolved_label,
                resolved.args,
                resolved.env,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        all_tasks,
        vec![
            (
                topmost_local_task_source_kind.clone(),
                "cargo check all".to_string(),
                vec!["check".to_string(), "--all".to_string()],
                HashMap::default(),
            ),
            (
                TaskSourceKind::Worktree {
                    id: worktree_id,
                    directory_in_worktree: rel_path("b/.zed").into(),
                    id_base: "local worktree tasks from directory \"b/.zed\"".into()
                },
                "cargo check".to_string(),
                vec!["check".to_string()],
                HashMap::default(),
            ),
            (
                TaskSourceKind::AbsPath {
                    abs_path: paths::tasks_file().clone(),
                    id_base: "global tasks.json".into(),
                },
                "cargo check unstable".to_string(),
                vec![
                    "check".to_string(),
                    "--all".to_string(),
                    "--all-targets".to_string(),
                ],
                HashMap::from_iter(Some((
                    "RUSTFLAGS".to_string(),
                    "-Zunstable-options".to_string()
                ))),
            ),
        ]
    );
}

#[cfg(unix)]
#[gpui::test]
async fn test_fifo_settings_file_does_not_block_other_settings_files(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    cx.executor().allow_parking();

    let dir = TempTree::new(json!({
        ".zed": {},
        "b": {
            ".zed": {
                "settings.json": r#"{ "tab_size": 2 }"#,
            },
        },
    }));
    let fifo = dir.path().join(".zed").join("settings.json");
    let status = util::command::new_command("mkfifo")
        .arg(&fifo)
        .status()
        .await
        .unwrap();
    assert_eq!(status.code(), Some(0), "mkfifo {fifo:?} failed");

    let (settings_loaded_tx, settings_loaded_rx) = mpsc::channel::<()>();
    let fifo_releaser = std::thread::spawn(move || {
        if settings_loaded_rx.recv_timeout(Duration::from_secs(10))
            != Err(RecvTimeoutError::Timeout)
        {
            return false;
        }
        while settings_loaded_rx.recv_timeout(Duration::from_millis(1))
            == Err(RecvTimeoutError::Timeout)
        {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fifo)
                .log_err();
        }
        true
    });

    let project = Project::test(RealFs::new(None, cx.executor()), [dir.path()], cx).await;
    cx.run_until_parked();
    let worktree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let (fifo_entry, tab_sizes) = cx.read(|cx| {
        let worktree = worktree.read(cx);
        (
            worktree
                .entry_for_path(rel_path(".zed/settings.json"))
                .map(|entry| entry.is_fifo),
            cx.global::<SettingsStore>()
                .local_settings(worktree.id())
                .map(|(path, content)| (path, content.all_languages.defaults.tab_size))
                .collect::<Vec<_>>(),
        )
    });
    drop(settings_loaded_tx);
    let settings_load_blocked = fifo_releaser.join().unwrap();

    assert_eq!(
        (fifo_entry, tab_sizes, settings_load_blocked),
        (
            Some(true),
            vec![(rel_path("b").into_arc(), NonZeroU32::new(2))],
            false,
        )
    );
}

#[gpui::test]
async fn test_project_tasks_and_debug_scenarios_require_trust(cx: &mut gpui::TestAppContext) {
    use project::trusted_worktrees::{self, DbTrustedPaths, PathTrust, TrustedWorktrees};

    init_test(cx);
    TaskStore::init(None);
    cx.update(|cx| trusted_worktrees::init(DbTrustedPaths::default(), cx));

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".zed": {
                "settings.json": r#"{ "tab_size": 8 }"#,
                "tasks.json": r#"[{ "label": "initial", "command": "echo initial", "hooks": ["create_worktree"] }]"#,
                "debug.json": r#"[{ "label": "debug", "adapter": "Debugpy", "request": "launch" }]"#,
            },
            "file.rs": ""
        }),
    )
    .await;

    let project = Project::test_with_worktree_trust(fs.clone(), [path!("/dir").as_ref()], cx).await;
    cx.run_until_parked();
    let worktree_store = project.read_with(cx, |project, _| project.worktree_store());
    let worktree_id = worktree_store.read_with(cx, |store, cx| {
        store.worktrees().next().unwrap().read(cx).id()
    });
    let inventory = project.read_with(cx, |project, cx| {
        project
            .task_store()
            .read(cx)
            .task_inventory()
            .unwrap()
            .clone()
    });
    let contexts = TaskContexts {
        active_worktree_context: Some((worktree_id, TaskContext::default())),
        ..Default::default()
    };
    let hooks = HashSet::from_iter([task::TaskHook::CreateWorktree]);

    assert!(inventory.read_with(cx, |inventory, _| {
        inventory
            .templates_with_hooks(&hooks, worktree_id)
            .is_empty()
    }));
    let (_, scenarios) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, Vec::new(), Vec::new(), false, cx)
        })
        .await;
    assert!(scenarios.is_empty());

    fs.save(
        path!("/dir/.zed/tasks.json").as_ref(),
        &r#"[{ "label": "updated", "command": "echo updated", "hooks": ["create_worktree"] }]"#
            .into(),
        Default::default(),
    )
    .await
    .unwrap();
    cx.run_until_parked();
    assert!(inventory.read_with(cx, |inventory, _| {
        inventory
            .templates_with_hooks(&hooks, worktree_id)
            .is_empty()
    }));

    let trusted_worktrees = cx.update(|cx| TrustedWorktrees::try_get_global(cx).unwrap());
    trusted_worktrees.update(cx, |store, cx| {
        store.trust(
            &worktree_store,
            HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
            cx,
        );
    });
    cx.run_until_parked();

    let templates = inventory.read_with(cx, |inventory, _| {
        inventory.templates_with_hooks(&hooks, worktree_id)
    });
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].1.label, "updated");
    assert_eq!(templates[0].1.command, "echo updated");
    let (_, scenarios) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, Vec::new(), Vec::new(), false, cx)
        })
        .await;
    assert_eq!(scenarios.len(), 1);
    assert_eq!(scenarios[0].1.label, "debug");
}

#[cfg(windows)]
#[gpui::test]
async fn test_debug_scenarios_load_with_differently_cased_db_trusted_path(
    cx: &mut gpui::TestAppContext,
) {
    use project::trusted_worktrees::{self, DbTrustedPaths, TrustedWorktrees};

    init_test(cx);
    TaskStore::init(None);

    let fs = FakeFs::new(cx.executor());
    fs.set_case_sensitive(false);
    fs.insert_tree(
        path!("/root/Project"),
        json!({
            ".zed": {
                "debug.json": r#"[{ "label": "debug", "adapter": "Debugpy", "request": "launch" }]"#,
            },
        }),
    )
    .await;
    let root = PathBuf::from(path!("/root"));
    let db_trusted_paths =
        DbTrustedPaths::from_iter([(None, HashSet::from_iter([root.join("project")]))]);
    cx.update(|cx| trusted_worktrees::init(db_trusted_paths, cx));
    let trusted_worktrees = cx.update(|cx| TrustedWorktrees::try_get_global(cx).unwrap());

    let no_paths: [&Path; 0] = [];
    let project = Project::test_with_worktree_trust(fs, no_paths, cx).await;
    let release_casing_resolution =
        trusted_worktrees.update(cx, |store, _| store.hold_next_casing_resolution());
    let create_worktree = project.update(cx, |project, cx| {
        project.find_or_create_worktree(root.join("Project"), true, cx)
    });
    // Let everything else run first: had the worktree started scanning, the scan would finish here.
    cx.run_until_parked();
    assert!(
        project.read_with(cx, |project, cx| project.worktrees(cx).next().is_none()),
        "the casing resolution should hold the worktree creation"
    );
    release_casing_resolution.send(()).unwrap();
    create_worktree.await.unwrap();
    cx.run_until_parked();

    let worktree_store = project.read_with(cx, |project, _| project.worktree_store());
    assert!(
        !trusted_worktrees.read_with(cx, |store, cx| store
            .has_restricted_worktrees(&worktree_store, cx)),
        "the worktree must never be restricted"
    );

    let worktree_id = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().unwrap().read(cx).id()
    });
    let inventory = project.read_with(cx, |project, cx| {
        project
            .task_store()
            .read(cx)
            .task_inventory()
            .unwrap()
            .clone()
    });
    let contexts = TaskContexts {
        active_worktree_context: Some((worktree_id, TaskContext::default())),
        ..Default::default()
    };
    let (_, scenarios) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, Vec::new(), Vec::new(), false, cx)
        })
        .await;
    assert_eq!(scenarios.len(), 1);
    assert_eq!(scenarios[0].1.label, "debug");
}

#[gpui::test]
async fn test_invalid_local_tasks_shows_toast_with_doc_link(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    TaskStore::init(None);

    // We need to start with a valid `.zed/tasks.json` file as otherwise the
    // event is emitted before we havd a chance to setup the event subscription.
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".zed": {
                "tasks.json": r#"[{ "label": "valid task", "command": "echo" }]"#,
            },
            "file.rs": ""
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let saw_toast = Rc::new(RefCell::new(false));

    // Update the `.zed/tasks.json` file with an invalid variable, so we can
    // later assert that the `Event::Toast` even is emitted.
    fs.save(
        path!("/dir/.zed/tasks.json").as_ref(),
        &r#"[{ "label": "test $ZED_FOO", "command": "echo" }]"#.into(),
        Default::default(),
    )
    .await
    .unwrap();

    project.update(cx, |_, cx| {
        let saw_toast = saw_toast.clone();

        cx.subscribe(&project, move |_, _, event: &Event, _| match event {
            Event::Toast {
                notification_id,
                message,
                link: Some(ToastLink { url, .. }),
            } => {
                assert!(notification_id.starts_with("local-tasks-"));
                assert!(message.contains("ZED_FOO"));
                assert_eq!(*url, "https://zed.dev/docs/tasks");
                *saw_toast.borrow_mut() = true;
            }
            _ => {}
        })
        .detach();
    });

    cx.run_until_parked();
    assert!(
        *saw_toast.borrow(),
        "Expected `Event::Toast` was never emitted"
    );
}

#[gpui::test]
async fn test_fallback_to_single_worktree_tasks(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    TaskStore::init(None);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".zed": {
                "tasks.json": r#"[{
                    "label": "test worktree root",
                    "command": "echo $ZED_WORKTREE_ROOT"
                }]"#,
            },
            "a": {
                "a.rs": "fn a() {\n    A\n}"
            },
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let _worktree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    cx.executor().run_until_parked();
    let worktree_id = cx.update(|cx| {
        project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        })
    });

    let active_non_worktree_item_tasks = cx
        .update(|cx| {
            get_all_tasks(
                &project,
                Arc::new(TaskContexts {
                    active_item_context: Some((Some(worktree_id), None, TaskContext::default())),
                    active_worktree_context: None,
                    other_worktree_contexts: Vec::new(),
                    lsp_task_sources: HashMap::default(),
                    latest_selection: None,
                }),
                cx,
            )
        })
        .await;
    assert!(
        active_non_worktree_item_tasks.is_empty(),
        "A task can not be resolved with context with no ZED_WORKTREE_ROOT data"
    );

    let active_worktree_tasks = cx
        .update(|cx| {
            get_all_tasks(
                &project,
                Arc::new(TaskContexts {
                    active_item_context: Some((Some(worktree_id), None, TaskContext::default())),
                    active_worktree_context: Some((worktree_id, {
                        let mut worktree_context = TaskContext::default();
                        worktree_context
                            .task_variables
                            .insert(task::VariableName::WorktreeRoot, "/dir".to_string());
                        worktree_context
                    })),
                    other_worktree_contexts: Vec::new(),
                    lsp_task_sources: HashMap::default(),
                    latest_selection: None,
                }),
                cx,
            )
        })
        .await;
    assert_eq!(
        active_worktree_tasks
            .into_iter()
            .map(|(source_kind, task)| {
                let resolved = task.resolved;
                (source_kind, resolved.command.unwrap())
            })
            .collect::<Vec<_>>(),
        vec![(
            TaskSourceKind::Worktree {
                id: worktree_id,
                directory_in_worktree: rel_path(".zed").into(),
                id_base: "local worktree tasks from directory \".zed\"".into(),
            },
            "echo /dir".to_string(),
        )]
    );
}

#[gpui::test]
async fn test_single_file_worktree_is_not_an_lsp_workspace_folder(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            "main.py": "",
            "pyproject.toml": ""
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/the-root/main.py").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    let mut fake_python_servers = language_registry.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            name: "ty",
            ..Default::default()
        },
    );
    language_registry.add(python_lang(fs));

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.py"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_python_servers.next().await.unwrap();
    cx.run_until_parked();

    assert_eq!(fake_server.server.workspace_folders(), BTreeSet::new());
}

#[gpui::test]
async fn test_moving_single_file_worktree_reopens_buffer_in_language_server(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "old": { "main.rs": "fn main() {}" },
            "new": {},
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir/old/main.rs").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/old/main.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let notifications = Arc::new(Mutex::new(Vec::new()));
    fake_server.handle_notification::<lsp::notification::DidOpenTextDocument, _>({
        let notifications = notifications.clone();
        move |params, _| {
            notifications
                .lock()
                .push(format!("open {}", params.text_document.uri.as_str()))
        }
    });
    fake_server.handle_notification::<lsp::notification::DidCloseTextDocument, _>({
        let notifications = notifications.clone();
        move |params, _| {
            notifications
                .lock()
                .push(format!("close {}", params.text_document.uri.as_str()))
        }
    });

    fs.rename(
        Path::new(path!("/dir/old/main.rs")),
        Path::new(path!("/dir/new/main.rs")),
        Default::default(),
    )
    .await
    .unwrap();
    cx.executor()
        .advance_clock(worktree::ROOT_PATH_CHECK_INTERVAL);
    cx.executor().run_until_parked();

    let uri = |path: &str| lsp::Uri::from_file_path(path).unwrap();
    assert_eq!(
        *notifications.lock(),
        vec![
            format!("close {}", uri(path!("/dir/old/main.rs")).as_str()),
            format!("open {}", uri(path!("/dir/new/main.rs")).as_str()),
        ],
    );
}

#[gpui::test]
async fn test_moving_directory_worktree_reopens_buffers_in_language_server(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "old": { "src": { "main.rs": "fn main() {}" } },
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir/old").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/old/src/main.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let notifications = Arc::new(Mutex::new(Vec::new()));
    fake_server.handle_notification::<lsp::notification::DidOpenTextDocument, _>({
        let notifications = notifications.clone();
        move |params, _| {
            notifications
                .lock()
                .push(format!("open {}", params.text_document.uri.as_str()))
        }
    });
    fake_server.handle_notification::<lsp::notification::DidCloseTextDocument, _>({
        let notifications = notifications.clone();
        move |params, _| {
            notifications
                .lock()
                .push(format!("close {}", params.text_document.uri.as_str()))
        }
    });

    fs.rename(
        Path::new(path!("/dir/old")),
        Path::new(path!("/dir/new")),
        Default::default(),
    )
    .await
    .unwrap();
    cx.executor()
        .advance_clock(worktree::ROOT_PATH_CHECK_INTERVAL);
    cx.executor().run_until_parked();

    let uri = |path: &str| lsp::Uri::from_file_path(path).unwrap();
    assert_eq!(
        *notifications.lock(),
        vec![
            format!("close {}", uri(path!("/dir/old/src/main.rs")).as_str()),
            format!("open {}", uri(path!("/dir/new/src/main.rs")).as_str()),
        ],
    );
}

#[gpui::test]
async fn test_running_multiple_instances_of_a_single_server_in_one_worktree(
    cx: &mut gpui::TestAppContext,
) {
    pub(crate) struct PyprojectTomlManifestProvider;

    impl ManifestProvider for PyprojectTomlManifestProvider {
        fn name(&self) -> ManifestName {
            SharedString::new_static("pyproject.toml").into()
        }

        fn search(
            &self,
            ManifestQuery {
                path,
                depth,
                delegate,
            }: ManifestQuery,
        ) -> Option<Arc<RelPath>> {
            const WORKSPACE_LOCKFILES: &[&str] =
                &["uv.lock", "poetry.lock", "pdm.lock", "Pipfile.lock"];

            let mut innermost_pyproject = None;
            let mut outermost_workspace_root = None;

            for path in path.ancestors().take(depth) {
                let pyproject_path = path.join(rel_path("pyproject.toml"));
                if delegate.exists(&pyproject_path, Some(false)) {
                    if innermost_pyproject.is_none() {
                        innermost_pyproject = Some(Arc::from(path));
                    }

                    let has_lockfile = WORKSPACE_LOCKFILES.iter().any(|lockfile| {
                        let lockfile_path = path.join(rel_path(lockfile));
                        delegate.exists(&lockfile_path, Some(false))
                    });
                    if has_lockfile {
                        outermost_workspace_root = Some(Arc::from(path));
                    }
                }
            }

            outermost_workspace_root.or(innermost_pyproject)
        }
    }

    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        path!("/the-root"),
        json!({
            ".zed": {
                "settings.json": r#"
                {
                    "languages": {
                        "Python": {
                            "language_servers": ["ty"]
                        }
                    }
                }"#
            },
            "project-a": {
                ".venv": {},
                "file.py": "",
                "pyproject.toml": ""
            },
            "project-b": {
                ".venv": {},
                "source_file.py":"",
                "another_file.py": "",
                "pyproject.toml": ""
            }
        }),
    )
    .await;
    cx.update(|cx| {
        ManifestProvidersStore::global(cx).register(Arc::new(PyprojectTomlManifestProvider))
    });

    let project = Project::test(fs.clone(), [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    let _fake_python_server = language_registry.register_fake_lsp(
        "Python",
        FakeLspAdapter {
            name: "ty",
            capabilities: Default::default(),
            ..Default::default()
        },
    );

    language_registry.add(python_lang(fs.clone()));
    let (first_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/project-a/file.py"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    let servers = project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |this, cx| {
            first_buffer.update(cx, |buffer, cx| {
                this.running_language_servers_for_local_buffer(buffer, cx)
                    .map(|(adapter, server)| (adapter.clone(), server.clone()))
                    .collect::<Vec<_>>()
            })
        })
    });
    cx.executor().run_until_parked();
    assert_eq!(servers.len(), 1);
    let (adapter, server) = servers.into_iter().next().unwrap();
    assert_eq!(adapter.name(), LanguageServerName::new_static("ty"));
    assert_eq!(server.server_id(), LanguageServerId(0));
    // `workspace_folders` are set to the rooting point.
    assert_eq!(
        server.workspace_folders(),
        BTreeSet::from_iter(
            [Uri::from_file_path(path!("/the-root/project-a")).unwrap()].into_iter()
        )
    );

    let (second_project_buffer, _other_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/project-b/source_file.py"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    let servers = project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |this, cx| {
            second_project_buffer.update(cx, |buffer, cx| {
                this.running_language_servers_for_local_buffer(buffer, cx)
                    .map(|(adapter, server)| (adapter.clone(), server.clone()))
                    .collect::<Vec<_>>()
            })
        })
    });
    cx.executor().run_until_parked();
    assert_eq!(servers.len(), 1);
    let (adapter, server) = servers.into_iter().next().unwrap();
    assert_eq!(adapter.name(), LanguageServerName::new_static("ty"));
    // We're not using venvs at all here, so both folders should fall under the same root.
    assert_eq!(server.server_id(), LanguageServerId(0));
    // Now, let's select a different toolchain for one of subprojects.

    let Toolchains {
        toolchains: available_toolchains_for_b,
        root_path,
        ..
    } = project
        .update(cx, |this, cx| {
            let worktree_id = this.worktrees(cx).next().unwrap().read(cx).id();
            this.available_toolchains(
                ProjectPath {
                    worktree_id,
                    path: rel_path("project-b/source_file.py").into(),
                },
                LanguageName::new_static("Python"),
                cx,
            )
        })
        .await
        .expect("A toolchain to be discovered");
    assert_eq!(root_path.as_ref(), rel_path("project-b"));
    assert_eq!(available_toolchains_for_b.toolchains().len(), 1);
    let currently_active_toolchain = project
        .update(cx, |this, cx| {
            let worktree_id = this.worktrees(cx).next().unwrap().read(cx).id();
            this.active_toolchain(
                ProjectPath {
                    worktree_id,
                    path: rel_path("project-b/source_file.py").into(),
                },
                LanguageName::new_static("Python"),
                cx,
            )
        })
        .await;

    assert!(currently_active_toolchain.is_none());
    project
        .update(cx, |this, cx| {
            let worktree_id = this.worktrees(cx).next().unwrap().read(cx).id();
            this.activate_toolchain(
                ProjectPath {
                    worktree_id,
                    path: root_path,
                },
                available_toolchains_for_b
                    .toolchains
                    .into_iter()
                    .next()
                    .unwrap(),
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let servers = project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |this, cx| {
            second_project_buffer.update(cx, |buffer, cx| {
                this.running_language_servers_for_local_buffer(buffer, cx)
                    .map(|(adapter, server)| (adapter.clone(), server.clone()))
                    .collect::<Vec<_>>()
            })
        })
    });
    cx.executor().run_until_parked();
    assert_eq!(servers.len(), 1);
    let (adapter, server) = servers.into_iter().next().unwrap();
    assert_eq!(adapter.name(), LanguageServerName::new_static("ty"));
    // There's a new language server in town.
    assert_eq!(server.server_id(), LanguageServerId(1));
}

#[gpui::test]
async fn test_save_as_notifies_language_servers_of_the_document_at_its_new_path(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "", "b.rs": "" }))
        .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
                    lsp::TextDocumentSyncOptions {
                        save: Some(lsp::TextDocumentSyncSaveOptions::Supported(true)),
                        ..lsp::TextDocumentSyncOptions::default()
                    },
                )),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (_running_buffer, _running_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/b.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let notifications = Arc::new(Mutex::new(Vec::new()));
    let file_name = |uri: &lsp::Uri| {
        uri.to_file_path()
            .ok()
            .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
            .unwrap_or_else(|| uri.to_string())
    };
    fake_server.handle_notification::<lsp::notification::DidOpenTextDocument, _>({
        let notifications = notifications.clone();
        move |params, _| {
            notifications
                .lock()
                .push(format!("open {}", file_name(&params.text_document.uri)))
        }
    });
    fake_server.handle_notification::<lsp::notification::DidSaveTextDocument, _>({
        let notifications = notifications.clone();
        move |params, _| {
            notifications
                .lock()
                .push(format!("save {}", file_name(&params.text_document.uri)))
        }
    });
    fake_server.handle_notification::<lsp::notification::DidCloseTextDocument, _>({
        let notifications = notifications.clone();
        move |params, _| {
            notifications
                .lock()
                .push(format!("close {}", file_name(&params.text_document.uri)))
        }
    });

    let worktree_id = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().unwrap().read(cx).id()
    });
    let save_as = async |buffer: &Entity<Buffer>, path: &str, cx: &mut gpui::TestAppContext| {
        project
            .update(cx, |project, cx| {
                project.save_buffer_as(
                    buffer.clone(),
                    ProjectPath {
                        worktree_id,
                        path: rel_path(path).into(),
                    },
                    cx,
                )
            })
            .await
            .unwrap();
        cx.executor().run_until_parked();
        std::mem::take(&mut *notifications.lock())
    };

    // An untitled buffer only becomes a document of the server by being saved, so the server
    // must learn about the document before its save.
    let untitled_buffer = project.update(cx, |project, cx| {
        project.create_local_buffer("fn main() {}", Some(rust_lang()), true, cx)
    });
    let _untitled_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&untitled_buffer, cx)
    });
    cx.executor().run_until_parked();
    assert_eq!(
        save_as(&untitled_buffer, "new.rs", cx).await,
        vec!["open new.rs".to_string(), "save new.rs".to_string()],
    );

    let (renamed_buffer, _renamed_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    notifications.lock().clear();
    assert_eq!(
        save_as(&renamed_buffer, "renamed.rs", cx).await,
        vec![
            "close a.rs".to_string(),
            "open renamed.rs".to_string(),
            "save renamed.rs".to_string(),
        ],
    );
}

#[gpui::test]
async fn test_managing_language_servers(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "test.rs": "const A: i32 = 1;",
            "test2.rs": "",
            "later.rs": "fn later() {}",
            "Cargo.toml": "a = 1",
            "package.json": "{\"a\": 1}",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    let mut fake_rust_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-rust-language-server",
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![".".to_string(), "::".to_string()]),
                    ..Default::default()
                }),
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
                    lsp::TextDocumentSyncOptions {
                        save: Some(lsp::TextDocumentSyncSaveOptions::Supported(true)),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let mut fake_json_servers = language_registry.register_fake_lsp(
        "JSON",
        FakeLspAdapter {
            name: "the-json-language-server",
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![":".to_string()]),
                    ..Default::default()
                }),
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
                    lsp::TextDocumentSyncOptions {
                        save: Some(lsp::TextDocumentSyncSaveOptions::Supported(true)),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (initialize_sender, initialize_receiver) = async_channel::unbounded();
    let mut replacement_rust_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "replacement-rust-server",
            opt_in_languages: HashSet::from_iter([LanguageName::new_static("Rust")]),
            initializer: Some(Box::new(move |server| {
                let initialize_sender = initialize_sender.clone();
                server.set_request_handler::<lsp::request::Initialize, _, _>(move |params, _| {
                    initialize_sender.try_send(params).unwrap();
                    future::ready(Ok(lsp::InitializeResult {
                        capabilities: lsp::LanguageServer::full_capabilities(),
                        server_info: None,
                    }))
                });
            })),
            ..FakeLspAdapter::default()
        },
    );

    // Open a buffer without an associated language server.
    let (toml_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/Cargo.toml"), cx)
        })
        .await
        .unwrap();

    // Open a buffer with an associated language server before the language for it has been loaded.
    let (rust_buffer, _handle2) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/test.rs"), cx)
        })
        .await
        .unwrap();
    rust_buffer.update(cx, |buffer, _| {
        assert_eq!(buffer.language().map(|l| l.name()), None);
    });

    // Now we add the languages to the project, and ensure they get assigned to all
    // the relevant open buffers.
    language_registry.add(json_lang());
    language_registry.add(rust_lang());
    cx.executor().run_until_parked();
    rust_buffer.update(cx, |buffer, _| {
        assert_eq!(buffer.language().map(|l| l.name()), Some("Rust".into()));
    });

    // A server is started up, and it is notified about Rust files.
    let mut fake_rust_server = fake_rust_servers.next().await.unwrap();
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentItem {
            uri: lsp::Uri::from_file_path(path!("/dir/test.rs")).unwrap(),
            version: 0,
            text: "const A: i32 = 1;".to_string(),
            language_id: "rust".to_string(),
        }
    );

    // The buffer is configured based on the language server's capabilities.
    rust_buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .completion_triggers()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            &[".".to_string(), "::".to_string()]
        );
    });
    toml_buffer.update(cx, |buffer, _| {
        assert!(buffer.completion_triggers().is_empty());
    });

    // Edit a buffer. The changes are reported to the language server.
    rust_buffer.update(cx, |buffer, cx| buffer.edit([(16..16, "2")], None, cx));
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidChangeTextDocument>()
            .await
            .text_document,
        lsp::VersionedTextDocumentIdentifier::new(
            lsp::Uri::from_file_path(path!("/dir/test.rs")).unwrap(),
            1
        )
    );

    // Open a third buffer with a different associated language server.
    let (json_buffer, _json_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/package.json"), cx)
        })
        .await
        .unwrap();

    // A json language server is started up and is only notified about the json buffer.
    let mut fake_json_server = fake_json_servers.next().await.unwrap();
    assert_eq!(
        fake_json_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentItem {
            uri: lsp::Uri::from_file_path(path!("/dir/package.json")).unwrap(),
            version: 0,
            text: "{\"a\": 1}".to_string(),
            language_id: "json".to_string(),
        }
    );

    // This buffer is configured based on the second language server's
    // capabilities.
    json_buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .completion_triggers()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            &[":".to_string()]
        );
    });

    // When opening another buffer whose language server is already running,
    // it is also configured based on the existing language server's capabilities.
    let (rust_buffer2, _handle4) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/test2.rs"), cx)
        })
        .await
        .unwrap();
    rust_buffer2.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .completion_triggers()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            &[".".to_string(), "::".to_string()]
        );
    });

    // Changes are reported only to servers matching the buffer's language.
    toml_buffer.update(cx, |buffer, cx| buffer.edit([(5..5, "23")], None, cx));
    rust_buffer2.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "let x = 1;")], None, cx)
    });
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidChangeTextDocument>()
            .await
            .text_document,
        lsp::VersionedTextDocumentIdentifier::new(
            lsp::Uri::from_file_path(path!("/dir/test2.rs")).unwrap(),
            1
        )
    );

    // Static save capabilities only cover the documents a server was opened with, so saving
    // the TOML buffer notifies no server: the next save notifications are for their own buffers.
    for buffer in [toml_buffer, rust_buffer2.clone(), json_buffer.clone()] {
        project
            .update(cx, |project, cx| project.save_buffer(buffer, cx))
            .await
            .unwrap();
    }
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidSaveTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentIdentifier::new(lsp::Uri::from_file_path(path!("/dir/test2.rs")).unwrap())
    );
    assert_eq!(
        fake_json_server
            .receive_notification::<lsp::notification::DidSaveTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentIdentifier::new(
            lsp::Uri::from_file_path(path!("/dir/package.json")).unwrap()
        )
    );

    // Renames are reported only to servers matching the buffer's language.
    fs.rename(
        Path::new(path!("/dir/test2.rs")),
        Path::new(path!("/dir/test3.rs")),
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidCloseTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentIdentifier::new(lsp::Uri::from_file_path(path!("/dir/test2.rs")).unwrap()),
    );
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentItem {
            uri: lsp::Uri::from_file_path(path!("/dir/test3.rs")).unwrap(),
            version: 0,
            text: rust_buffer2.update(cx, |buffer, _| buffer.text()),
            language_id: "rust".to_string(),
        },
    );

    rust_buffer2.update(cx, |buffer, cx| {
        buffer.update_diagnostics(
            LanguageServerId(0),
            DiagnosticSet::from_sorted_entries(
                vec![DiagnosticEntry::new(
                    Anchor::min_max_range_for_buffer(buffer.remote_id()),
                    Default::default(),
                )],
                &buffer.snapshot(),
            ),
            cx,
        );
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, usize>(0..buffer.len(), false)
                .count(),
            1
        );
    });

    // When the rename changes the extension of the file, the buffer gets closed on the old
    // language server and gets opened on the new one.
    fs.rename(
        Path::new(path!("/dir/test3.rs")),
        Path::new(path!("/dir/test3.json")),
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidCloseTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentIdentifier::new(lsp::Uri::from_file_path(path!("/dir/test3.rs")).unwrap()),
    );
    assert_eq!(
        fake_json_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentItem {
            uri: lsp::Uri::from_file_path(path!("/dir/test3.json")).unwrap(),
            version: 0,
            text: rust_buffer2.update(cx, |buffer, _| buffer.text()),
            language_id: "json".to_string(),
        },
    );

    // We clear the diagnostics, since the language has changed.
    rust_buffer2.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, usize>(0..buffer.len(), false)
                .count(),
            0
        );
    });

    // The renamed file's version resets after changing language server.
    rust_buffer2.update(cx, |buffer, cx| buffer.edit([(0..0, "// ")], None, cx));
    assert_eq!(
        fake_json_server
            .receive_notification::<lsp::notification::DidChangeTextDocument>()
            .await
            .text_document,
        lsp::VersionedTextDocumentIdentifier::new(
            lsp::Uri::from_file_path(path!("/dir/test3.json")).unwrap(),
            1
        )
    );

    // Restart language servers
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(
            vec![rust_buffer.clone(), json_buffer.clone()],
            HashSet::default(),
            cx,
        );
    });

    let mut rust_shutdown_requests = fake_rust_server
        .set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| future::ready(Ok(())));
    let mut json_shutdown_requests = fake_json_server
        .set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| future::ready(Ok(())));
    futures::join!(rust_shutdown_requests.next(), json_shutdown_requests.next());

    let mut fake_rust_server = fake_rust_servers.next().await.unwrap();
    let mut fake_json_server = fake_json_servers.next().await.unwrap();

    // Ensure rust document is reopened in new rust language server
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentItem {
            uri: lsp::Uri::from_file_path(path!("/dir/test.rs")).unwrap(),
            version: 0,
            text: rust_buffer.update(cx, |buffer, _| buffer.text()),
            language_id: "rust".to_string(),
        }
    );

    // Ensure json documents are reopened in new json language server
    assert_set_eq!(
        [
            fake_json_server
                .receive_notification::<lsp::notification::DidOpenTextDocument>()
                .await
                .text_document,
            fake_json_server
                .receive_notification::<lsp::notification::DidOpenTextDocument>()
                .await
                .text_document,
        ],
        [
            lsp::TextDocumentItem {
                uri: lsp::Uri::from_file_path(path!("/dir/package.json")).unwrap(),
                version: 0,
                text: json_buffer.update(cx, |buffer, _| buffer.text()),
                language_id: "json".to_string(),
            },
            lsp::TextDocumentItem {
                uri: lsp::Uri::from_file_path(path!("/dir/test3.json")).unwrap(),
                version: 0,
                text: rust_buffer2.update(cx, |buffer, _| buffer.text()),
                language_id: "json".to_string(),
            }
        ]
    );

    // Close notifications are reported only to servers matching the buffer's language.
    cx.update(|_| drop(_json_handle));
    let close_message = lsp::DidCloseTextDocumentParams {
        text_document: lsp::TextDocumentIdentifier::new(
            lsp::Uri::from_file_path(path!("/dir/package.json")).unwrap(),
        ),
    };
    assert_eq!(
        fake_json_server
            .receive_notification::<lsp::notification::DidCloseTextDocument>()
            .await,
        close_message,
    );

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store.update(cx, |lsp_store, cx| lsp_store.stop_all_language_servers(cx));
    cx.run_until_parked();
    lsp_store.read_with(cx, |store, _| {
        assert_eq!(store.language_server_statuses().count(), 0)
    });

    cx.update_global::<SettingsStore, _>(|store, cx| {
        store
            .set_user_settings(
                r#"{"semantic_tokens":"combined","languages":{"Rust":{"language_servers":["replacement-rust-server"]}}}"#,
                cx,
            )
            .unwrap();
    });
    cx.run_until_parked();
    lsp_store.read_with(cx, |store, _| {
        assert_eq!(store.language_server_statuses().count(), 0)
    });
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(
            vec![rust_buffer.clone()],
            HashSet::default(),
            cx,
        );
    });
    cx.run_until_parked();
    lsp_store.read_with(cx, |store, _| {
        assert_eq!(store.language_server_statuses().count(), 1)
    });
    let mut replacement_rust_server = replacement_rust_servers.next().await.unwrap();
    assert_eq!(
        initialize_receiver
            .try_recv()
            .unwrap()
            .initialization_options,
        None
    );

    let _json_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&json_buffer, cx)
    });
    for (path, text) in [
        (path!("/dir/test.rs"), "const A: i32 = 12;"),
        (path!("/dir/later.rs"), "fn later() {}"),
    ] {
        let _registration = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            replacement_rust_server
                .receive_notification::<lsp::notification::DidOpenTextDocument>()
                .await
                .text_document,
            lsp::TextDocumentItem {
                uri: lsp::Uri::from_file_path(path).unwrap(),
                version: 0,
                text: text.to_owned(),
                language_id: "rust".to_owned(),
            }
        );
    }
    let mut server_id = replacement_rust_server.server.server_id();
    for semantic_tokens in ["combined", "full"] {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    &json!({
                        "semantic_tokens": semantic_tokens,
                        "languages": { "Rust": { "language_servers": ["replacement-rust-server"] } },
                        "lsp": { "replacement-rust-server": { "initialization_options": { "check": true } } }
                    })
                    .to_string(),
                    cx,
                )
                .unwrap();
        });
        cx.run_until_parked();
        lsp_store.read_with(cx, |store, _| {
            assert_eq!(store.language_server_statuses().count(), 1);
        });
        let server = replacement_rust_servers
            .next()
            .now_or_never()
            .flatten()
            .expect("resumed server was not restarted after changing settings");
        assert_ne!(server.server.server_id(), server_id);
        server_id = server.server.server_id();
        let params = initialize_receiver.try_recv().unwrap();
        assert_eq!(
            params.initialization_options,
            Some(json!({ "check": true }))
        );
        assert_eq!(
            params
                .capabilities
                .text_document
                .unwrap()
                .semantic_tokens
                .unwrap()
                .augments_syntax_tokens,
            Some(semantic_tokens == "combined")
        );
    }
    for servers in [
        &mut fake_rust_servers,
        &mut fake_json_servers,
        &mut replacement_rust_servers,
    ] {
        assert_eq!(
            servers
                .next()
                .now_or_never()
                .flatten()
                .map(|server| server.server.name()),
            None,
        );
    }
}

#[gpui::test]
async fn test_late_lsp_adapter_registration(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "test.rs": "const A: i32 = 1;",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    // Add the language first so the buffer gets assigned a language.
    language_registry.add(rust_lang());
    cx.executor().run_until_parked();

    // Open a buffer — it gets assigned the Rust language but there is no LSP adapter yet.
    let (rust_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/test.rs"), cx)
        })
        .await
        .unwrap();

    rust_buffer.update(cx, |buffer, _| {
        assert_eq!(buffer.language().map(|l| l.name()), Some("Rust".into()));
    });

    // Now register the LSP adapter late (simulating an extension loading after startup).
    let mut fake_rust_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-rust-language-server",
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![".".to_string(), "::".to_string()]),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    cx.executor().run_until_parked();

    // The language server should start and receive a DidOpenTextDocument notification
    // for the already-open buffer.
    let mut fake_rust_server = fake_rust_servers.next().await.unwrap();
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentItem {
            uri: lsp::Uri::from_file_path(path!("/dir/test.rs")).unwrap(),
            version: 0,
            text: "const A: i32 = 1;".to_string(),
            language_id: "rust".to_string(),
        }
    );

    // The buffer should be configured with the language server's capabilities.
    rust_buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .completion_triggers()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            &[".".to_string(), "::".to_string()]
        );
    });
}

#[gpui::test]
async fn test_language_servers_disabled_by_default(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    async fn running_language_servers(
        settings_json_contents: serde_json::Value,
        cx: &mut gpui::TestAppContext,
    ) -> Vec<LanguageServerName> {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/the-root"),
            json!({
                ".zed": {
                    "settings.json": settings_json_contents.to_string(),
                },
                "main.rs": "",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/the-root").as_ref()], cx).await;
        let language_registry = project.read_with(cx, |project, _| project.languages().clone());
        language_registry.add(rust_lang());

        let _default_server = language_registry.register_fake_lsp(
            "Rust",
            FakeLspAdapter {
                name: "default-server",
                ..Default::default()
            },
        );
        let _opt_in_server = language_registry.register_fake_lsp(
            "Rust",
            FakeLspAdapter {
                name: "opt-in-server",
                opt_in_languages: HashSet::from_iter([LanguageName::new_static("Rust")]),
                ..Default::default()
            },
        );
        cx.run_until_parked();

        let (buffer, _handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        project.update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                buffer.update(cx, |buffer, cx| {
                    lsp_store
                        .running_language_servers_for_local_buffer(buffer, cx)
                        .map(|(adapter, _)| adapter.name())
                        .sorted()
                        .collect()
                })
            })
        })
    }

    assert_eq!(
        running_language_servers(json!({}), cx).await,
        vec![LanguageServerName::new_static("default-server")],
        "servers disabled by default must not be started without explicit configuration"
    );
    assert_eq!(
        running_language_servers(
            json!({ "languages": { "Rust": { "language_servers": ["!default-server", "..."] } } }),
            cx
        )
        .await,
        Vec::<LanguageServerName>::new(),
        "the `...` wildcard must not include servers disabled by default"
    );
    assert_eq!(
        running_language_servers(
            json!({ "languages": { "Rust": { "language_servers": ["opt-in-server", "..."] } } }),
            cx
        )
        .await,
        vec![
            LanguageServerName::new_static("default-server"),
            LanguageServerName::new_static("opt-in-server"),
        ],
        "servers disabled by default must start when listed explicitly"
    );
}

#[gpui::test]
async fn test_language_server_relative_path(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let settings_json_contents = json!({
        "languages": {
            "Rust": {
                "language_servers": ["my_fake_lsp", "lsp_on_path"]
            }
        },
        "lsp": {
            "my_fake_lsp": {
                "binary": {
                    // file exists, so this is treated as a relative path
                    "path": path!(".relative_path/to/my_fake_lsp_binary.exe").to_string(),
                }
            },
            "lsp_on_path": {
                "binary": {
                    // file doesn't exist, so it will fall back on PATH env var
                    "path": path!("lsp_on_path.exe").to_string(),
                }
            }
        },
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            ".zed": {
                "settings.json": settings_json_contents.to_string(),
            },
            ".relative_path": {
                "to": {
                    "my_fake_lsp.exe": "",
                },
            },
            "src": {
                "main.rs": "",
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let mut my_fake_lsp = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "my_fake_lsp",
            ..Default::default()
        },
    );
    let mut lsp_on_path = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "lsp_on_path",
            ..Default::default()
        },
    );

    cx.run_until_parked();

    // Start the language server by opening a buffer with a compatible file extension.
    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/src/main.rs"), cx)
        })
        .await
        .unwrap();

    let lsp_path = my_fake_lsp.next().await.unwrap().binary.path;
    assert_eq!(
        lsp_path.to_string_lossy(),
        path!("/the-root/.relative_path/to/my_fake_lsp_binary.exe"),
    );

    let lsp_path = lsp_on_path.next().await.unwrap().binary.path;
    assert_eq!(lsp_path.to_string_lossy(), path!("lsp_on_path.exe"));
}

#[gpui::test]
async fn test_language_server_tilde_path(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let settings_json_contents = json!({
        "languages": {
            "Rust": {
                "language_servers": ["tilde_lsp"]
            }
        },
        "lsp": {
            "tilde_lsp": {
                "binary": {
                    "path": "~/.local/bin/rust-analyzer",
                }
            }
        },
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            ".zed": {
                "settings.json": settings_json_contents.to_string(),
            },
            "src": {
                "main.rs": "fn main() {}",
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let mut tilde_lsp = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "tilde_lsp",
            ..Default::default()
        },
    );
    cx.run_until_parked();

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/src/main.rs"), cx)
        })
        .await
        .unwrap();

    let lsp_path = tilde_lsp.next().await.unwrap().binary.path;
    let expected_path = paths::home_dir().join(".local/bin/rust-analyzer");
    assert_eq!(
        lsp_path, expected_path,
        "Tilde path should expand to home directory"
    );
}

#[gpui::test]
async fn test_rescan_fs_change_is_reported_to_language_servers_as_changed(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            "Cargo.lock": "",
            "src": {
                "a.rs": "",
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/the-root").as_ref()], cx).await;
    let (language_registry, _lsp_store) = project.read_with(cx, |project, _| {
        (project.languages().clone(), project.lsp_store())
    });
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-language-server",
            ..Default::default()
        },
    );

    cx.executor().run_until_parked();

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/src/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let file_changes = Arc::new(Mutex::new(Vec::new()));
    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: Default::default(),
                    method: "workspace/didChangeWatchedFiles".to_string(),
                    register_options: serde_json::to_value(
                        lsp::DidChangeWatchedFilesRegistrationOptions {
                            watchers: vec![lsp::FileSystemWatcher {
                                glob_pattern: lsp::GlobPattern::String(
                                    path!("/the-root/Cargo.lock").to_string(),
                                ),
                                kind: None,
                            }],
                        },
                    )
                    .ok(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    fake_server.handle_notification::<lsp::notification::DidChangeWatchedFiles, _>({
        let file_changes = file_changes.clone();
        move |params, _| {
            let mut file_changes = file_changes.lock();
            file_changes.extend(params.changes);
        }
    });

    cx.executor().run_until_parked();
    assert_eq!(mem::take(&mut *file_changes.lock()), &[]);

    fs.emit_fs_event(path!("/the-root/Cargo.lock"), Some(PathEventKind::Rescan));
    cx.executor().run_until_parked();

    assert_eq!(
        &*file_changes.lock(),
        &[lsp::FileEvent {
            uri: lsp::Uri::from_file_path(path!("/the-root/Cargo.lock")).unwrap(),
            typ: lsp::FileChangeType::CHANGED,
        }]
    );
}

#[gpui::test]
async fn test_reporting_fs_changes_to_language_servers(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            ".gitignore": "target\n",
            "Cargo.lock": "",
            "src": {
                "a.rs": "",
                "b.rs": "",
            },
            "target": {
                "x": {
                    "out": {
                        "x.rs": ""
                    }
                },
                "y": {
                    "out": {
                        "y.rs": "",
                    }
                },
                "z": {
                    "out": {
                        "z.rs": ""
                    }
                }
            }
        }),
    )
    .await;
    fs.insert_tree(
        path!("/the-registry"),
        json!({
            "dep1": {
                "src": {
                    "dep1.rs": "",
                }
            },
            "dep2": {
                "src": {
                    "dep2.rs": "",
                }
            },
        }),
    )
    .await;
    fs.insert_tree(
        path!("/the/stdlib"),
        json!({
            "LICENSE": "",
            "src": {
                "string.rs": "",
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/the-root").as_ref()], cx).await;
    let (language_registry, lsp_store) = project.read_with(cx, |project, _| {
        (project.languages().clone(), project.lsp_store())
    });
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-language-server",
            ..Default::default()
        },
    );

    cx.executor().run_until_parked();

    // Start the language server by opening a buffer with a compatible file extension.
    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/src/a.rs"), cx)
        })
        .await
        .unwrap();

    // Initially, we don't load ignored files because the language server has not explicitly asked us to watch them.
    project.update(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap();
        assert_eq!(
            worktree
                .read(cx)
                .snapshot()
                .entries(true, 0)
                .map(|entry| (entry.path.as_unix_str(), entry.is_ignored))
                .collect::<Vec<_>>(),
            &[
                ("", false),
                (".gitignore", false),
                ("Cargo.lock", false),
                ("src", false),
                ("src/a.rs", false),
                ("src/b.rs", false),
                ("target", true),
            ]
        );
    });

    let prev_read_dir_count = fs.read_dir_call_count();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();
    let server_id = lsp_store.read_with(cx, |lsp_store, _| {
        let (id, _) = lsp_store.language_server_statuses().next().unwrap();
        id
    });

    // Simulate jumping to a definition in a dependency outside of the worktree.
    let _out_of_worktree_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                lsp::Uri::from_file_path(path!("/the-registry/dep1/src/dep1.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();

    // Keep track of the FS events reported to the language server.
    let file_changes = Arc::new(Mutex::new(Vec::new()));
    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: Default::default(),
                    method: "workspace/didChangeWatchedFiles".to_string(),
                    register_options: serde_json::to_value(
                        lsp::DidChangeWatchedFilesRegistrationOptions {
                            watchers: vec![
                                lsp::FileSystemWatcher {
                                    glob_pattern: lsp::GlobPattern::String(
                                        path!("/the-root/Cargo.toml").to_string(),
                                    ),
                                    kind: None,
                                },
                                lsp::FileSystemWatcher {
                                    glob_pattern: lsp::GlobPattern::String(
                                        path!("/the-root/src/*.{rs,c}").to_string(),
                                    ),
                                    kind: None,
                                },
                                lsp::FileSystemWatcher {
                                    glob_pattern: lsp::GlobPattern::String(
                                        path!("/the-root/target/y/**/*.rs").to_string(),
                                    ),
                                    kind: None,
                                },
                                lsp::FileSystemWatcher {
                                    glob_pattern: lsp::GlobPattern::String(
                                        path!("/the/stdlib/src/**/*.rs").to_string(),
                                    ),
                                    kind: None,
                                },
                                lsp::FileSystemWatcher {
                                    glob_pattern: lsp::GlobPattern::String(
                                        path!("**/Cargo.lock").to_string(),
                                    ),
                                    kind: None,
                                },
                            ],
                        },
                    )
                    .ok(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    fake_server.handle_notification::<lsp::notification::DidChangeWatchedFiles, _>({
        let file_changes = file_changes.clone();
        move |params, _| {
            let mut file_changes = file_changes.lock();
            file_changes.extend(params.changes);
            file_changes.sort_by(|a, b| a.uri.cmp(&b.uri));
        }
    });

    cx.executor().run_until_parked();
    assert_eq!(mem::take(&mut *file_changes.lock()), &[]);
    assert_eq!(fs.read_dir_call_count() - prev_read_dir_count, 4);

    let mut new_watched_paths = fs.watched_paths();
    new_watched_paths.retain(|path| {
        !path.starts_with(config_dir()) && !path.starts_with(global_gitignore_path().unwrap())
    });
    assert_eq!(
        &new_watched_paths,
        &[
            Path::new(path!("/the-root")),
            Path::new(path!("/the-registry/dep1/src/dep1.rs")),
            Path::new(path!("/the/stdlib/src"))
        ]
    );

    // Now the language server has asked us to watch an ignored directory path,
    // so we recursively load it.
    project.update(cx, |project, cx| {
        let worktree = project.visible_worktrees(cx).next().unwrap();
        assert_eq!(
            worktree
                .read(cx)
                .snapshot()
                .entries(true, 0)
                .map(|entry| (entry.path.as_unix_str(), entry.is_ignored))
                .collect::<Vec<_>>(),
            &[
                ("", false),
                (".gitignore", false),
                ("Cargo.lock", false),
                ("src", false),
                ("src/a.rs", false),
                ("src/b.rs", false),
                ("target", true),
                ("target/x", true),
                ("target/y", true),
                ("target/y/out", true),
                ("target/y/out/y.rs", true),
                ("target/z", true),
            ]
        );
    });

    // Perform some file system mutations, two of which match the watched patterns,
    // and one of which does not.
    fs.create_file(path!("/the-root/src/c.rs").as_ref(), Default::default())
        .await
        .unwrap();
    fs.create_file(path!("/the-root/src/d.txt").as_ref(), Default::default())
        .await
        .unwrap();
    fs.remove_file(path!("/the-root/src/b.rs").as_ref(), Default::default())
        .await
        .unwrap();
    fs.create_file(
        path!("/the-root/target/x/out/x2.rs").as_ref(),
        Default::default(),
    )
    .await
    .unwrap();
    fs.create_file(
        path!("/the-root/target/y/out/y2.rs").as_ref(),
        Default::default(),
    )
    .await
    .unwrap();
    fs.save(
        path!("/the-root/Cargo.lock").as_ref(),
        &"".into(),
        Default::default(),
    )
    .await
    .unwrap();
    fs.save(
        path!("/the-stdlib/LICENSE").as_ref(),
        &"".into(),
        Default::default(),
    )
    .await
    .unwrap();
    fs.save(
        path!("/the/stdlib/src/string.rs").as_ref(),
        &"".into(),
        Default::default(),
    )
    .await
    .unwrap();

    // The language server receives events for the FS mutations that match its watch patterns.
    cx.executor().run_until_parked();
    assert_eq!(
        &*file_changes.lock(),
        &[
            lsp::FileEvent {
                uri: lsp::Uri::from_file_path(path!("/the-root/Cargo.lock")).unwrap(),
                typ: lsp::FileChangeType::CHANGED,
            },
            lsp::FileEvent {
                uri: lsp::Uri::from_file_path(path!("/the-root/src/b.rs")).unwrap(),
                typ: lsp::FileChangeType::DELETED,
            },
            lsp::FileEvent {
                uri: lsp::Uri::from_file_path(path!("/the-root/src/c.rs")).unwrap(),
                typ: lsp::FileChangeType::CREATED,
            },
            lsp::FileEvent {
                uri: lsp::Uri::from_file_path(path!("/the-root/target/y/out/y2.rs")).unwrap(),
                typ: lsp::FileChangeType::CREATED,
            },
            lsp::FileEvent {
                uri: lsp::Uri::from_file_path(path!("/the/stdlib/src/string.rs")).unwrap(),
                typ: lsp::FileChangeType::CHANGED,
            },
        ]
    );
}

#[gpui::test]
async fn test_single_file_worktrees_diagnostics(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": "let a = 1;",
            "b.rs": "let b = 2;"
        }),
    )
    .await;

    let project = Project::test(
        fs,
        [path!("/dir/a.rs").as_ref(), path!("/dir/b.rs").as_ref()],
        cx,
    )
    .await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    let buffer_a = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let buffer_b = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/b.rs"), cx)
        })
        .await
        .unwrap();

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostics(
                LanguageServerId(0),
                lsp::PublishDiagnosticsParams {
                    uri: Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 4), lsp::Position::new(0, 5)),
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from("error 1"),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
        lsp_store
            .update_diagnostics(
                LanguageServerId(0),
                lsp::PublishDiagnosticsParams {
                    uri: Uri::from_file_path(path!("/dir/b.rs")).unwrap(),
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 4), lsp::Position::new(0, 5)),
                        severity: Some(DiagnosticSeverity::WARNING),
                        message: lsp::DiagnosticMessage::from("error 2"),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
    });

    buffer_a.update(cx, |buffer, _| {
        let chunks = chunks_with_diagnostics(buffer, 0..buffer.len());
        assert_eq!(
            chunks
                .iter()
                .map(|(s, d)| (s.as_str(), *d))
                .collect::<Vec<_>>(),
            &[
                ("let ", None),
                ("a", Some(DiagnosticSeverity::ERROR)),
                (" = 1;", None),
            ]
        );
    });
    buffer_b.update(cx, |buffer, _| {
        let chunks = chunks_with_diagnostics(buffer, 0..buffer.len());
        assert_eq!(
            chunks
                .iter()
                .map(|(s, d)| (s.as_str(), *d))
                .collect::<Vec<_>>(),
            &[
                ("let ", None),
                ("b", Some(DiagnosticSeverity::WARNING)),
                (" = 2;", None),
            ]
        );
    });
}

#[gpui::test]
async fn test_omitted_diagnostics(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "dir": {
                ".git": {
                    "HEAD": "ref: refs/heads/main",
                },
                ".gitignore": "b.rs",
                "a.rs": "let a = 1;",
                "b.rs": "let b = 2;",
            },
            "other.rs": "let b = c;"
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/root/dir").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/dir"), true, cx)
        })
        .await
        .unwrap();
    let main_worktree_id = worktree.read_with(cx, |tree, _| tree.id());

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/other.rs"), false, cx)
        })
        .await
        .unwrap();
    let other_worktree_id = worktree.update(cx, |tree, _| tree.id());

    let server_id = LanguageServerId(0);
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostics(
                server_id,
                lsp::PublishDiagnosticsParams {
                    uri: Uri::from_file_path(path!("/root/dir/b.rs")).unwrap(),
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 4), lsp::Position::new(0, 5)),
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from("unused variable 'b'"),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
        lsp_store
            .update_diagnostics(
                server_id,
                lsp::PublishDiagnosticsParams {
                    uri: Uri::from_file_path(path!("/root/other.rs")).unwrap(),
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 8), lsp::Position::new(0, 9)),
                        severity: Some(lsp::DiagnosticSeverity::ERROR),
                        message: lsp::DiagnosticMessage::from("unknown variable 'c'"),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .unwrap();
    });

    let main_ignored_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((main_worktree_id, rel_path("b.rs")), cx)
        })
        .await
        .unwrap();
    main_ignored_buffer.update(cx, |buffer, _| {
        let chunks = chunks_with_diagnostics(buffer, 0..buffer.len());
        assert_eq!(
            chunks
                .iter()
                .map(|(s, d)| (s.as_str(), *d))
                .collect::<Vec<_>>(),
            &[
                ("let ", None),
                ("b", Some(DiagnosticSeverity::ERROR)),
                (" = 2;", None),
            ],
            "Gigitnored buffers should still get in-buffer diagnostics",
        );
    });
    let other_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((other_worktree_id, rel_path("")), cx)
        })
        .await
        .unwrap();
    other_buffer.update(cx, |buffer, _| {
        let chunks = chunks_with_diagnostics(buffer, 0..buffer.len());
        assert_eq!(
            chunks
                .iter()
                .map(|(s, d)| (s.as_str(), *d))
                .collect::<Vec<_>>(),
            &[
                ("let b = ", None),
                ("c", Some(DiagnosticSeverity::ERROR)),
                (";", None),
            ],
            "Buffers from hidden projects should still get in-buffer diagnostics"
        );
    });

    project.update(cx, |project, cx| {
        assert_eq!(project.diagnostic_summaries(false, cx).next(), None);
        assert_eq!(
            project.diagnostic_summaries(true, cx).collect::<Vec<_>>(),
            vec![(
                ProjectPath {
                    worktree_id: main_worktree_id,
                    path: rel_path("b.rs").into(),
                },
                server_id,
                DiagnosticSummary {
                    error_count: 1,
                    warning_count: 0,
                }
            )]
        );
        assert_eq!(project.diagnostic_summary(false, cx).error_count, 0);
        assert_eq!(project.diagnostic_summary(true, cx).error_count, 1);
    });
}

#[gpui::test]
async fn test_disk_based_diagnostics_progress(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let progress_token = "the-progress-token";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": "fn a() { A }",
            "b.rs": "const y: i32 = 1",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            disk_based_diagnostics_progress_token: Some(progress_token.into()),
            disk_based_diagnostics_sources: vec!["disk".into()],
            ..Default::default()
        },
    );

    let worktree_id = project.update(cx, |p, cx| p.worktrees(cx).next().unwrap().read(cx).id());

    // Cause worktree to start the fake language server
    let _ = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/b.rs"), cx)
        })
        .await
        .unwrap();

    let mut events = cx.events(&project);

    let fake_server = fake_servers.next().await.unwrap();
    assert_eq!(
        events.next().await.unwrap(),
        Event::LanguageServerAdded(
            LanguageServerId(0),
            fake_server.server.name(),
            Some(worktree_id)
        ),
    );

    fake_server
        .start_progress(format!("{}/0", progress_token))
        .await;
    assert_eq!(
        events.next().await.unwrap(),
        Event::DiskBasedDiagnosticsStarted {
            language_server_id: LanguageServerId(0),
        }
    );

    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 10)),
            severity: Some(lsp::DiagnosticSeverity::ERROR),
            message: lsp::DiagnosticMessage::from("undefined variable 'A'"),
            ..Default::default()
        }],
    });
    assert_eq!(
        events.next().await.unwrap(),
        Event::DiagnosticsUpdated {
            language_server_id: LanguageServerId(0),
            paths: vec![(worktree_id, rel_path("a.rs")).into()],
        }
    );

    fake_server.end_progress(format!("{}/0", progress_token));
    assert_eq!(
        events.next().await.unwrap(),
        Event::DiskBasedDiagnosticsFinished {
            language_server_id: LanguageServerId(0)
        }
    );

    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/a.rs"), cx))
        .await
        .unwrap();

    buffer.update(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let diagnostics = snapshot
            .diagnostics_in_range::<_, Point>(0..buffer.len(), false)
            .collect::<Vec<_>>();
        assert_eq!(
            diagnostics,
            &[DiagnosticEntryRef {
                range: Point::new(0, 9)..Point::new(0, 10),
                diagnostic: &Diagnostic {
                    severity: lsp::DiagnosticSeverity::ERROR,
                    message: "undefined variable 'A'".into(),
                    group_id: 0,
                    is_primary: true,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                }
            }]
        )
    });

    // Ensure publishing empty diagnostics twice only results in one update event.
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: Default::default(),
    });
    assert_eq!(
        events.next().await.unwrap(),
        Event::DiagnosticsUpdated {
            language_server_id: LanguageServerId(0),
            paths: vec![(worktree_id, rel_path("a.rs")).into()],
        }
    );

    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: Default::default(),
    });
    cx.executor().run_until_parked();
    assert_eq!(futures::poll!(events.next()), Poll::Pending);
}

#[gpui::test]
async fn test_restarting_server_with_diagnostics_running(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let progress_token = "the-progress-token";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "" })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-language-server",
            disk_based_diagnostics_sources: vec!["disk".into()],
            disk_based_diagnostics_progress_token: Some(progress_token.into()),
            ..FakeLspAdapter::default()
        },
    );

    let worktree_id = project.update(cx, |p, cx| p.worktrees(cx).next().unwrap().read(cx).id());

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());
    // Simulate diagnostics starting to update.
    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();
    fake_server.start_progress(progress_token).await;

    // Restart the server before the diagnostics finish updating.
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(vec![buffer], HashSet::default(), cx);
    });
    let mut events = cx.events(&project);

    // Simulate the newly started server sending more diagnostics.
    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();
    assert_eq!(
        events.next().await.unwrap(),
        Event::LanguageServerRemoved(LanguageServerId(0))
    );
    assert_eq!(
        events.next().await.unwrap(),
        Event::LanguageServerAdded(
            LanguageServerId(1),
            fake_server.server.name(),
            Some(worktree_id)
        )
    );
    fake_server.start_progress(progress_token).await;
    assert_eq!(
        events.next().await.unwrap(),
        Event::LanguageServerBufferRegistered {
            server_id: LanguageServerId(1),
            buffer_id,
            buffer_abs_path: PathBuf::from(path!("/dir/a.rs")),
            name: Some(fake_server.server.name())
        }
    );
    assert_eq!(
        events.next().await.unwrap(),
        Event::DiskBasedDiagnosticsStarted {
            language_server_id: LanguageServerId(1)
        }
    );
    project.update(cx, |project, cx| {
        assert_eq!(
            project
                .language_servers_running_disk_based_diagnostics(cx)
                .collect::<Vec<_>>(),
            [LanguageServerId(1)]
        );
    });

    // All diagnostics are considered done, despite the old server's diagnostic
    // task never completing.
    fake_server.end_progress(progress_token);
    assert_eq!(
        events.next().await.unwrap(),
        Event::DiskBasedDiagnosticsFinished {
            language_server_id: LanguageServerId(1)
        }
    );
    project.update(cx, |project, cx| {
        assert_eq!(
            project
                .language_servers_running_disk_based_diagnostics(cx)
                .collect::<Vec<_>>(),
            [] as [language::LanguageServerId; 0]
        );
    });
}

#[gpui::test]
async fn test_restarting_server_with_diagnostics_published(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "x" })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (buffer, _) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    // Publish diagnostics
    let fake_server = fake_servers.next().await.unwrap();
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 0)),
            severity: Some(lsp::DiagnosticSeverity::ERROR),
            message: lsp::DiagnosticMessage::from("the message"),
            ..Default::default()
        }],
    });

    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, usize>(0..1, false)
                .map(|entry| entry.diagnostic.message.to_string())
                .collect::<Vec<_>>(),
            ["the message".to_string()]
        );
    });
    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            }
        );
    });

    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(vec![buffer.clone()], HashSet::default(), cx);
    });

    // The diagnostics are cleared.
    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, usize>(0..1, false)
                .map(|entry| entry.diagnostic.message.to_string())
                .collect::<Vec<_>>(),
            Vec::<String>::new(),
        );
    });
    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 0,
                warning_count: 0,
            }
        );
    });
}

#[gpui::test]
async fn test_restarted_server_reporting_invalid_buffer_version(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "" })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    // Before restarting the server, report diagnostics with an unknown buffer version.
    let fake_server = fake_servers.next().await.unwrap();
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: Some(10000),
        diagnostics: Vec::new(),
    });
    cx.executor().run_until_parked();
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(vec![buffer.clone()], HashSet::default(), cx);
    });

    let mut fake_server = fake_servers.next().await.unwrap();
    let notification = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await
        .text_document;
    assert_eq!(notification.version, 0);
}

#[gpui::test]
async fn test_selecting_a_language_clears_the_old_servers_diagnostics(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "const A: i32 = 1;" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    language_registry.add(rust_lang());
    language_registry.add(js_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 6), lsp::Position::new(0, 7)),
            severity: Some(lsp::DiagnosticSeverity::ERROR),
            message: lsp::DiagnosticMessage::String("unused constant".to_string()),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    let diagnostic_messages = |buffer: &Buffer| {
        buffer
            .snapshot()
            .diagnostics_in_range::<_, usize>(0..buffer.len(), false)
            .map(|entry| entry.diagnostic.message.to_string())
            .collect::<Vec<_>>()
    };

    buffer.update(cx, |buffer, _| {
        assert_eq!(diagnostic_messages(buffer), vec!["unused constant"]);
    });
    project.update(cx, |project, cx| {
        assert_eq!(project.diagnostic_summary(false, cx).error_count, 1);
    });

    project.update(cx, |project, cx| {
        project.set_language_for_buffer(&buffer, js_lang(), cx);
    });
    cx.executor().run_until_parked();

    buffer.update(cx, |buffer, _| {
        assert_eq!(diagnostic_messages(buffer), Vec::<String>::new());
    });
    project.update(cx, |project, cx| {
        assert_eq!(project.diagnostic_summary(false, cx).error_count, 0);
    });
}

#[gpui::test]
async fn test_selecting_a_language_clears_diagnostics_when_the_server_keeps_other_buffers(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({ "a.rs": "const A: i32 = 1;", "b.rs": "const B: i32 = 2;" }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    language_registry.add(rust_lang());
    language_registry.add(js_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (buffer_a, _handle_a) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let (buffer_b, _handle_b) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/b.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    let mut shutdown_requests = fake_server
        .set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| future::ready(Ok(())));
    for (path, message) in [
        (path!("/dir/a.rs"), "unused constant A"),
        (path!("/dir/b.rs"), "unused constant B"),
    ] {
        fake_server.notify::<lsp::notification::PublishDiagnostics>(
            lsp::PublishDiagnosticsParams {
                uri: lsp::Uri::from_file_path(path).unwrap(),
                version: None,
                diagnostics: vec![lsp::Diagnostic {
                    range: lsp::Range::new(lsp::Position::new(0, 6), lsp::Position::new(0, 7)),
                    severity: Some(lsp::DiagnosticSeverity::ERROR),
                    message: lsp::DiagnosticMessage::String(message.to_string()),
                    ..Default::default()
                }],
            },
        );
    }
    cx.executor().run_until_parked();

    let diagnostic_messages = |buffer: &Buffer| {
        buffer
            .snapshot()
            .diagnostics_in_range::<_, usize>(0..buffer.len(), false)
            .map(|entry| entry.diagnostic.message.to_string())
            .collect::<Vec<_>>()
    };

    buffer_a.update(cx, |buffer, _| {
        assert_eq!(diagnostic_messages(buffer), vec!["unused constant A"]);
    });
    project.update(cx, |project, cx| {
        assert_eq!(project.diagnostic_summary(false, cx).error_count, 2);
    });

    project.update(cx, |project, cx| {
        project.set_language_for_buffer(&buffer_a, js_lang(), cx);
    });
    cx.executor().run_until_parked();

    buffer_a.update(cx, |buffer, _| {
        assert_eq!(diagnostic_messages(buffer), Vec::<String>::new());
    });
    buffer_b.update(cx, |buffer, _| {
        assert_eq!(diagnostic_messages(buffer), vec!["unused constant B"]);
    });
    project.update(cx, |project, cx| {
        assert_eq!(project.diagnostic_summary(false, cx).error_count, 1);
    });
    assert!(
        shutdown_requests.next().now_or_never().flatten().is_none(),
        "the server still serves b.rs and must not be stopped"
    );
}

#[gpui::test]
async fn test_registry_reload_detaches_buffers_from_language_servers(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "const A: i32 = 1;" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    language_registry.register_test_language(LanguageConfig {
        name: "Rust".into(),
        matcher: Arc::new(LanguageMatcher {
            path_suffixes: vec!["rs".into()],
            ..LanguageMatcher::default()
        }),
        ..LanguageConfig::default()
    });
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let mut fake_server = fake_servers.next().await.unwrap();
    let open_notification = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    assert_eq!(
        open_notification.text_document.uri,
        lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap()
    );

    language_registry.reload();
    cx.executor().run_until_parked();

    let close_notification = fake_server
        .receive_notification::<lsp::notification::DidCloseTextDocument>()
        .await;
    assert_eq!(
        close_notification.text_document.uri,
        lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap()
    );
    let reopen_notification = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    assert_eq!(
        reopen_notification.text_document.uri,
        lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap()
    );
}

#[gpui::test]
async fn test_cancel_language_server_work(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let progress_token = "the-progress-token";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "" })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-language-server",
            disk_based_diagnostics_sources: vec!["disk".into()],
            disk_based_diagnostics_progress_token: Some(progress_token.into()),
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    // Simulate diagnostics starting to update.
    let mut fake_server = fake_servers.next().await.unwrap();
    fake_server
        .start_progress_with(
            "another-token",
            lsp::WorkDoneProgressBegin {
                cancellable: Some(false),
                ..Default::default()
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await;
    // Ensure progress notification is fully processed before starting the next one
    cx.executor().run_until_parked();

    fake_server
        .start_progress_with(
            progress_token,
            lsp::WorkDoneProgressBegin {
                cancellable: Some(true),
                ..Default::default()
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await;
    // Ensure progress notification is fully processed before cancelling
    cx.executor().run_until_parked();

    project.update(cx, |project, cx| {
        project.cancel_language_server_work_for_buffers([buffer.clone()], cx)
    });
    cx.executor().run_until_parked();

    let cancel_notification = fake_server
        .receive_notification::<lsp::notification::WorkDoneProgressCancel>()
        .await;
    assert_eq!(
        cancel_notification.token,
        NumberOrString::String(progress_token.into())
    );
}

#[gpui::test]
async fn test_long_lines_disable_language_servers(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "minified.js": "x".repeat(20_001),
            "normal.js": "const answer = 42;",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    let mut fake_js_servers = language_registry.register_fake_lsp(
        "JavaScript",
        FakeLspAdapter {
            name: "js-lsp",
            ..Default::default()
        },
    );
    language_registry.add(js_lang());

    let _minified_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/minified.js"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    assert!(fake_js_servers.next().now_or_never().is_none());

    let _normal_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/normal.js"), cx)
        })
        .await
        .unwrap();
    let mut fake_js_server = fake_js_servers.next().await.unwrap();
    assert_eq!(
        fake_js_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document
            .uri
            .as_str(),
        uri!("file:///dir/normal.js")
    );
    cx.executor().run_until_parked();
    assert!(
        fake_js_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .now_or_never()
            .is_none()
    );
}

#[gpui::test]
async fn test_max_buffer_line_length_can_be_overridden(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "minified.js": "x".repeat(20_001) }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    let mut fake_js_servers = language_registry.register_fake_lsp(
        "JavaScript",
        FakeLspAdapter {
            name: "js-lsp",
            ..Default::default()
        },
    );
    language_registry.add(js_lang());

    let _minified_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/minified.js"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    assert!(fake_js_servers.next().now_or_never().is_none());

    cx.update(|cx| {
        SettingsStore::update_global(cx, |settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings.global_lsp_settings = Some(GlobalLspSettingsContent {
                    max_buffer_line_length: Some(20_001),
                    ..Default::default()
                });
            });
        })
    });

    let mut fake_js_server = fake_js_servers.next().await.unwrap();
    assert_eq!(
        fake_js_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document
            .uri
            .as_str(),
        uri!("file:///dir/minified.js")
    );
}

#[gpui::test]
async fn test_toggling_enable_language_server(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "", "b.js": "" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    let mut fake_rust_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "rust-lsp",
            ..Default::default()
        },
    );
    let mut fake_js_servers = language_registry.register_fake_lsp(
        "JavaScript",
        FakeLspAdapter {
            name: "js-lsp",
            ..Default::default()
        },
    );
    language_registry.add(rust_lang());
    language_registry.add(js_lang());

    let _rs_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let _js_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/b.js"), cx)
        })
        .await
        .unwrap();

    let mut fake_rust_server_1 = fake_rust_servers.next().await.unwrap();
    assert_eq!(
        fake_rust_server_1
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document
            .uri
            .as_str(),
        uri!("file:///dir/a.rs")
    );

    let mut fake_js_server = fake_js_servers.next().await.unwrap();
    assert_eq!(
        fake_js_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document
            .uri
            .as_str(),
        uri!("file:///dir/b.js")
    );

    // Disable Rust language server, ensuring only that server gets stopped.
    cx.update(|cx| {
        SettingsStore::update_global(cx, |settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings.languages_mut().insert(
                    "Rust".into(),
                    LanguageSettingsContent {
                        enable_language_server: Some(false),
                        ..Default::default()
                    },
                );
            });
        })
    });
    fake_rust_server_1
        .receive_notification::<lsp::notification::Exit>()
        .await;

    // Enable Rust and disable JavaScript language servers, ensuring that the
    // former gets started again and that the latter stops.
    cx.update(|cx| {
        SettingsStore::update_global(cx, |settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings.languages_mut().insert(
                    "Rust".into(),
                    LanguageSettingsContent {
                        enable_language_server: Some(true),
                        ..Default::default()
                    },
                );
                settings.languages_mut().insert(
                    "JavaScript".into(),
                    LanguageSettingsContent {
                        enable_language_server: Some(false),
                        ..Default::default()
                    },
                );
            });
        })
    });
    let mut fake_rust_server_2 = fake_rust_servers.next().await.unwrap();
    assert_eq!(
        fake_rust_server_2
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document
            .uri
            .as_str(),
        uri!("file:///dir/a.rs")
    );
    fake_js_server
        .receive_notification::<lsp::notification::Exit>()
        .await;
}

#[gpui::test]
async fn test_updating_lsp_settings_sends_one_did_change_configuration(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "" })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    let mut fake_rust_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "rust-lsp",
            ..Default::default()
        },
    );
    language_registry.add(rust_lang());

    let _rs_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_rust_server = fake_rust_servers.next().await.unwrap();

    let did_change_count = Arc::new(atomic::AtomicUsize::new(0));
    fake_rust_server.handle_notification::<lsp::notification::DidChangeConfiguration, _>({
        let did_change_count = did_change_count.clone();
        move |_, _| {
            did_change_count.fetch_add(1, atomic::Ordering::SeqCst);
        }
    });
    cx.executor().run_until_parked();
    did_change_count.store(0, atomic::Ordering::SeqCst);

    cx.update(|cx| {
        SettingsStore::update_global(cx, |settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings.project.lsp.0.insert(
                    "rust-lsp".into(),
                    settings::LspSettings {
                        settings: Some(json!({ "foo": true })),
                        ..Default::default()
                    },
                );
            });
        })
    });
    cx.executor().run_until_parked();

    assert_eq!(
        did_change_count.load(atomic::Ordering::SeqCst),
        1,
        "expected exactly one workspace/didChangeConfiguration after a settings change"
    );
}

#[gpui::test]
async fn test_removing_worktree_notifies_settings_only_for_local_settings(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "" })).await;
    fs.insert_tree(path!("/outside"), json!({ "b.rs": "" }))
        .await;
    fs.insert_tree(
        path!("/with_settings"),
        json!({ ".zed": { "settings.json": r#"{ "tab_size": 8 }"# } }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    let did_change_count = Arc::new(atomic::AtomicUsize::new(0));
    let mut fake_rust_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "rust-lsp",
            initializer: Some(Box::new({
                let did_change_count = did_change_count.clone();
                move |fake_server| {
                    fake_server.set_request_handler::<lsp::request::GotoDefinition, _, _>(
                        |_, _| async move {
                            Ok(Some(lsp::GotoDefinitionResponse::Scalar(
                                lsp::Location::new(
                                    lsp::Uri::from_file_path(path!("/outside/b.rs")).unwrap(),
                                    lsp::Range::default(),
                                ),
                            )))
                        },
                    );
                    fake_server
                        .handle_notification::<lsp::notification::DidChangeConfiguration, _>({
                            let did_change_count = did_change_count.clone();
                            move |_, _| {
                                did_change_count.fetch_add(1, atomic::Ordering::Release);
                            }
                        });
                }
            })),
            ..Default::default()
        },
    );
    language_registry.add(rust_lang());

    let (rs_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let _fake_rust_server = fake_rust_servers.next().await.unwrap();
    cx.executor().run_until_parked();
    did_change_count.store(0, atomic::Ordering::Release);

    let definitions = project
        .update(cx, |project, cx| project.definitions(&rs_buffer, 0, cx))
        .await
        .unwrap()
        .unwrap();
    cx.executor().run_until_parked();
    let invisible_worktree_id = cx.update(|cx| {
        assert_eq!(definitions.len(), 1);
        let target_worktree_id = definitions[0]
            .target
            .buffer
            .read(cx)
            .file()
            .unwrap()
            .worktree_id(cx);
        assert!(
            project
                .read(cx)
                .worktree_for_id(target_worktree_id, cx)
                .is_some_and(|worktree| !worktree.read(cx).is_visible())
        );
        target_worktree_id
    });

    cx.update(|_| drop(definitions));
    cx.executor().run_until_parked();

    assert!(project.read_with(cx, |project, cx| {
        project.worktree_for_id(invisible_worktree_id, cx).is_none()
    }));
    assert_eq!(did_change_count.load(atomic::Ordering::Acquire), 0);

    let (worktree_with_settings, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/with_settings"), true, cx)
        })
        .await
        .unwrap();
    let worktree_with_settings_id =
        worktree_with_settings.read_with(cx, |worktree, _| worktree.id());
    drop(worktree_with_settings);
    cx.executor().run_until_parked();
    did_change_count.store(0, atomic::Ordering::Release);

    project.update(cx, |project, cx| {
        project.remove_worktree(worktree_with_settings_id, cx)
    });
    cx.executor().run_until_parked();

    assert_eq!(did_change_count.load(atomic::Ordering::Acquire), 1);
}

#[gpui::test(iterations = 3)]
async fn test_transforming_diagnostics(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let text = "
        fn a() { A }
        fn b() { BB }
        fn c() { CCC }
    "
    .unindent();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": text })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            disk_based_diagnostics_sources: vec!["disk".into()],
            ..Default::default()
        },
    );

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&buffer, cx)
    });

    let mut fake_server = fake_servers.next().await.unwrap();
    let open_notification = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;

    // Edit the buffer, moving the content down
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "\n\n")], None, cx));
    let change_notification_1 = fake_server
        .receive_notification::<lsp::notification::DidChangeTextDocument>()
        .await;
    assert!(change_notification_1.text_document.version > open_notification.text_document.version);

    // Report some diagnostics for the initial version of the buffer
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: Some(open_notification.text_document.version),
        diagnostics: vec![
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 10)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::from("undefined variable 'A'"),
                source: Some("disk".to_string()),
                ..Default::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(1, 9), lsp::Position::new(1, 11)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::from("undefined variable 'BB'"),
                source: Some("disk".to_string()),
                ..Default::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(2, 9), lsp::Position::new(2, 12)),
                severity: Some(DiagnosticSeverity::ERROR),
                source: Some("disk".to_string()),
                message: lsp::DiagnosticMessage::from("undefined variable 'CCC'"),
                ..Default::default()
            },
        ],
    });

    // The diagnostics have moved down since they were created.
    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, Point>(Point::new(3, 0)..Point::new(5, 0), false)
                .collect::<Vec<_>>(),
            &[
                DiagnosticEntry::new(
                    Point::new(3, 9)..Point::new(3, 11),
                    Diagnostic {
                        source: Some("disk".into()),
                        severity: DiagnosticSeverity::ERROR,
                        message: "undefined variable 'BB'".into(),
                        is_disk_based: true,
                        group_id: 1,
                        is_primary: true,
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    }
                ),
                DiagnosticEntry::new(
                    Point::new(4, 9)..Point::new(4, 12),
                    Diagnostic {
                        source: Some("disk".into()),
                        severity: DiagnosticSeverity::ERROR,
                        message: "undefined variable 'CCC'".into(),
                        is_disk_based: true,
                        group_id: 2,
                        is_primary: true,
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    }
                )
            ]
        );
        assert_eq!(
            chunks_with_diagnostics(buffer, 0..buffer.len()),
            [
                ("\n\nfn a() { ".to_string(), None),
                ("A".to_string(), Some(DiagnosticSeverity::ERROR)),
                (" }\nfn b() { ".to_string(), None),
                ("BB".to_string(), Some(DiagnosticSeverity::ERROR)),
                (" }\nfn c() { ".to_string(), None),
                ("CCC".to_string(), Some(DiagnosticSeverity::ERROR)),
                (" }\n".to_string(), None),
            ]
        );
        assert_eq!(
            chunks_with_diagnostics(buffer, Point::new(3, 10)..Point::new(4, 11)),
            [
                ("B".to_string(), Some(DiagnosticSeverity::ERROR)),
                (" }\nfn c() { ".to_string(), None),
                ("CC".to_string(), Some(DiagnosticSeverity::ERROR)),
            ]
        );
    });

    // Ensure overlapping diagnostics are highlighted correctly.
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: Some(open_notification.text_document.version),
        diagnostics: vec![
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 10)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::from("undefined variable 'A'"),
                source: Some("disk".to_string()),
                ..Default::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 12)),
                severity: Some(DiagnosticSeverity::WARNING),
                message: lsp::DiagnosticMessage::from("unreachable statement"),
                source: Some("disk".to_string()),
                ..Default::default()
            },
        ],
    });

    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, Point>(Point::new(2, 0)..Point::new(3, 0), false)
                .collect::<Vec<_>>(),
            &[
                DiagnosticEntry::new(
                    Point::new(2, 9)..Point::new(2, 12),
                    Diagnostic {
                        source: Some("disk".into()),
                        severity: DiagnosticSeverity::WARNING,
                        message: "unreachable statement".into(),
                        is_disk_based: true,
                        group_id: 4,
                        is_primary: true,
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    }
                ),
                DiagnosticEntry::new(
                    Point::new(2, 9)..Point::new(2, 10),
                    Diagnostic {
                        source: Some("disk".into()),
                        severity: DiagnosticSeverity::ERROR,
                        message: "undefined variable 'A'".into(),
                        is_disk_based: true,
                        group_id: 3,
                        is_primary: true,
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    }
                )
            ]
        );
        assert_eq!(
            chunks_with_diagnostics(buffer, Point::new(2, 0)..Point::new(3, 0)),
            [
                ("fn a() { ".to_string(), None),
                ("A".to_string(), Some(DiagnosticSeverity::ERROR)),
                (" }".to_string(), Some(DiagnosticSeverity::WARNING)),
                ("\n".to_string(), None),
            ]
        );
        assert_eq!(
            chunks_with_diagnostics(buffer, Point::new(2, 10)..Point::new(3, 0)),
            [
                (" }".to_string(), Some(DiagnosticSeverity::WARNING)),
                ("\n".to_string(), None),
            ]
        );
    });

    // Keep editing the buffer and ensure disk-based diagnostics get translated according to the
    // changes since the last save.
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(Point::new(2, 0)..Point::new(2, 0), "    ")], None, cx);
        buffer.edit(
            [(Point::new(2, 8)..Point::new(2, 10), "(x: usize)")],
            None,
            cx,
        );
        buffer.edit([(Point::new(3, 10)..Point::new(3, 10), "xxx")], None, cx);
    });
    let change_notification_2 = fake_server
        .receive_notification::<lsp::notification::DidChangeTextDocument>()
        .await;
    assert!(
        change_notification_2.text_document.version > change_notification_1.text_document.version
    );

    // Handle out-of-order diagnostics
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: Some(change_notification_2.text_document.version),
        diagnostics: vec![
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(1, 9), lsp::Position::new(1, 11)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::from("undefined variable 'BB'"),
                source: Some("disk".to_string()),
                ..Default::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 10)),
                severity: Some(DiagnosticSeverity::WARNING),
                message: lsp::DiagnosticMessage::from("undefined variable 'A'"),
                source: Some("disk".to_string()),
                ..Default::default()
            },
        ],
    });

    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, Point>(0..buffer.len(), false)
                .collect::<Vec<_>>(),
            &[
                DiagnosticEntry::new(
                    Point::new(2, 21)..Point::new(2, 22),
                    Diagnostic {
                        source: Some("disk".into()),
                        severity: DiagnosticSeverity::WARNING,
                        message: "undefined variable 'A'".into(),
                        is_disk_based: true,
                        group_id: 6,
                        is_primary: true,
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    }
                ),
                DiagnosticEntry::new(
                    Point::new(3, 9)..Point::new(3, 14),
                    Diagnostic {
                        source: Some("disk".into()),
                        severity: DiagnosticSeverity::ERROR,
                        message: "undefined variable 'BB'".into(),
                        is_disk_based: true,
                        group_id: 5,
                        is_primary: true,
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    }
                )
            ]
        );
    });
}

#[gpui::test]
async fn test_markup_content_diagnostic_messages(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let text = "
        fn a() { A }
        fn b() { BB }
    "
    .unindent();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": text })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let _handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&buffer, cx)
    });

    let fake_server = fake_servers.next().await.unwrap();
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: vec![
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 10)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::MarkupContent(lsp::MarkupContent {
                    kind: lsp::MarkupKind::Markdown,
                    value: "undefined variable `A`".to_string(),
                }),
                ..Default::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(1, 9), lsp::Position::new(1, 11)),
                severity: Some(DiagnosticSeverity::WARNING),
                message: lsp::DiagnosticMessage::MarkupContent(lsp::MarkupContent {
                    kind: lsp::MarkupKind::PlainText,
                    value: "undefined variable 'BB'".to_string(),
                }),
                ..Default::default()
            },
        ],
    });

    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, Point>(Point::new(0, 0)..Point::new(2, 0), false)
                .collect::<Vec<_>>(),
            &[
                DiagnosticEntry {
                    range: Point::new(0, 9)..Point::new(0, 10),
                    diagnostic: Diagnostic {
                        severity: DiagnosticSeverity::ERROR,
                        message: DiagnosticMessage::from_lsp_markup(&lsp::MarkupContent {
                            kind: lsp::MarkupKind::Markdown,
                            value: "undefined variable `A`".to_string(),
                        }),
                        group_id: 0,
                        is_primary: true,
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    },
                    related_information: None,
                },
                DiagnosticEntry {
                    range: Point::new(1, 9)..Point::new(1, 11),
                    diagnostic: Diagnostic {
                        severity: DiagnosticSeverity::WARNING,
                        message: DiagnosticMessage::from_lsp_markup(&lsp::MarkupContent {
                            kind: lsp::MarkupKind::PlainText,
                            value: "undefined variable 'BB'".to_string(),
                        }),
                        group_id: 1,
                        is_primary: true,
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    },
                    related_information: None,
                },
            ]
        );
    });
}

#[gpui::test]
async fn test_code_actions_downgrade_cross_server_markup_diagnostics(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "A\nB\nC\n" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let capabilities = lsp::ServerCapabilities {
        code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
        ..Default::default()
    };
    let mut source_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "diagnostic-source",
            capabilities: capabilities.clone(),
            ..Default::default()
        },
    );
    let mut other_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "other-server",
            capabilities,
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let source_server = source_servers.next().await.unwrap();
    let other_server = other_servers.next().await.unwrap();

    let markdown_value = "\n`A` is invalid\n";
    let plain_text_value = "  B is invalid  ";
    source_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: vec![
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::from(lsp::MarkupContent {
                    kind: lsp::MarkupKind::Markdown,
                    value: markdown_value.to_string(),
                }),
                ..Default::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(1, 1)),
                severity: Some(DiagnosticSeverity::WARNING),
                message: lsp::DiagnosticMessage::from(lsp::MarkupContent {
                    kind: lsp::MarkupKind::PlainText,
                    value: plain_text_value.to_string(),
                }),
                ..Default::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(2, 0), lsp::Position::new(2, 1)),
                severity: Some(DiagnosticSeverity::INFORMATION),
                message: lsp::DiagnosticMessage::from("C is invalid"),
                ..Default::default()
            },
        ],
    });
    cx.run_until_parked();

    let mut source_request = source_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(
            move |params, _| async move {
                assert_eq!(
                    params
                        .context
                        .diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>(),
                    vec![
                        lsp::DiagnosticMessage::MarkupContent(lsp::MarkupContent {
                            kind: lsp::MarkupKind::Markdown,
                            value: markdown_value.to_string(),
                        }),
                        lsp::DiagnosticMessage::MarkupContent(lsp::MarkupContent {
                            kind: lsp::MarkupKind::PlainText,
                            value: plain_text_value.to_string(),
                        }),
                        lsp::DiagnosticMessage::String("C is invalid".to_string()),
                    ]
                );
                Ok(None)
            },
        );
    let mut other_request = other_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(|params, _| async move {
            assert_eq!(
                params
                    .context
                    .diagnostics
                    .into_iter()
                    .map(|diagnostic| diagnostic.message)
                    .collect::<Vec<_>>(),
                vec![
                    lsp::DiagnosticMessage::String("`A` is invalid".to_string()),
                    lsp::DiagnosticMessage::String("B is invalid".to_string()),
                    lsp::DiagnosticMessage::String("C is invalid".to_string()),
                ]
            );
            Ok(None)
        });

    let code_actions = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..buffer.read(cx).len(), None, cx)
    });
    source_request
        .next()
        .await
        .expect("the diagnostic source should receive a code action request");
    other_request
        .next()
        .await
        .expect("the other server should receive a code action request");
    assert!(code_actions.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_empty_diagnostic_ranges(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let text = concat!(
        "let one = ;\n", //
        "let two = \n",
        "let three = 3;\n",
    );

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": text })).await;

    let project = Project::test(fs, [Path::new(path!("/dir"))], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |lsp_store, cx| {
            lsp_store
                .update_diagnostic_entries(
                    LanguageServerId(0),
                    PathBuf::from(path!("/dir/a.rs")),
                    None,
                    None,
                    vec![
                        DiagnosticEntry::new(
                            Unclipped(PointUtf16::new(0, 10))..Unclipped(PointUtf16::new(0, 10)),
                            Diagnostic {
                                severity: DiagnosticSeverity::ERROR,
                                message: "syntax error 1".into(),
                                source_kind: DiagnosticSourceKind::Pushed,
                                ..Diagnostic::default()
                            },
                        ),
                        DiagnosticEntry::new(
                            Unclipped(PointUtf16::new(1, 10))..Unclipped(PointUtf16::new(1, 10)),
                            Diagnostic {
                                severity: DiagnosticSeverity::ERROR,
                                message: "syntax error 2".into(),
                                source_kind: DiagnosticSourceKind::Pushed,
                                ..Diagnostic::default()
                            },
                        ),
                        DiagnosticEntry::new(
                            Unclipped(PointUtf16::new(3, 0))..Unclipped(PointUtf16::new(3, 0)),
                            Diagnostic {
                                severity: DiagnosticSeverity::ERROR,
                                message: "syntax error on empty line".into(),
                                source_kind: DiagnosticSourceKind::Pushed,
                                ..Diagnostic::default()
                            },
                        ),
                    ],
                    cx,
                )
                .unwrap();
        })
    });

    // An empty range is extended forward to include the following character.
    // At the end of a line, an empty range is extended backward to include
    // the preceding character.
    buffer.update(cx, |buffer, _| {
        let chunks = chunks_with_diagnostics(buffer, 0..buffer.len());
        assert_eq!(
            chunks
                .iter()
                .map(|(s, d)| (s.as_str(), *d))
                .collect::<Vec<_>>(),
            &[
                ("let one = ", None),
                (";", Some(DiagnosticSeverity::ERROR)),
                ("\nlet two =", None),
                (" ", Some(DiagnosticSeverity::ERROR)),
                ("\nlet three = 3;\n", None)
            ]
        );

        let snapshot = buffer.snapshot();
        let diagnostics = snapshot
            .diagnostics_in_range::<_, Point>(Point::new(3, 0)..Point::new(3, 0), false)
            .collect::<Vec<_>>();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, Point::new(3, 0)..Point::new(3, 0));
    });
}

#[gpui::test]
async fn test_diagnostic_range_spanning_line_terminator(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    // Some language servers (e.g. Pyright, ruff, pyrefly, ty on a missing `:`)
    // report a syntax error whose range starts at the end of one line and ends
    // at the start of the next, i.e. it spans only the line terminator itself.
    let text = concat!(
        "def main()\n", //
        "    pass\n",
    );

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.py": text })).await;

    let project = Project::test(fs, [Path::new(path!("/dir"))], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.py"), cx)
        })
        .await
        .unwrap();

    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |lsp_store, cx| {
            lsp_store
                .update_diagnostic_entries(
                    LanguageServerId(0),
                    PathBuf::from(path!("/dir/a.py")),
                    None,
                    None,
                    vec![DiagnosticEntry::new(
                        Unclipped(PointUtf16::new(0, 11))..Unclipped(PointUtf16::new(1, 0)),
                        Diagnostic {
                            severity: DiagnosticSeverity::ERROR,
                            message: "Expected `:`".into(),
                            source_kind: DiagnosticSourceKind::Pushed,
                            ..Diagnostic::default()
                        },
                    )],
                    cx,
                )
                .unwrap();
        })
    });

    // The range is pulled back onto the last character of the line it actually
    // concerns, instead of covering nothing but the newline, so the diagnostic
    // has a visible glyph to underline.
    buffer.update(cx, |buffer, _| {
        let chunks = chunks_with_diagnostics(buffer, 0..buffer.len());
        assert_eq!(
            chunks
                .iter()
                .map(|(s, d)| (s.as_str(), *d))
                .collect::<Vec<_>>(),
            &[
                ("def main(", None),
                (")", Some(DiagnosticSeverity::ERROR)),
                ("\n    pass\n", None),
            ]
        );
    });
}

#[gpui::test]
async fn test_diagnostics_from_multiple_language_servers(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "one two three" }))
        .await;

    let project = Project::test(fs, [Path::new(path!("/dir"))], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostic_entries(
                LanguageServerId(0),
                Path::new(path!("/dir/a.rs")).to_owned(),
                None,
                None,
                vec![DiagnosticEntry::new(
                    Unclipped(PointUtf16::new(0, 0))..Unclipped(PointUtf16::new(0, 3)),
                    Diagnostic {
                        severity: DiagnosticSeverity::ERROR,
                        is_primary: true,
                        message: "syntax error a1".into(),
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    },
                )],
                cx,
            )
            .unwrap();
        lsp_store
            .update_diagnostic_entries(
                LanguageServerId(1),
                Path::new(path!("/dir/a.rs")).to_owned(),
                None,
                None,
                vec![DiagnosticEntry::new(
                    Unclipped(PointUtf16::new(0, 0))..Unclipped(PointUtf16::new(0, 3)),
                    Diagnostic {
                        severity: DiagnosticSeverity::ERROR,
                        is_primary: true,
                        message: "syntax error b1".into(),
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    },
                )],
                cx,
            )
            .unwrap();

        assert_eq!(
            lsp_store.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 2,
                warning_count: 0,
            }
        );
    });
}

#[gpui::test]
async fn test_diagnostic_summaries_cleared_on_worktree_entry_removal(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "one", "b.rs": "two" }))
        .await;

    let project = Project::test(fs.clone(), [Path::new(path!("/dir"))], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostic_entries(
                LanguageServerId(0),
                Path::new(path!("/dir/a.rs")).to_owned(),
                None,
                None,
                vec![DiagnosticEntry::new(
                    Unclipped(PointUtf16::new(0, 0))..Unclipped(PointUtf16::new(0, 3)),
                    Diagnostic {
                        severity: DiagnosticSeverity::ERROR,
                        is_primary: true,
                        message: "error in a".into(),
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    },
                )],
                cx,
            )
            .unwrap();
        lsp_store
            .update_diagnostic_entries(
                LanguageServerId(0),
                Path::new(path!("/dir/b.rs")).to_owned(),
                None,
                None,
                vec![DiagnosticEntry::new(
                    Unclipped(PointUtf16::new(0, 0))..Unclipped(PointUtf16::new(0, 3)),
                    Diagnostic {
                        severity: DiagnosticSeverity::WARNING,
                        is_primary: true,
                        message: "warning in b".into(),
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    },
                )],
                cx,
            )
            .unwrap();

        assert_eq!(
            lsp_store.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 1,
            }
        );
    });

    fs.remove_file(path!("/dir/a.rs").as_ref(), Default::default())
        .await
        .unwrap();
    cx.executor().run_until_parked();

    lsp_store.update(cx, |lsp_store, cx| {
        assert_eq!(
            lsp_store.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 0,
                warning_count: 1,
            },
        );
    });
}

#[gpui::test]
async fn test_stored_diagnostics_not_replayed_after_entry_removal(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "one" }))
        .await;

    let project = Project::test(fs.clone(), [Path::new(path!("/dir"))], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostic_entries(
                LanguageServerId(0),
                Path::new(path!("/dir/a.rs")).to_owned(),
                None,
                None,
                vec![DiagnosticEntry::new(
                    Unclipped(PointUtf16::new(0, 0))..Unclipped(PointUtf16::new(0, 3)),
                    Diagnostic {
                        severity: DiagnosticSeverity::ERROR,
                        is_primary: true,
                        message: "error in a".into(),
                        source_kind: DiagnosticSourceKind::Pushed,
                        ..Diagnostic::default()
                    },
                )],
                cx,
            )
            .unwrap();
    });

    fs.remove_file(path!("/dir/a.rs").as_ref(), Default::default())
        .await
        .unwrap();
    cx.executor().run_until_parked();

    fs.insert_file(path!("/dir/a.rs"), "one".as_bytes().to_vec())
        .await;
    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    buffer.update(cx, |buffer, _| {
        assert_eq!(
            buffer
                .snapshot()
                .diagnostics_in_range::<_, usize>(0..buffer.len(), false)
                .map(|entry| entry.diagnostic.message.to_string())
                .collect::<Vec<_>>(),
            Vec::<String>::new(),
        );
    });
}

#[gpui::test]
async fn test_diagnostic_summaries_cleared_on_server_restart(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "x" })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
            severity: Some(lsp::DiagnosticSeverity::ERROR),
            message: lsp::DiagnosticMessage::from("error before restart"),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            }
        );
    });

    let mut events = cx.events(&project);

    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(vec![buffer.clone()], HashSet::default(), cx);
    });
    cx.executor().run_until_parked();

    let mut received_diagnostics_updated = false;
    while let Some(Some(event)) =
        futures::FutureExt::now_or_never(futures::StreamExt::next(&mut events))
    {
        if matches!(event, Event::DiagnosticsUpdated { .. }) {
            received_diagnostics_updated = true;
        }
    }
    assert!(
        received_diagnostics_updated,
        "DiagnosticsUpdated event should be emitted when a language server is stopped"
    );

    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 0,
                warning_count: 0,
            }
        );
    });
}

#[gpui::test]
async fn test_diagnostic_summaries_cleared_on_buffer_reload(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "one two three" }))
        .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let pull_count = Arc::new(atomic::AtomicUsize::new(0));
    let closure_pull_count = pull_count.clone();
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                diagnostic_provider: Some(lsp::DiagnosticServerCapabilities::Options(
                    lsp::DiagnosticOptions {
                        identifier: Some("test-reload".to_string()),
                        inter_file_dependencies: true,
                        workspace_diagnostics: false,
                        work_done_progress_options: Default::default(),
                    },
                )),
                ..lsp::ServerCapabilities::default()
            },
            initializer: Some(Box::new(move |fake_server| {
                let pull_count = closure_pull_count.clone();
                fake_server.set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>(
                    move |_, _| {
                        let pull_count = pull_count.clone();
                        async move {
                            pull_count.fetch_add(1, atomic::Ordering::SeqCst);
                            Ok(lsp::DocumentDiagnosticReportResult::Report(
                                lsp::DocumentDiagnosticReport::Full(
                                    lsp::RelatedFullDocumentDiagnosticReport {
                                        related_documents: None,
                                        full_document_diagnostic_report:
                                            lsp::FullDocumentDiagnosticReport {
                                                result_id: None,
                                                items: Vec::new(),
                                            },
                                    },
                                ),
                            ))
                        }
                    },
                );
            })),
            ..FakeLspAdapter::default()
        },
    );

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    // Publish initial diagnostics via the fake server.
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 3)),
            severity: Some(lsp::DiagnosticSeverity::ERROR),
            message: lsp::DiagnosticMessage::from("error in a"),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            }
        );
    });

    let pulls_before = pull_count.load(atomic::Ordering::SeqCst);

    // Change the file on disk. The FS event triggers buffer reload,
    // which in turn triggers pull_diagnostics_for_buffer.
    fs.save(
        path!("/dir/a.rs").as_ref(),
        &"fixed content".into(),
        LineEnding::Unix,
    )
    .await
    .unwrap();
    cx.executor().run_until_parked();

    let pulls_after = pull_count.load(atomic::Ordering::SeqCst);
    assert!(
        pulls_after > pulls_before,
        "Expected document diagnostic pull after buffer reload (before={pulls_before}, after={pulls_after})"
    );
}

#[gpui::test]
async fn test_diagnostic_summaries_cleared_on_buffer_close_without_workspace_diagnostics(
    cx: &mut gpui::TestAppContext,
) {
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-close-no-ws",
            inter_file_dependencies: true,
            workspace_diagnostics: false,
            initializer: Some(Box::new(move |fake_server| {
                fake_server.set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>(
                    move |_, _| async move {
                        Ok(lsp::DocumentDiagnosticReportResult::Report(
                            lsp::DocumentDiagnosticReport::Full(
                                lsp::RelatedFullDocumentDiagnosticReport {
                                    related_documents: None,
                                    full_document_diagnostic_report:
                                        lsp::FullDocumentDiagnosticReport {
                                            result_id: None,
                                            items: vec![lsp::Diagnostic {
                                                range: lsp::Range::new(
                                                    lsp::Position::new(0, 0),
                                                    lsp::Position::new(0, 3),
                                                ),
                                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                                message: lsp::DiagnosticMessage::from(
                                                    "pulled error no-ws",
                                                ),
                                                ..Default::default()
                                            }],
                                        },
                                },
                            ),
                        ))
                    },
                );
            })),
        },
    )
    .await;

    let (buffer, handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .pull_diagnostics_for_buffer(buffer.clone(), cx)
            .detach();
    });
    cx.executor().run_until_parked();

    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            }
        );
    });

    cx.update(|_| {
        drop(buffer);
        drop(handle);
    });
    cx.executor().run_until_parked();

    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 0,
                warning_count: 0,
            }
        );
    });
}

#[gpui::test]
async fn test_diagnostic_summaries_retained_on_buffer_close_with_workspace_diagnostics(
    cx: &mut gpui::TestAppContext,
) {
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-close-ws",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new(move |fake_server| {
                fake_server.set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>(
                    move |_, _| async move {
                        Ok(lsp::DocumentDiagnosticReportResult::Report(
                            lsp::DocumentDiagnosticReport::Full(
                                lsp::RelatedFullDocumentDiagnosticReport {
                                    related_documents: None,
                                    full_document_diagnostic_report:
                                        lsp::FullDocumentDiagnosticReport {
                                            result_id: None,
                                            items: vec![lsp::Diagnostic {
                                                range: lsp::Range::new(
                                                    lsp::Position::new(0, 0),
                                                    lsp::Position::new(0, 3),
                                                ),
                                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                                message: lsp::DiagnosticMessage::from(
                                                    "pulled error ws",
                                                ),
                                                ..Default::default()
                                            }],
                                        },
                                },
                            ),
                        ))
                    },
                );
                fake_server.set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>(
                    move |_, _| async move {
                        Ok(lsp::WorkspaceDiagnosticReportResult::Report(
                            lsp::WorkspaceDiagnosticReport { items: Vec::new() },
                        ))
                    },
                );
            })),
        },
    )
    .await;

    let (buffer, handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .pull_diagnostics_for_buffer(buffer.clone(), cx)
            .detach();
    });
    cx.executor().run_until_parked();

    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            }
        );
    });

    cx.update(|_| {
        drop(buffer);
        drop(handle);
    });
    cx.executor().run_until_parked();

    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            }
        );
    });
}

#[gpui::test]
async fn test_workspace_diagnostics_pull_timeout_releases_waiters(cx: &mut gpui::TestAppContext) {
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-ws-timeout",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new(move |fake_server| {
                // Simulate a server that holds workspace diagnostic pull requests
                // open forever without responding or streaming partial results.
                fake_server.set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>(
                    move |_, _| async move {
                        future::pending::<()>().await;
                        Err(anyhow::anyhow!("should never respond"))
                    },
                );
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let pull_task = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.pull_workspace_diagnostics_once(cx)
    });

    // The waiter must be released after the request times out, instead of
    // being held through every retry of the background refresh loop.
    cx.executor().advance_clock(DEFAULT_LSP_REQUEST_TIMEOUT * 2);
    let refreshed = pull_task.await;
    assert!(
        !refreshed,
        "pull should report a failed refresh when the server never responds"
    );
}

#[gpui::test]
async fn test_workspace_diagnostics_long_poll_is_kept_open(cx: &mut gpui::TestAppContext) {
    let workspace_requests = Arc::new(atomic::AtomicUsize::new(0));
    let partial_result_token = Arc::new(Mutex::new(None));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three", "b.rs": "four five six" }),
        DiagnosticsPullServer {
            identifier: "test-ws-long-poll",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let workspace_requests = workspace_requests.clone();
                let partial_result_token = partial_result_token.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>({
                            let workspace_requests = workspace_requests.clone();
                            let partial_result_token = partial_result_token.clone();
                            move |params, _| {
                                workspace_requests.fetch_add(1, atomic::Ordering::Release);
                                *partial_result_token.lock() =
                                    params.partial_result_params.partial_result_token;
                                async move {
                                    future::pending::<()>().await;
                                    Err(anyhow::anyhow!("should never respond"))
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(workspace_requests.load(atomic::Ordering::Acquire), 1);

    cx.executor().advance_clock(DEFAULT_LSP_REQUEST_TIMEOUT * 3);
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        1,
        "an open workspace diagnostics request must be kept open instead of being cancelled and re-sent after a period of inactivity"
    );

    let token = partial_result_token
        .lock()
        .clone()
        .expect("the workspace diagnostics pull should carry a partial result token");
    fake_server.notify::<lsp::notification::Progress>(lsp::ProgressParams {
        token,
        value: lsp::ProgressParamsValue::WorkspaceDiagnostic(
            lsp::WorkspaceDiagnosticReportResult::Report(lsp::WorkspaceDiagnosticReport {
                items: vec![lsp::WorkspaceDocumentDiagnosticReport::Full(
                    lsp::WorkspaceFullDocumentDiagnosticReport {
                        uri: lsp::Uri::from_file_path(path!("/dir/b.rs")).unwrap(),
                        version: None,
                        full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport {
                            result_id: Some("ws-1".to_string()),
                            items: vec![lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 3),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                message: lsp::DiagnosticMessage::from("streamed error"),
                                ..lsp::Diagnostic::default()
                            }],
                        },
                    },
                )],
            }),
        ),
    });
    cx.executor().run_until_parked();
    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            },
            "partial results streamed over the open request must still be applied"
        );
    });

    cx.executor().advance_clock(DEFAULT_LSP_REQUEST_TIMEOUT * 3);
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        1,
        "the request must stay open after streaming partial results"
    );
}

#[gpui::test]
async fn test_workspace_diagnostics_refresh_during_open_request_pulls_again(
    cx: &mut gpui::TestAppContext,
) {
    let workspace_requests = Arc::new(atomic::AtomicUsize::new(0));
    let (first_response_tx, first_response_rx) = oneshot::channel::<()>();
    let first_response_rx = Arc::new(Mutex::new(Some(first_response_rx)));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-ws-repull",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let workspace_requests = workspace_requests.clone();
                let first_response_rx = first_response_rx.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>({
                            let workspace_requests = workspace_requests.clone();
                            let first_response_rx = first_response_rx.clone();
                            move |_, _| {
                                workspace_requests.fetch_add(1, atomic::Ordering::Release);
                                let first_response_rx = first_response_rx.lock().take();
                                async move {
                                    if let Some(first_response_rx) = first_response_rx {
                                        first_response_rx.await.ok();
                                    }
                                    Ok(lsp::WorkspaceDiagnosticReportResult::Report(
                                        lsp::WorkspaceDiagnosticReport { items: Vec::new() },
                                    ))
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(workspace_requests.load(atomic::Ordering::Acquire), 1);

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let pull_task = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.pull_workspace_diagnostics_once(cx)
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        1,
        "a refresh must not cancel or duplicate the open workspace diagnostics request"
    );

    first_response_tx.send(()).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        2,
        "a refresh received while a pull was in flight must trigger one follow-up pull after it completes"
    );

    let refreshed = pull_task.await;
    assert!(
        refreshed,
        "the waiter must be resolved by the follow-up pull"
    );
}

#[gpui::test]
async fn test_workspace_diagnostics_refreshes_coalesce(cx: &mut gpui::TestAppContext) {
    let workspace_requests = Arc::new(atomic::AtomicUsize::new(0));
    let (first_response_tx, first_response_rx) = oneshot::channel::<()>();
    let first_response_rx = Arc::new(Mutex::new(Some(first_response_rx)));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-ws-coalesce",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let workspace_requests = workspace_requests.clone();
                let first_response_rx = first_response_rx.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>({
                            let workspace_requests = workspace_requests.clone();
                            let first_response_rx = first_response_rx.clone();
                            move |_, _| {
                                workspace_requests.fetch_add(1, atomic::Ordering::Release);
                                let first_response_rx = first_response_rx.lock().take();
                                async move {
                                    if let Some(first_response_rx) = first_response_rx {
                                        first_response_rx.await.ok();
                                    }
                                    Ok(lsp::WorkspaceDiagnosticReportResult::Report(
                                        lsp::WorkspaceDiagnosticReport { items: Vec::new() },
                                    ))
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(workspace_requests.load(atomic::Ordering::Acquire), 1);

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let pull_tasks = (0..5)
        .map(|_| {
            lsp_store.update(cx, |lsp_store, cx| {
                lsp_store.pull_workspace_diagnostics_once(cx)
            })
        })
        .collect::<Vec<_>>();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();

    first_response_tx.send(()).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    for pull_task in pull_tasks {
        let refreshed = pull_task.await;
        assert!(
            refreshed,
            "every coalesced waiter must be resolved by the follow-up pull"
        );
    }
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        2,
        "refreshes issued while a pull is in flight must coalesce into one follow-up pull"
    );
}

#[gpui::test]
async fn test_workspace_diagnostics_refresh_during_failed_request_pulls_again(
    cx: &mut gpui::TestAppContext,
) {
    let workspace_requests = Arc::new(atomic::AtomicUsize::new(0));
    let (first_response_tx, first_response_rx) = oneshot::channel::<()>();
    let first_response_rx = Arc::new(Mutex::new(Some(first_response_rx)));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-ws-error-repull",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let workspace_requests = workspace_requests.clone();
                let first_response_rx = first_response_rx.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>({
                            let workspace_requests = workspace_requests.clone();
                            let first_response_rx = first_response_rx.clone();
                            move |_, _| {
                                workspace_requests.fetch_add(1, atomic::Ordering::Release);
                                let first_response_rx = first_response_rx.lock().take();
                                async move {
                                    if let Some(first_response_rx) = first_response_rx {
                                        first_response_rx.await.ok();
                                        anyhow::bail!("server cancelled the request");
                                    }
                                    Ok(lsp::WorkspaceDiagnosticReportResult::Report(
                                        lsp::WorkspaceDiagnosticReport { items: Vec::new() },
                                    ))
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(workspace_requests.load(atomic::Ordering::Acquire), 1);

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let pull_task = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.pull_workspace_diagnostics_once(cx)
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(workspace_requests.load(atomic::Ordering::Acquire), 1);

    first_response_tx.send(()).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        2,
        "a refresh received while a failing pull was in flight must trigger one follow-up pull after the failure"
    );

    let refreshed = pull_task.await;
    assert!(
        refreshed,
        "the waiter must be resolved by the follow-up pull"
    );
}

#[gpui::test]
async fn test_cross_buffer_pull_respects_inter_file_dependencies(cx: &mut gpui::TestAppContext) {
    for inter_file_dependencies in [false, true] {
        let pulled_uris = Arc::new(Mutex::new(Vec::new()));
        let (project, mut fake_servers) =
            diagnostics_pull_project(
                cx,
                json!({ "a.rs": "one two three", "b.rs": "four five six" }),
                DiagnosticsPullServer {
                    identifier: "test-inter-file-deps",
                    inter_file_dependencies,
                    workspace_diagnostics: false,
                    initializer: Some(Box::new({
                        let pulled_uris = pulled_uris.clone();
                        move |fake_server| {
                            fake_server
                            .set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>({
                                let pulled_uris = pulled_uris.clone();
                                move |params, _| {
                                    pulled_uris.lock().push(params.text_document.uri);
                                    async move {
                                        Ok(lsp::DocumentDiagnosticReportResult::Report(
                                            lsp::DocumentDiagnosticReport::Full(
                                                lsp::RelatedFullDocumentDiagnosticReport {
                                                    related_documents: None,
                                                    full_document_diagnostic_report:
                                                        lsp::FullDocumentDiagnosticReport {
                                                            result_id: None,
                                                            items: Vec::new(),
                                                        },
                                                },
                                            ),
                                        ))
                                    }
                                }
                            });
                        }
                    })),
                },
            )
            .await;

        let (buffer_a, _handle_a) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
            })
            .await
            .unwrap();
        let (_buffer_b, _handle_b) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/dir/b.rs"), cx)
            })
            .await
            .unwrap();

        let _fake_server = fake_servers.next().await.unwrap();
        cx.executor().run_until_parked();
        pulled_uris.lock().clear();

        let buffer_a_id = buffer_a.read_with(cx, |buffer, _| buffer.remote_id());
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.pull_document_diagnostics_for_buffer_edit(buffer_a_id, cx);
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.executor().run_until_parked();

        let cross_buffer_pulls = pulled_uris
            .lock()
            .drain(..)
            .filter(|uri| *uri == lsp::Uri::from_file_path(path!("/dir/b.rs")).unwrap())
            .count();
        if inter_file_dependencies {
            assert_eq!(
                cross_buffer_pulls, 1,
                "an edit must re-pull other open buffers when the server declares inter file dependencies"
            );
        } else {
            assert_eq!(
                cross_buffer_pulls, 0,
                "an edit must not re-pull other open buffers when the server declares no inter file dependencies"
            );
        }
    }
}

#[gpui::test]
async fn test_workspace_diagnostics_repulled_after_server_closes_request(
    cx: &mut gpui::TestAppContext,
) {
    let workspace_requests = Arc::new(atomic::AtomicUsize::new(0));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-ws-repull-on-close",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let workspace_requests = workspace_requests.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>({
                            let workspace_requests = workspace_requests.clone();
                            move |_, _| {
                                workspace_requests.fetch_add(1, atomic::Ordering::Release);
                                async move {
                                    Ok(lsp::WorkspaceDiagnosticReportResult::Report(
                                        lsp::WorkspaceDiagnosticReport { items: Vec::new() },
                                    ))
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.executor().run_until_parked();
    assert_eq!(workspace_requests.load(atomic::Ordering::Acquire), 1);

    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        1,
        "the client must not re-pull before the repull delay elapses"
    );

    cx.executor().advance_clock(Duration::from_millis(1500));
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        2,
        "the client must re-trigger the workspace pull after the server closes the request"
    );

    cx.executor().advance_clock(Duration::from_millis(2500));
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        3,
        "the client must keep re-triggering the workspace pull after every completion"
    );
}

#[gpui::test]
async fn test_document_diagnostics_content_modified_is_suppressed(cx: &mut gpui::TestAppContext) {
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-doc-content-modified",
            inter_file_dependencies: false,
            workspace_diagnostics: false,
            initializer: Some(Box::new(move |fake_server| {
                fake_server.set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>(
                    move |_, _| async move {
                        Err(anyhow::Error::new(lsp::ResponseError::new(
                            lsp::ResponseErrorCode::ContentModified,
                            "content changed meanwhile",
                        )))
                    },
                );
            })),
        },
    )
    .await;

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let pull_task = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.pull_diagnostics_for_buffer(buffer, cx)
    });
    cx.executor().run_until_parked();
    pull_task
        .await
        .expect("ContentModified pull failures must be suppressed instead of surfaced");
}

#[gpui::test]
async fn test_workspace_diagnostics_stale_partial_results_are_ignored(
    cx: &mut gpui::TestAppContext,
) {
    let partial_result_token = Arc::new(Mutex::new(None));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three", "b.rs": "four five six" }),
        DiagnosticsPullServer {
            identifier: "test-ws-stale-progress",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let partial_result_token = partial_result_token.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>({
                            let partial_result_token = partial_result_token.clone();
                            move |params, _| {
                                *partial_result_token.lock() =
                                    params.partial_result_params.partial_result_token;
                                async move {
                                    future::pending::<()>().await;
                                    Err(anyhow::anyhow!("should never respond"))
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();

    let lsp::ProgressToken::String(current_token) = partial_result_token
        .lock()
        .clone()
        .expect("the workspace diagnostics pull should carry a partial result token")
    else {
        panic!("expected a string partial result token");
    };
    let (token_prefix, _) = current_token
        .rsplit_once('/')
        .expect("workspace diagnostic tokens should contain request numbers");
    let stale_token = format!("{token_prefix}/999");

    for token in [
        lsp::NumberOrString::Number(1),
        lsp::NumberOrString::String(stale_token),
    ] {
        fake_server.notify::<lsp::notification::Progress>(lsp::ProgressParams {
            token,
            value: lsp::ProgressParamsValue::WorkspaceDiagnostic(
                lsp::WorkspaceDiagnosticReportResult::Report(lsp::WorkspaceDiagnosticReport {
                    items: vec![lsp::WorkspaceDocumentDiagnosticReport::Full(
                        lsp::WorkspaceFullDocumentDiagnosticReport {
                            uri: lsp::Uri::from_file_path(path!("/dir/b.rs")).unwrap(),
                            version: None,
                            full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport {
                                result_id: Some("stale".to_string()),
                                items: vec![lsp::Diagnostic {
                                    range: lsp::Range::new(
                                        lsp::Position::new(0, 0),
                                        lsp::Position::new(0, 3),
                                    ),
                                    severity: Some(lsp::DiagnosticSeverity::ERROR),
                                    message: lsp::DiagnosticMessage::from("stale error"),
                                    ..lsp::Diagnostic::default()
                                }],
                            },
                        },
                    )],
                }),
            ),
        });
    }
    cx.executor().run_until_parked();
    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary::default(),
            "partial results with tokens of other requests must be ignored"
        );
    });

    fake_server.notify::<lsp::notification::Progress>(lsp::ProgressParams {
        token: lsp::ProgressToken::String(current_token),
        value: lsp::ProgressParamsValue::WorkspaceDiagnostic(
            lsp::WorkspaceDiagnosticReportResult::Report(lsp::WorkspaceDiagnosticReport {
                items: vec![lsp::WorkspaceDocumentDiagnosticReport::Full(
                    lsp::WorkspaceFullDocumentDiagnosticReport {
                        uri: lsp::Uri::from_file_path(path!("/dir/b.rs")).unwrap(),
                        version: None,
                        full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport {
                            result_id: Some("current".to_string()),
                            items: vec![lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 3),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                message: lsp::DiagnosticMessage::from("current error"),
                                ..lsp::Diagnostic::default()
                            }],
                        },
                    },
                )],
            }),
        ),
    });
    cx.executor().run_until_parked();
    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            },
            "partial results with the current request's token must be applied"
        );
    });
}

#[gpui::test]
async fn test_workspace_diagnostics_server_cancellation_retriggers(cx: &mut gpui::TestAppContext) {
    let workspace_requests = Arc::new(atomic::AtomicUsize::new(0));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-ws-server-cancel",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let workspace_requests = workspace_requests.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>({
                            let workspace_requests = workspace_requests.clone();
                            move |_, _| {
                                let requests_received =
                                    workspace_requests.fetch_add(1, atomic::Ordering::Release) + 1;
                                async move {
                                    if requests_received == 1 {
                                        Err(anyhow::Error::new(
                                            lsp::ResponseError::server_cancelled(),
                                        ))
                                    } else {
                                        Ok(lsp::WorkspaceDiagnosticReportResult::Report(
                                            lsp::WorkspaceDiagnosticReport { items: Vec::new() },
                                        ))
                                    }
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.executor().run_until_parked();
    assert_eq!(workspace_requests.load(atomic::Ordering::Acquire), 1);

    cx.executor().advance_clock(Duration::from_secs(3));
    cx.executor().run_until_parked();
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        2,
        "the client must retrigger the workspace pull after the server cancels it with ServerCancelled"
    );
}

#[gpui::test]
async fn test_document_diagnostics_server_cancellation_retriggers(cx: &mut gpui::TestAppContext) {
    let document_requests = Arc::new(atomic::AtomicUsize::new(0));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-doc-server-cancel",
            inter_file_dependencies: false,
            workspace_diagnostics: false,
            initializer: Some(Box::new({
                let document_requests = document_requests.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>({
                            let document_requests = document_requests.clone();
                            move |_, _| {
                                let requests_received =
                                    document_requests.fetch_add(1, atomic::Ordering::Release) + 1;
                                async move {
                                    if requests_received == 1 {
                                        Err(anyhow::Error::new(
                                            lsp::ResponseError::server_cancelled(),
                                        ))
                                    } else {
                                        Ok(lsp::DocumentDiagnosticReportResult::Report(
                                            lsp::DocumentDiagnosticReport::Full(
                                                lsp::RelatedFullDocumentDiagnosticReport {
                                                    related_documents: None,
                                                    full_document_diagnostic_report:
                                                        lsp::FullDocumentDiagnosticReport {
                                                            result_id: None,
                                                            items: vec![lsp::Diagnostic {
                                                                range: lsp::Range::new(
                                                                    lsp::Position::new(0, 0),
                                                                    lsp::Position::new(0, 3),
                                                                ),
                                                                severity: Some(
                                                                    lsp::DiagnosticSeverity::ERROR,
                                                                ),
                                                                message:
                                                                    lsp::DiagnosticMessage::from(
                                                                        "retried error",
                                                                    ),
                                                                ..Default::default()
                                                            }],
                                                        },
                                                },
                                            ),
                                        ))
                                    }
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let pull_task = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.pull_diagnostics_for_buffer(buffer, cx)
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    pull_task.await.unwrap();

    assert_eq!(
        document_requests.load(atomic::Ordering::Acquire),
        2,
        "the client must retrigger the document pull after the server cancels it with ServerCancelled"
    );
    project.update(cx, |project, cx| {
        assert_eq!(
            project.diagnostic_summary(false, cx),
            DiagnosticSummary {
                error_count: 1,
                warning_count: 0,
            },
            "the retried document pull must produce diagnostics"
        );
    });
}

#[gpui::test]
async fn test_workspace_diagnostics_refresh_is_answered_before_pulling(
    cx: &mut gpui::TestAppContext,
) {
    let document_pulls_received = Arc::new(atomic::AtomicUsize::new(0));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-refresh-response-first",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let document_pulls_received = document_pulls_received.clone();
                move |fake_server| {
                    // Simulate a server that cannot answer any diagnostic pulls until its
                    // own workspace/diagnostic/refresh request is answered, e.g. one that
                    // bounds its request concurrency.
                    fake_server
                        .set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>({
                            let document_pulls_received = document_pulls_received.clone();
                            move |_, _| {
                                document_pulls_received.fetch_add(1, atomic::Ordering::Release);
                                async move {
                                    future::pending::<()>().await;
                                    Err(anyhow::anyhow!("should never respond"))
                                }
                            }
                        });
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>(
                            move |_, _| async move {
                                future::pending::<()>().await;
                                Err(anyhow::anyhow!("should never respond"))
                            },
                        );
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let refresh_response = cx.executor().spawn(async move {
        fake_server
            .request::<lsp::request::WorkspaceDiagnosticRefresh>((), DEFAULT_LSP_REQUEST_TIMEOUT)
            .await
    });
    cx.executor().run_until_parked();

    refresh_response
        .now_or_never()
        .expect("workspace/diagnostic/refresh must be answered without awaiting diagnostic pulls from the same server")
        .into_response()
        .expect("workspace/diagnostic/refresh should succeed");
    assert_eq!(
        document_pulls_received.load(atomic::Ordering::Acquire),
        0,
        "the document diagnostics pull must wait for the cross-buffer pacing delay"
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();
    assert_eq!(
        document_pulls_received.load(atomic::Ordering::Acquire),
        1,
        "the refresh should still trigger a document diagnostics pull for the open buffer"
    );
}

#[gpui::test]
async fn test_workspace_diagnostics_pulls_recover_after_repeated_failures(
    cx: &mut gpui::TestAppContext,
) {
    let healthy = Arc::new(atomic::AtomicBool::new(false));
    let workspace_requests = Arc::new(atomic::AtomicUsize::new(0));
    let (project, mut fake_servers) = diagnostics_pull_project(
        cx,
        json!({ "a.rs": "one two three" }),
        DiagnosticsPullServer {
            identifier: "test-ws-failure-recovery",
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            initializer: Some(Box::new({
                let healthy = healthy.clone();
                let workspace_requests = workspace_requests.clone();
                move |fake_server| {
                    fake_server
                        .set_request_handler::<lsp::request::WorkspaceDiagnosticRequest, _, _>({
                            let healthy = healthy.clone();
                            let workspace_requests = workspace_requests.clone();
                            move |_, _| {
                                workspace_requests.fetch_add(1, atomic::Ordering::Release);
                                let healthy = healthy.load(atomic::Ordering::Acquire);
                                async move {
                                    if healthy {
                                        Ok(lsp::WorkspaceDiagnosticReportResult::Report(
                                            lsp::WorkspaceDiagnosticReport { items: Vec::new() },
                                        ))
                                    } else {
                                        anyhow::bail!("workspace diagnostics failed")
                                    }
                                }
                            }
                        });
                }
            })),
        },
    )
    .await;

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let _fake_server = fake_servers.next().await.unwrap();
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    for _ in 0..60 {
        let pull_task = lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.pull_workspace_diagnostics_once(cx)
        });
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.executor().run_until_parked();
        pull_task.await;
    }

    healthy.store(true, atomic::Ordering::Release);
    let requests_before_recovery = workspace_requests.load(atomic::Ordering::Acquire);
    let pull_task = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.pull_workspace_diagnostics_once(cx)
    });
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.executor().run_until_parked();
    let refreshed = pull_task.await;
    assert!(
        refreshed,
        "workspace diagnostics pulls must recover once the server stops failing"
    );
    assert_eq!(
        workspace_requests.load(atomic::Ordering::Acquire),
        requests_before_recovery + 1,
        "the recovery must send exactly one workspace diagnostics request"
    );
}

#[gpui::test]
async fn test_edits_from_lsp2_with_past_version(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let text = "
        fn a() {
            f1();
        }
        fn b() {
            f2();
        }
        fn c() {
            f3();
        }
    "
    .unindent();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": text.clone(),
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let mut fake_server = fake_servers.next().await.unwrap();
    let lsp_document_version = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await
        .text_document
        .version;

    // Simulate editing the buffer after the language server computes some edits.
    buffer.update(cx, |buffer, cx| {
        buffer.edit(
            [(
                Point::new(0, 0)..Point::new(0, 0),
                "// above first function\n",
            )],
            None,
            cx,
        );
        buffer.edit(
            [(
                Point::new(2, 0)..Point::new(2, 0),
                "    // inside first function\n",
            )],
            None,
            cx,
        );
        buffer.edit(
            [(
                Point::new(6, 4)..Point::new(6, 4),
                "// inside second function ",
            )],
            None,
            cx,
        );

        assert_eq!(
            buffer.text(),
            "
                // above first function
                fn a() {
                    // inside first function
                    f1();
                }
                fn b() {
                    // inside second function f2();
                }
                fn c() {
                    f3();
                }
            "
            .unindent()
        );
    });

    let edits = lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.as_local_mut().unwrap().edits_from_lsp(
                &buffer,
                vec![
                    // replace body of first function
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(3, 0)),
                        new_text: "
                            fn a() {
                                f10();
                            }
                            "
                        .unindent(),
                    },
                    // edit inside second function
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(4, 6), lsp::Position::new(4, 6)),
                        new_text: "00".into(),
                    },
                    // edit inside third function via two distinct edits
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(7, 5), lsp::Position::new(7, 5)),
                        new_text: "4000".into(),
                    },
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(7, 5), lsp::Position::new(7, 6)),
                        new_text: "".into(),
                    },
                ],
                LanguageServerId(0),
                Some(lsp_document_version),
                cx,
            )
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        for (range, new_text) in edits {
            buffer.edit([(range, new_text)], None, cx);
        }
        assert_eq!(
            buffer.text(),
            "
                // above first function
                fn a() {
                    // inside first function
                    f10();
                }
                fn b() {
                    // inside second function f200();
                }
                fn c() {
                    f4000();
                }
                "
            .unindent()
        );
    });
}

#[gpui::test]
async fn test_edits_from_lsp2_with_edits_on_adjacent_lines(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let text = "
        use a::b;
        use a::c;

        fn f() {
            b();
            c();
        }
    "
    .unindent();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": text.clone(),
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    // Simulate the language server sending us a small edit in the form of a very large diff.
    // Rust-analyzer does this when performing a merge-imports code action.
    let edits = lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.as_local_mut().unwrap().edits_from_lsp(
                &buffer,
                [
                    // Replace the first use statement without editing the semicolon.
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 4), lsp::Position::new(0, 8)),
                        new_text: "a::{b, c}".into(),
                    },
                    // Reinsert the remainder of the file between the semicolon and the final
                    // newline of the file.
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 9)),
                        new_text: "\n\n".into(),
                    },
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 9)),
                        new_text: "
                            fn f() {
                                b();
                                c();
                            }"
                        .unindent(),
                    },
                    // Delete everything after the first newline of the file.
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(7, 0)),
                        new_text: "".into(),
                    },
                ],
                LanguageServerId(0),
                None,
                cx,
            )
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        let edits = edits
            .into_iter()
            .map(|(range, text)| {
                (
                    range.start.to_point(buffer)..range.end.to_point(buffer),
                    text,
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            edits,
            [
                (Point::new(0, 4)..Point::new(0, 8), "a::{b, c}".into()),
                (Point::new(1, 0)..Point::new(2, 0), "".into())
            ]
        );

        for (range, new_text) in edits {
            buffer.edit([(range, new_text)], None, cx);
        }
        assert_eq!(
            buffer.text(),
            "
                use a::{b, c};

                fn f() {
                    b();
                    c();
                }
            "
            .unindent()
        );
    });
}

#[gpui::test]
async fn test_edits_from_lsp_with_replacement_followed_by_adjacent_insertion(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let text = "Path()";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": text
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    // Simulate the language server sending us a pair of edits at the same location,
    // with an insertion following a replacement (which violates the LSP spec).
    let edits = lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.as_local_mut().unwrap().edits_from_lsp(
                &buffer,
                [
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 4)),
                        new_text: "Path".into(),
                    },
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 0)),
                        new_text: "from path import Path\n\n\n".into(),
                    },
                ],
                LanguageServerId(0),
                None,
                cx,
            )
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        buffer.edit(edits, None, cx);
        assert_eq!(buffer.text(), "from path import Path\n\n\nPath()")
    });
}

#[gpui::test]
async fn test_on_type_format_newline_skips_replies_converted_before_buffer_changed(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let indent_reply = || Vec::from([lsp_edit((1, 0), (1, 4), "        \n")]);
    let cases = [
        (
            "a(\n    \n)\nb(\nx\n)\n",
            Vec::from([Vec::from([
                lsp_edit((1, 0), (2, 0), "\n"),
                lsp_edit((3, 2), (5, 0), "\n    x\n"),
            ])]),
            Some((13, "Q")),
            "a(\n    \n)\nb(\nQx\n)\n",
        ),
        (
            "a(\n    \n)\n",
            Vec::from([indent_reply(), indent_reply()]),
            None,
            "a(\n        \n\n)\n",
        ),
    ];
    let mut tree = serde_json::Map::new();
    for (ix, (text, ..)) in cases.iter().enumerate() {
        tree.insert(format!("{ix}.rs"), json!(text));
    }
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), serde_json::Value::Object(tree))
        .await;
    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    let mut fake_server = None;
    for (ix, (_, replies, typed, expected_text)) in cases.into_iter().enumerate() {
        let (buffer, _handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(
                    Path::new(path!("/dir")).join(format!("{ix}.rs")),
                    cx,
                )
            })
            .await
            .unwrap();
        if fake_server.is_none() {
            fake_server = fake_servers.next().await;
        }
        cx.executor().run_until_parked();
        let server_id = fake_server.as_ref().unwrap().server.server_id();
        let (adapter, server) = lsp_store.read_with(cx, |lsp_store, _| {
            (
                lsp_store.language_server_adapter_for_id(server_id).unwrap(),
                lsp_store.language_server_for_id(server_id).unwrap(),
            )
        });

        let mut async_cxs = replies.iter().map(|_| cx.to_async()).collect::<Vec<_>>();
        let mut transactions = replies
            .into_iter()
            .zip(&mut async_cxs)
            .map(|(lsp_edits, async_cx)| {
                Box::pin(project::lsp_store::LocalLspStore::deserialize_text_edits(
                    lsp_store.clone(),
                    buffer.clone(),
                    lsp_edits,
                    true,
                    Some(PointUtf16::new(1, 4)),
                    adapter.clone(),
                    server.clone(),
                    async_cx,
                ))
            })
            .collect::<Vec<_>>();
        for transaction in &mut transactions {
            assert!(transaction.as_mut().now_or_never().is_none());
        }
        if let Some((offset, text)) = typed {
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(offset..offset, text)], None, cx)
            });
        }
        for transaction in transactions {
            transaction.await.unwrap();
        }
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(buffer.text(), expected_text);
        });
    }
}

#[gpui::test]
async fn test_on_type_format_newline_preserves_blank_line_indent(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let cases = [
        (
            "f(\n  ˇ  \n  x)\n",
            Vec::from([lsp_edit((1, 2), (1, 4), ""), lsp_edit((2, 0), (2, 2), "")]),
            "f(\n  ˇ\nx)\n",
        ),
        (
            "        Foo(\n            \n            ˇ\n        )\n",
            Vec::from([lsp_edit((0, 12), (3, 8), "\n                \n        ")]),
            "        Foo(\n                ˇ\n        )\n",
        ),
        (
            "    \n    ˇ\n\n",
            Vec::from([lsp_edit((0, 0), (0, 4), ""), lsp_edit((0, 4), (1, 0), "")]),
            "    ˇ\n\n",
        ),
        (
            "{\n    foo();\n    \n        ˇ\n\n}\n",
            Vec::from([lsp_edit((1, 10), (5, 0), "\n    \n\n")]),
            "{\n    foo();\n    \nˇ\n}\n",
        ),
        (
            "\n    ˇ\n{\n    };\n",
            Vec::from([
                lsp_edit((0, 0), (0, 0), "\n{\n"),
                lsp_edit((1, 0), (1, 4), ""),
                lsp_edit((2, 0), (3, 0), ""),
            ]),
            "\n{\n\n\n    };\n",
        ),
        (
            "a(\n    ˇ\n)\n",
            Vec::from([lsp_edit((1, 0), (1, 4), "        \n")]),
            "a(\n        ˇ\n\n)\n",
        ),
        (
            "        Foo(\n            \n            ˇ\n        )\n",
            Vec::from([lsp_edit((0, 12), (3, 8), "\n\n        ")]),
            "        Foo(\n            ˇ\n        )\n",
        ),
        (
            "a(\n    ˇ\n    \n    \n)\n",
            Vec::from([lsp_edit((0, 0), (5, 0), "a(\n\n    \n\n)\n")]),
            "a(\n    ˇ\n    \n\n)\n",
        ),
        (
            "😀(  \n    ˇ\n)\n",
            Vec::from([lsp_edit((0, 3), (2, 0), "\n\n")]),
            "😀(\n    ˇ\n)\n",
        ),
        (
            "namespace a { \n    ˇ    \n}\n",
            Vec::from([
                lsp_edit((0, 13), (1, 4), "\n"),
                lsp_edit((1, 4), (1, 8), ""),
            ]),
            "namespace a {\n    ˇ\n}\n",
        ),
        (
            "f(\n\n    ˇ\n\n)\n",
            Vec::from([lsp_edit((1, 0), (2, 0), ""), lsp_edit((2, 0), (3, 0), "\n")]),
            "f(\n    ˇ\n\n)\n",
        ),
        (
            "f(\n\n    ˇ\n\n)\n",
            Vec::from([lsp_edit((1, 0), (2, 0), ""), lsp_edit((2, 0), (2, 4), "")]),
            "f(\n    ˇ\n\n)\n",
        ),
        (
            "a(\n    ˇ\n)\n",
            Vec::from([lsp_edit((1, 4), (1, 4), "\n")]),
            "a(\n    \nˇ\n)\n",
        ),
        (
            "def foo\n  ˇ\n",
            Vec::from([lsp_edit((1, 0), (2, 0), "\nend\n")]),
            "def foo\n\nend\n",
        ),
        (
            "a(\n  ˇ\n)\n",
            Vec::from([lsp_edit((1, 2), (2, 0), "  \n  \n")]),
            "a(\n    ˇ\n  \n)\n",
        ),
        (
            "a(\n    ˇ  \n)\n",
            Vec::from([lsp_edit((1, 0), (1, 5), "\n"), lsp_edit((1, 5), (1, 6), "")]),
            "a(\n\n    ˇ\n)\n",
        ),
        (
            "f(\nˇ    \n)\n",
            Vec::from([
                lsp_edit((0, 2), (1, 0), "\n    "),
                lsp_edit((1, 0), (1, 4), ""),
            ]),
            "f(\nˇ    \n)\n",
        ),
        (
            "int f() {\n  ˇ\n  }\n",
            Vec::from([lsp_edit((1, 2), (1, 2), "  "), lsp_edit((2, 0), (2, 2), "")]),
            "int f() {\n    ˇ\n}\n",
        ),
        (
            "foo(\n    ˇ\n)\n",
            Vec::from([lsp_edit((0, 4), (2, 0), "\n\n        \n")]),
            "foo(\n\n        ˇ\n)\n",
        ),
        (
            "a(\n  ˇ\n ",
            Vec::from([
                lsp_edit((0, 2), (2, 1), "\n"),
                lsp_edit((3, 0), (3, 0), "\n"),
            ]),
            "a(\n\n\n",
        ),
        (
            "f(\n    ˇ\n)\n",
            Vec::from([lsp_edit((0, 0), (2, 0), "f(\n\n")]),
            "f(\n    ˇ\n)\n",
        ),
        (
            "f(\n    ˇ\n)\n",
            Vec::from([
                lsp_edit((0, 0), (1, 0), "f(\n\n"),
                lsp_edit((1, 0), (2, 0), ""),
            ]),
            "f(\n    ˇ\n)\n",
        ),
        (
            "a(\n    ˇ\n)\n",
            Vec::from([lsp_edit((0, 2), (2, 0), "\n\n")]),
            "a(\n    ˇ\n)\n",
        ),
        (
            "a(\n    ˇ\n)\n",
            Vec::from([
                lsp_edit((0, 2), (1, 2), ""),
                lsp_edit((1, 2), (2, 0), "\n\n"),
            ]),
            "a(\n    ˇ\n)\n",
        ),
        (
            "\n{\n\n\n ˇ\n",
            Vec::from([
                lsp_edit((0, 0), (3, 0), "{\n"),
                lsp_edit((4, 0), (5, 0), " \n  \n"),
            ]),
            "{\n\n ˇ\n  \n",
        ),
        (
            "a(\n\n    ˇ\n\n)\n",
            Vec::from([lsp_edit((0, 2), (4, 0), "\n\n\n")]),
            "a(\n\n    ˇ\n)\n",
        ),
        (
            "a(\n    ˇ\n)\nb(\n  x\n)\n",
            Vec::from([
                lsp_edit((1, 0), (2, 0), "\n"),
                lsp_edit((3, 2), (5, 0), "\n x\n"),
            ]),
            "a(\n    ˇ\n)\nb(\n x\n)\n",
        ),
        (
            "void f(){\na();\na();\na();\na();\na();\na();\na();\na();\n    ˇ\n}\n",
            Vec::from([lsp_edit(
                (0, 0),
                (11, 0),
                "void f() {\n    a();\n    a();\n    a();\n    a();\n    a();\n    a();\n    a();\n    a();\n\n}\n",
            )]),
            "void f() {\n    a();\n    a();\n    a();\n    a();\n    a();\n    a();\n    a();\n    a();\n    ˇ\n}\n",
        ),
    ];

    let mut tree = serde_json::Map::new();
    for (ix, (marked_text, ..)) in cases.iter().enumerate() {
        tree.insert(
            format!("{ix}.rs"),
            json!(marked_text_offsets(marked_text).0),
        );
    }
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), serde_json::Value::Object(tree))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                document_on_type_formatting_provider: Some(lsp::DocumentOnTypeFormattingOptions {
                    first_trigger_character: String::from("\n"),
                    more_trigger_character: None,
                }),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let mut fake_server = None;
    for (ix, (marked_text, lsp_edits, expected_marked_text)) in cases.into_iter().enumerate() {
        let (buffer, _handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(
                    Path::new(path!("/dir")).join(format!("{ix}.rs")),
                    cx,
                )
            })
            .await
            .unwrap();
        if fake_server.is_none() {
            fake_server = fake_servers.next().await;
        }
        cx.executor().run_until_parked();

        let cursor_offset = marked_text_offsets(marked_text).1[0];
        let (cursor, cursor_point, untouched_code) = buffer.read_with(cx, |buffer, _| {
            let edited_ranges = lsp_edits
                .iter()
                .map(|edit| {
                    let point = |position: lsp::Position| {
                        buffer.clip_point_utf16(
                            Unclipped(PointUtf16::new(position.line, position.character)),
                            Bias::Left,
                        )
                    };
                    buffer.point_utf16_to_offset(point(edit.range.start))
                        ..buffer.point_utf16_to_offset(point(edit.range.end))
                })
                .collect::<Vec<_>>();
            let untouched_code = buffer
                .text()
                .char_indices()
                .filter(|(offset, ch)| {
                    !ch.is_whitespace() && !edited_ranges.iter().any(|range| range.contains(offset))
                })
                .map(|(offset, ch)| {
                    let end = offset + ch.len_utf8();
                    let line_end = (buffer.chars_at(end).next() == Some('\n')
                        && edited_ranges.iter().zip(&lsp_edits).all(|(range, edit)| {
                            range.start != end
                                || !range.is_empty() && edit.new_text.starts_with('\n')
                        }))
                    .then(|| buffer.anchor_after(end));
                    (buffer.anchor_after(offset), line_end, ch)
                })
                .collect::<Vec<_>>();
            (
                buffer.anchor_after(cursor_offset),
                buffer.offset_to_point(cursor_offset),
                untouched_code,
            )
        });
        let _requests = fake_server
            .as_ref()
            .unwrap()
            .set_request_handler::<lsp::request::OnTypeFormatting, _, _>(move |params, _| {
                assert_eq!(
                    params.text_document_position.position,
                    lsp::Position::new(cursor_point.row, cursor_point.column)
                );
                let lsp_edits = lsp_edits.clone();
                async move { Ok(Some(lsp_edits)) }
            });
        project
            .update(cx, |project, cx| {
                project.on_type_format(buffer.clone(), cursor_offset, String::from("\n"), true, cx)
            })
            .unwrap()
            .await
            .unwrap();

        let (expected_text, expected_cursor) = marked_text_offsets(expected_marked_text);
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(buffer.text(), expected_text, "case {marked_text:?}");
            if let Some(expected_cursor) = expected_cursor.first() {
                assert_eq!(
                    cursor.to_offset(buffer),
                    *expected_cursor,
                    "cursor for case {marked_text:?}"
                );
            }
            for (anchor, line_end, ch) in &untouched_code {
                assert_eq!(
                    buffer.chars_at(anchor.to_offset(buffer)).next(),
                    Some(*ch),
                    "untouched code for case {marked_text:?}"
                );
                if let Some(line_end) = line_end {
                    assert_eq!(
                        buffer.reversed_chars_at(line_end.to_offset(buffer)).next(),
                        Some(*ch),
                        "line end after untouched code for case {marked_text:?}"
                    );
                }
            }
        });
    }
}

#[gpui::test]
async fn test_invalid_edits_from_lsp2(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let text = "
        use a::b;
        use a::c;

        fn f() {
            b();
            c();
        }
    "
    .unindent();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": text.clone(),
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    // Simulate the language server sending us edits in a non-ordered fashion,
    // with ranges sometimes being inverted or pointing to invalid locations.
    let edits = lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.as_local_mut().unwrap().edits_from_lsp(
                &buffer,
                [
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 9)),
                        new_text: "\n\n".into(),
                    },
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 8), lsp::Position::new(0, 4)),
                        new_text: "a::{b, c}".into(),
                    },
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(99, 0)),
                        new_text: "".into(),
                    },
                    lsp::TextEdit {
                        range: lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 9)),
                        new_text: "
                            fn f() {
                                b();
                                c();
                            }"
                        .unindent(),
                    },
                ],
                LanguageServerId(0),
                None,
                cx,
            )
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        let edits = edits
            .into_iter()
            .map(|(range, text)| {
                (
                    range.start.to_point(buffer)..range.end.to_point(buffer),
                    text,
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            edits,
            [
                (Point::new(0, 4)..Point::new(0, 8), "a::{b, c}".into()),
                (Point::new(1, 0)..Point::new(2, 0), "".into())
            ]
        );

        for (range, new_text) in edits {
            buffer.edit([(range, new_text)], None, cx);
        }
        assert_eq!(
            buffer.text(),
            "
                use a::{b, c};

                fn f() {
                    b();
                    c();
                }
            "
            .unindent()
        );
    });
}

fn chunks_with_diagnostics<T: ToOffset + ToPoint>(
    buffer: &Buffer,
    range: Range<T>,
) -> Vec<(String, Option<DiagnosticSeverity>)> {
    let mut chunks: Vec<(String, Option<DiagnosticSeverity>)> = Vec::new();
    for chunk in buffer.snapshot().chunks(
        range,
        LanguageAwareStyling {
            tree_sitter: true,
            diagnostics: true,
        },
    ) {
        if chunks
            .last()
            .is_some_and(|prev_chunk| prev_chunk.1 == chunk.diagnostic_severity)
        {
            chunks.last_mut().unwrap().0.push_str(chunk.text);
        } else {
            chunks.push((chunk.text.to_string(), chunk.diagnostic_severity));
        }
    }
    chunks
}

#[gpui::test]
async fn test_edits_from_lsp_with_crlf_line_endings(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let text = "
        fn a() {}
        fn b() {}
        fn c() {}
    "
    .unindent();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": text.clone(),
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    // Simulate the language server sending us a whole-document edit that uses
    // CRLF line endings. FsAutoComplete does this when formatting via Fantomas
    // on Windows. The buffer's text is always LF-normalized, so the differing
    // line endings must not be treated as changes; otherwise the entire buffer
    // is replaced and cursor positions are lost.
    let edits = lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.as_local_mut().unwrap().edits_from_lsp(
                &buffer,
                [lsp::TextEdit {
                    range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(3, 0)),
                    new_text: "fn a() {}\r\nfn b() {}\r\nfn c() {}\r\n".into(),
                }],
                LanguageServerId(0),
                None,
                cx,
            )
        })
        .await
        .unwrap();
    assert!(edits.is_empty(), "expected no edits, got {edits:?}");

    // The same whole-document CRLF edit, but with an actual change on one
    // line, must produce an edit for just that change.
    let edits = lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.as_local_mut().unwrap().edits_from_lsp(
                &buffer,
                [lsp::TextEdit {
                    range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(3, 0)),
                    new_text: "fn a() {}\r\nfn b(x: u32) {}\r\nfn c() {}\r\n".into(),
                }],
                LanguageServerId(0),
                None,
                cx,
            )
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        let edits = edits
            .into_iter()
            .map(|(range, text)| {
                (
                    range.start.to_point(buffer)..range.end.to_point(buffer),
                    text,
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            edits,
            [(Point::new(1, 5)..Point::new(1, 5), "x: u32".into())]
        );

        for (range, new_text) in edits {
            buffer.edit([(range, new_text)], None, cx);
        }
        assert_eq!(
            buffer.text(),
            "
                fn a() {}
                fn b(x: u32) {}
                fn c() {}
            "
            .unindent()
        );
    });
}

#[gpui::test]
async fn test_lsp_server_document_matches_buffer_line_endings(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    fn offset_of(document: &str, position: lsp::Position) -> usize {
        let mut offset = 0;
        for _ in 0..position.line {
            offset += document[offset..]
                .find('\n')
                .map(|newline_offset| newline_offset + 1)
                .unwrap_or_else(|| document.len() - offset);
        }
        offset + position.character as usize
    }

    let crlf_content = "fn main() {\r\n    let a = 5;\r\n    let b = 6;\r\n}\r\n";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": crlf_content }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let server_document = Arc::new(Mutex::new(String::new()));
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                ..Default::default()
            },
            initializer: Some({
                let server_document = server_document.clone();
                Box::new(move |fake_server| {
                    fake_server.handle_notification::<lsp::notification::DidOpenTextDocument, _>({
                        let server_document = server_document.clone();
                        move |params, _| {
                            *server_document.lock() = params.text_document.text;
                        }
                    });
                    fake_server.handle_notification::<lsp::notification::DidChangeTextDocument, _>(
                        {
                            let server_document = server_document.clone();
                            move |params, _| {
                                let mut document = server_document.lock();
                                for change in params.content_changes {
                                    match change.range {
                                        Some(range) => {
                                            let start = offset_of(&document, range.start);
                                            let end = offset_of(&document, range.end);
                                            document.replace_range(start..end, &change.text);
                                        }
                                        None => *document = change.text,
                                    }
                                }
                            }
                        },
                    );
                })
            }),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _lsp_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let _fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    assert_eq!(
        server_document.lock().as_str(),
        crlf_content,
        "DidOpenTextDocument should carry the buffer's CRLF line endings",
    );

    buffer.update(cx, |buffer, cx| {
        buffer.edit(
            [(Point::new(1, 14)..Point::new(1, 14), "\n    let a2 = 55;")],
            None,
            cx,
        );
    });
    cx.executor().run_until_parked();

    assert_eq!(
        server_document.lock().as_str(),
        "fn main() {\r\n    let a = 5;\r\n    let a2 = 55;\r\n    let b = 6;\r\n}\r\n",
        "incremental DidChangeTextDocument should carry the buffer's CRLF line endings",
    );

    buffer.update(cx, |buffer, cx| {
        buffer.set_line_ending(LineEnding::Unix, cx);
    });
    cx.executor().run_until_parked();

    assert_eq!(
        server_document.lock().as_str(),
        "fn main() {\n    let a = 5;\n    let a2 = 55;\n    let b = 6;\n}\n",
        "a line ending change should resync the whole document with the new line endings",
    );

    buffer.update(cx, |buffer, cx| {
        buffer.edit(
            [(Point::new(3, 14)..Point::new(3, 14), "\n    let c = 7;")],
            None,
            cx,
        );
    });
    cx.executor().run_until_parked();

    assert_eq!(
        server_document.lock().as_str(),
        "fn main() {\n    let a = 5;\n    let a2 = 55;\n    let b = 6;\n    let c = 7;\n}\n",
        "incremental DidChangeTextDocument should carry the buffer's LF line endings after the change",
    );

    buffer.update(cx, |buffer, cx| {
        buffer.set_line_ending(LineEnding::Windows, cx);
    });
    cx.executor().run_until_parked();

    assert_eq!(
        server_document.lock().as_str(),
        "fn main() {\r\n    let a = 5;\r\n    let a2 = 55;\r\n    let b = 6;\r\n    let c = 7;\r\n}\r\n",
        "switching back to CRLF should resync the whole document with CRLF line endings",
    );
}

#[gpui::test]
async fn test_references_status_keeps_numeric_server_progress(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "fn a() {}" }))
        .await;
    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let server_tokens = (0..16).collect::<Vec<i32>>();
    for token in &server_tokens {
        fake_server
            .request::<lsp::request::WorkDoneProgressCreate>(
                lsp::WorkDoneProgressCreateParams {
                    token: lsp::ProgressToken::Number(*token),
                },
                DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await
            .into_response()
            .unwrap();
        fake_server.notify::<lsp::notification::Progress>(lsp::ProgressParams {
            token: lsp::ProgressToken::Number(*token),
            value: lsp::ProgressParamsValue::WorkDone(lsp::WorkDoneProgress::Begin(
                lsp::WorkDoneProgressBegin::default(),
            )),
        });
    }
    cx.executor().run_until_parked();

    fake_server.set_request_handler::<lsp::request::References, _, _>(|_, _| async move {
        Ok(Some(Vec::new()))
    });
    project
        .update(cx, |project, cx| project.references(&buffer, 0, cx))
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let pending_work = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .flat_map(|(_, status)| status.pending_work.keys().cloned())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        pending_work,
        server_tokens
            .into_iter()
            .map(ProgressToken::Number)
            .collect::<Vec<_>>(),
        "finishing a references request should keep the server's own progress"
    );
}

#[gpui::test(iterations = 10)]
async fn test_definition(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": "const fn a() { A }",
            "b.rs": "const y: i32 = crate::a()",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir/b.rs").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/b.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server.set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
        let params = params.text_document_position_params;
        assert_eq!(
            params.text_document.uri.to_file_path().unwrap(),
            Path::new(path!("/dir/b.rs")),
        );
        assert_eq!(params.position, lsp::Position::new(0, 22));

        Ok(Some(lsp::GotoDefinitionResponse::Scalar(
            lsp::Location::new(
                lsp::Uri::from_file_path(path!("/dir/a.rs")).unwrap(),
                lsp::Range::new(lsp::Position::new(0, 9), lsp::Position::new(0, 10)),
            ),
        )))
    });
    let mut definitions = project
        .update(cx, |project, cx| project.definitions(&buffer, 22, cx))
        .await
        .unwrap()
        .unwrap();

    // Assert no new language server started
    cx.executor().run_until_parked();
    assert!(fake_servers.try_recv().is_err());

    assert_eq!(definitions.len(), 1);
    let definition = definitions.pop().unwrap();
    cx.update(|cx| {
        let target_buffer = definition.target.buffer.read(cx);
        assert_eq!(
            target_buffer
                .file()
                .unwrap()
                .as_local()
                .unwrap()
                .abs_path(cx),
            Path::new(path!("/dir/a.rs")),
        );
        assert_eq!(definition.target.range.to_offset(target_buffer), 9..10);
        assert_eq!(
            list_worktrees(&project, cx),
            [
                (path!("/dir/b.rs").as_ref(), true),
                (path!("/dir/a.rs").as_ref(), false),
            ],
        );

        drop(definition);
    });
    cx.update(|cx| {
        assert_eq!(
            list_worktrees(&project, cx),
            [(path!("/dir/b.rs").as_ref(), true)]
        );
    });

    fn list_worktrees<'a>(project: &'a Entity<Project>, cx: &'a App) -> Vec<(&'a Path, bool)> {
        project
            .read(cx)
            .worktrees(cx)
            .map(|worktree| {
                let worktree = worktree.read(cx);
                (
                    worktree.as_local().unwrap().abs_path().as_ref(),
                    worktree.is_visible(),
                )
            })
            .collect::<Vec<_>>()
    }
}

#[gpui::test]
async fn test_completion_context_uses_target_server_triggers(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    for dynamic in [false, true] {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), json!({ "a.ts": "a" })).await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let language_registry = project.read_with(cx, |project, _| project.languages().clone());
        language_registry.add(typescript_lang());
        let mut servers = Vec::new();
        for (name, triggers) in [
            (
                "typescript",
                if dynamic {
                    None
                } else {
                    Some(vec![".".into()])
                },
            ),
            ("emmet", Some(vec!["a".into()])),
            ("no-triggers", None),
        ] {
            servers.push(language_registry.register_fake_lsp(
                "TypeScript",
                FakeLspAdapter {
                    name,
                    capabilities: lsp::ServerCapabilities {
                        completion_provider: if dynamic && name == "typescript" {
                            None
                        } else {
                            Some(lsp::CompletionOptions {
                                trigger_characters: triggers,
                                ..Default::default()
                            })
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ));
        }

        let (buffer, _handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
            })
            .await
            .unwrap();
        let mut fake_servers = Vec::new();
        for server in &mut servers {
            fake_servers.push(server.next().await.unwrap());
        }
        cx.run_until_parked();

        if dynamic {
            fake_servers[0]
                .request::<lsp::request::RegisterCapability>(
                    lsp::RegistrationParams {
                        registrations: vec![lsp::Registration {
                            id: "completion".into(),
                            method: "textDocument/completion".into(),
                            register_options: Some(json!({
                                "documentSelector": [{ "language": "typescript", "scheme": "file" }],
                                "triggerCharacters": ["."]
                            })),
                        }],
                    },
                    DEFAULT_LSP_REQUEST_TIMEOUT,
                )
                .await
                .into_response()
                .unwrap();
            cx.run_until_parked();
        }

        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
            BTreeSet::from([".".into(), "a".into()])
        );
        let contexts = Arc::new(Mutex::new(HashMap::default()));
        let _handlers = fake_servers
            .iter()
            .enumerate()
            .map(|(index, server)| {
                let contexts = contexts.clone();
                server.set_request_handler::<lsp::request::Completion, _, _>(move |params, _| {
                    contexts.lock().insert(index, params.context.unwrap());
                    async move {
                        Ok(Some(lsp::CompletionResponse::Array(vec![
                            lsp::CompletionItem {
                                label: "available".into(),
                                ..Default::default()
                            },
                        ])))
                    }
                })
            })
            .collect::<Vec<_>>();

        for (kind, trigger) in [
            (lsp::CompletionTriggerKind::TRIGGER_CHARACTER, Some("a")),
            (lsp::CompletionTriggerKind::TRIGGER_CHARACTER, Some(".")),
            (lsp::CompletionTriggerKind::TRIGGER_CHARACTER, Some("!")),
            (lsp::CompletionTriggerKind::INVOKED, None),
            (
                lsp::CompletionTriggerKind::TRIGGER_FOR_INCOMPLETE_COMPLETIONS,
                None,
            ),
        ] {
            contexts.lock().clear();
            let context = lsp::CompletionContext {
                trigger_kind: kind,
                trigger_character: trigger.map(str::to_string),
            };
            let responses = project
                .update(cx, |project, cx| {
                    project.completions(&buffer, 1, context.clone(), cx)
                })
                .await
                .unwrap();
            assert_eq!(responses.len(), 3);
            assert!(
                responses
                    .iter()
                    .all(|response| response.completions.len() == 1)
            );

            let contexts = contexts.lock();
            assert_eq!(contexts.len(), 3);
            for (index, own_trigger) in [Some("."), Some("a"), None].into_iter().enumerate() {
                let expected = if kind == lsp::CompletionTriggerKind::TRIGGER_CHARACTER
                    && trigger != own_trigger
                {
                    DEFAULT_COMPLETION_CONTEXT
                } else {
                    context.clone()
                };
                assert_eq!(contexts[&index], expected);
            }
        }
    }
}

#[gpui::test]
async fn test_completion_context_survives_stale_trigger_replay(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.ts": "a." })).await;
    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let [mut primary_servers, mut secondary_servers] =
        [("typescript", ":"), ("emmet", ".")].map(|(name, trigger)| {
            language_registry.register_fake_lsp(
                "TypeScript",
                FakeLspAdapter {
                    name,
                    capabilities: lsp::ServerCapabilities {
                        completion_provider: Some(lsp::CompletionOptions {
                            trigger_characters: Some(vec![trigger.to_string()]),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
        });
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .expect("open buffer with both language servers");
    let primary_server = primary_servers.next().await.expect("start primary server");
    let secondary_server = secondary_servers
        .next()
        .await
        .expect("start secondary server");
    cx.run_until_parked();

    let old_version = buffer.read_with(cx, |buffer, _| buffer.version());
    let stale_operations = buffer
        .read_with(cx, |buffer, cx| buffer.serialize_ops(Some(old_version), cx))
        .await
        .into_iter()
        .map(language::proto::deserialize_operation)
        .collect::<Result<Vec<_>>>()
        .expect("deserialize the collaborator's old buffer state");

    primary_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "additional-completion-trigger".into(),
                    method: "textDocument/completion".into(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "typescript", "scheme": "file" }],
                        "triggerCharacters": ["."]
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .expect("register an additional trigger on the primary server");
    cx.run_until_parked();

    let contexts = Arc::new(Mutex::new(HashMap::default()));
    let primary_server_id = primary_server.server.server_id();
    let secondary_server_id = secondary_server.server.server_id();
    let _handlers = [primary_server, secondary_server].map(|server| {
        let contexts = contexts.clone();
        let server_id = server.server.server_id();
        server.set_request_handler::<lsp::request::Completion, _, _>(move |params, _| {
            contexts.lock().insert(server_id, params.context);
            async move { Ok(Some(lsp::CompletionResponse::Array(Vec::new()))) }
        })
    });
    let context = lsp::CompletionContext {
        trigger_kind: lsp::CompletionTriggerKind::TRIGGER_CHARACTER,
        trigger_character: Some(".".to_string()),
    };

    for replay_stale_state in [false, true] {
        if replay_stale_state {
            buffer.update(cx, |buffer, cx| {
                buffer.apply_ops(stale_operations.clone(), cx);
            });
        }
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
            BTreeSet::from([":".to_string(), ".".to_string()]),
        );

        contexts.lock().clear();
        project
            .update(cx, |project, cx| {
                project.completions(&buffer, 2, context.clone(), cx)
            })
            .await
            .expect("request completions from both servers");
        let contexts = contexts.lock();
        assert_eq!(contexts.len(), 2);
        assert_eq!(
            contexts.get(&secondary_server_id),
            Some(&Some(context.clone()))
        );
        assert_eq!(
            contexts.get(&primary_server_id),
            Some(&Some(context.clone())),
            "the primary server registered '.', even after stale trigger replay: {replay_stale_state}",
        );
    }
}

#[gpui::test]
async fn test_completions_with_text_edit(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![".".to_string()]),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    // When text_edit exists, it takes precedence over insert_text and label
    let text = "let a = obj.fqn";
    buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
    let completions = project.update(cx, |project, cx| {
        project.completions(&buffer, text.len(), DEFAULT_COMPLETION_CONTEXT, cx)
    });

    fake_server
        .set_request_handler::<lsp::request::Completion, _, _>(|_, _| async {
            Ok(Some(lsp::CompletionResponse::Array(vec![
                lsp::CompletionItem {
                    label: "labelText".into(),
                    insert_text: Some("insertText".into()),
                    text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                        range: lsp::Range::new(
                            lsp::Position::new(0, text.len() as u32 - 3),
                            lsp::Position::new(0, text.len() as u32),
                        ),
                        new_text: "textEditText".into(),
                    })),
                    ..Default::default()
                },
            ])))
        })
        .next()
        .await;

    let completions = completions
        .await
        .unwrap()
        .into_iter()
        .flat_map(|response| response.completions)
        .collect::<Vec<_>>();
    let snapshot = buffer.update(cx, |buffer, _| buffer.snapshot());

    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].new_text, "textEditText");
    assert_eq!(
        completions[0].replace_range.to_offset(&snapshot),
        text.len() - 3..text.len()
    );
}

#[gpui::test]
async fn test_dynamic_completion_registration_honors_document_selector(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let value = foo" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
                    lsp::TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(lsp::TextDocumentSyncKind::FULL),
                        ..lsp::TextDocumentSyncOptions::default()
                    },
                )),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "untitled-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                    register_options: serde_json::to_value(lsp::CompletionRegistrationOptions {
                        text_document_registration_options: lsp::TextDocumentRegistrationOptions {
                            document_selector: Some(vec![lsp::DocumentFilter {
                                language: Some("rust".to_string()),
                                scheme: Some("untitled".to_string()),
                                pattern: None,
                            }]),
                        },
                        completion_options: lsp::CompletionOptions {
                            trigger_characters: Some(vec![".".to_string()]),
                            ..lsp::CompletionOptions::default()
                        },
                    })
                    .ok(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert!(buffer.read_with(cx, |buffer, _| buffer.completion_triggers().is_empty()));

    let completion_contexts = Arc::new(Mutex::new(Vec::new()));
    let _completion_requests = fake_server.set_request_handler::<lsp::request::Completion, _, _>({
        let completion_contexts = completion_contexts.clone();
        move |params, _| {
            completion_contexts.lock().push(params.context.unwrap());
            async move {
                Ok(Some(lsp::CompletionResponse::Array(vec![
                    lsp::CompletionItem {
                        label: "matched".into(),
                        ..Default::default()
                    },
                ])))
            }
        }
    });

    let completions = project
        .update(cx, |project, cx| {
            project.completions(&buffer, 15, DEFAULT_COMPLETION_CONTEXT, cx)
        })
        .await
        .unwrap();
    assert!(completions.is_empty());
    assert!(completion_contexts.lock().is_empty());

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "file-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                    register_options: serde_json::to_value(lsp::CompletionRegistrationOptions {
                        text_document_registration_options: lsp::TextDocumentRegistrationOptions {
                            document_selector: Some(vec![lsp::DocumentFilter {
                                language: Some("rust".to_string()),
                                scheme: Some("file".to_string()),
                                pattern: None,
                            }]),
                        },
                        completion_options: lsp::CompletionOptions {
                            trigger_characters: Some(vec![":".to_string()]),
                            ..lsp::CompletionOptions::default()
                        },
                    })
                    .ok(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
        BTreeSet::from([":".to_string()])
    );

    let colon_context = lsp::CompletionContext {
        trigger_kind: lsp::CompletionTriggerKind::TRIGGER_CHARACTER,
        trigger_character: Some(":".to_string()),
    };
    for (trigger_character, expected_context) in [
        (":", colon_context.clone()),
        (".", DEFAULT_COMPLETION_CONTEXT),
    ] {
        let completions = project
            .update(cx, |project, cx| {
                project.completions(
                    &buffer,
                    15,
                    lsp::CompletionContext {
                        trigger_kind: lsp::CompletionTriggerKind::TRIGGER_CHARACTER,
                        trigger_character: Some(trigger_character.to_string()),
                    },
                    cx,
                )
            })
            .await
            .unwrap()
            .into_iter()
            .flat_map(|response| response.completions)
            .collect::<Vec<_>>();

        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].new_text, "matched");
        assert_eq!(completion_contexts.lock().last(), Some(&expected_context));
    }
    assert_eq!(completion_contexts.lock().len(), 2);

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "second-file-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                    register_options: serde_json::to_value(lsp::CompletionRegistrationOptions {
                        text_document_registration_options: lsp::TextDocumentRegistrationOptions {
                            document_selector: Some(vec![lsp::DocumentFilter {
                                language: Some("rust".to_string()),
                                scheme: Some("file".to_string()),
                                pattern: None,
                            }]),
                        },
                        completion_options: lsp::CompletionOptions {
                            trigger_characters: Some(vec!["!".to_string()]),
                            ..lsp::CompletionOptions::default()
                        },
                    })
                    .ok(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
        BTreeSet::from(["!".to_string(), ":".to_string()])
    );

    fake_server
        .request::<lsp::request::UnregisterCapability>(
            lsp::UnregistrationParams {
                unregisterations: vec![lsp::Unregistration {
                    id: "file-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
        BTreeSet::from(["!".to_string()])
    );
    let completions = project
        .update(cx, |project, cx| {
            project.completions(&buffer, 15, colon_context, cx)
        })
        .await
        .unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(
        completion_contexts.lock().as_slice(),
        &[
            lsp::CompletionContext {
                trigger_kind: lsp::CompletionTriggerKind::TRIGGER_CHARACTER,
                trigger_character: Some(":".to_string()),
            },
            DEFAULT_COMPLETION_CONTEXT,
            DEFAULT_COMPLETION_CONTEXT,
        ]
    );

    fake_server
        .request::<lsp::request::UnregisterCapability>(
            lsp::UnregistrationParams {
                unregisterations: vec![lsp::Unregistration {
                    id: "second-file-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert!(buffer.read_with(cx, |buffer, _| buffer.completion_triggers().is_empty()));
    let completions = project
        .update(cx, |project, cx| {
            project.completions(&buffer, 15, DEFAULT_COMPLETION_CONTEXT, cx)
        })
        .await
        .unwrap();
    assert!(completions.is_empty());
    assert_eq!(completion_contexts.lock().len(), 3);
}

#[gpui::test]
async fn test_dynamic_diagnostic_registrations_honor_their_own_document_selectors(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let value = foo" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
                    lsp::TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(lsp::TextDocumentSyncKind::FULL),
                        ..lsp::TextDocumentSyncOptions::default()
                    },
                )),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let file_diagnostic_requests = Arc::new(atomic::AtomicUsize::new(0));
    let untitled_diagnostic_requests = Arc::new(atomic::AtomicUsize::new(0));
    let _diagnostic_requests = fake_server
        .set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>({
            let file_diagnostic_requests = file_diagnostic_requests.clone();
            let untitled_diagnostic_requests = untitled_diagnostic_requests.clone();
            move |params, _| {
                match params.identifier.as_deref() {
                    Some("file") => {
                        file_diagnostic_requests.fetch_add(1, atomic::Ordering::SeqCst);
                    }
                    Some("untitled") => {
                        untitled_diagnostic_requests.fetch_add(1, atomic::Ordering::SeqCst);
                    }
                    identifier => panic!("unexpected diagnostic identifier: {identifier:?}"),
                }
                async {
                    Ok(lsp::DocumentDiagnosticReportResult::Report(
                        lsp::DocumentDiagnosticReport::Full(
                            lsp::RelatedFullDocumentDiagnosticReport {
                                related_documents: None,
                                full_document_diagnostic_report:
                                    lsp::FullDocumentDiagnosticReport {
                                        result_id: None,
                                        items: Vec::new(),
                                    },
                            },
                        ),
                    ))
                }
            }
        });

    let diagnostic_registration = |identifier: &str, scheme: &str| {
        serde_json::to_value(lsp::DiagnosticRegistrationOptions {
            text_document_registration_options: lsp::TextDocumentRegistrationOptions {
                document_selector: Some(vec![lsp::DocumentFilter {
                    language: Some("rust".to_string()),
                    scheme: Some(scheme.to_string()),
                    pattern: None,
                }]),
            },
            diagnostic_options: lsp::DiagnosticOptions {
                identifier: Some(identifier.to_string()),
                inter_file_dependencies: false,
                workspace_diagnostics: false,
                ..lsp::DiagnosticOptions::default()
            },
            static_registration_options: lsp::StaticRegistrationOptions::default(),
        })
        .ok()
    };
    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![
                    lsp::Registration {
                        id: "untitled-diagnostics".to_string(),
                        method: "textDocument/diagnostic".to_string(),
                        register_options: diagnostic_registration("untitled", "untitled"),
                    },
                    lsp::Registration {
                        id: "file-diagnostics".to_string(),
                        method: "textDocument/diagnostic".to_string(),
                        register_options: diagnostic_registration("file", "file"),
                    },
                ],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.executor().run_until_parked();

    assert_eq!(file_diagnostic_requests.load(atomic::Ordering::SeqCst), 1);
    assert_eq!(
        untitled_diagnostic_requests.load(atomic::Ordering::SeqCst),
        0
    );
}

#[gpui::test]
async fn test_unregistering_dynamic_completion_preserves_static_capability(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let value = foo" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![".".to_string()]),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "dynamic-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                    register_options: serde_json::to_value(lsp::CompletionRegistrationOptions {
                        text_document_registration_options: lsp::TextDocumentRegistrationOptions {
                            document_selector: Some(vec![lsp::DocumentFilter {
                                language: Some("rust".to_string()),
                                scheme: Some("file".to_string()),
                                pattern: None,
                            }]),
                        },
                        completion_options: lsp::CompletionOptions {
                            trigger_characters: Some(vec![":".to_string()]),
                            ..lsp::CompletionOptions::default()
                        },
                    })
                    .ok(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
        BTreeSet::from([".".to_string(), ":".to_string()])
    );

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "global-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                    register_options: serde_json::to_value(lsp::CompletionRegistrationOptions {
                        text_document_registration_options: lsp::TextDocumentRegistrationOptions {
                            document_selector: None,
                        },
                        completion_options: lsp::CompletionOptions {
                            trigger_characters: Some(vec!["@".to_string()]),
                            ..lsp::CompletionOptions::default()
                        },
                    })
                    .ok(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
        BTreeSet::from([".".to_string(), ":".to_string(), "@".to_string()]),
        "expected static triggers to stay active alongside a global dynamic registration",
    );

    fake_server
        .request::<lsp::request::UnregisterCapability>(
            lsp::UnregistrationParams {
                unregisterations: vec![lsp::Unregistration {
                    id: "global-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
        BTreeSet::from([".".to_string(), ":".to_string()])
    );

    fake_server
        .request::<lsp::request::UnregisterCapability>(
            lsp::UnregistrationParams {
                unregisterations: vec![lsp::Unregistration {
                    id: "dynamic-completion".to_string(),
                    method: "textDocument/completion".to_string(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.completion_triggers().clone()),
        BTreeSet::from([".".to_string()])
    );

    let mut completion_request =
        fake_server.set_request_handler::<lsp::request::Completion, _, _>(|_, _| async {
            Ok(Some(lsp::CompletionResponse::Array(Vec::new())))
        });
    let completions = project.update(cx, |project, cx| {
        project.completions(&buffer, 15, DEFAULT_COMPLETION_CONTEXT, cx)
    });
    completion_request
        .next()
        .await
        .expect("The static completion provider should remain active");
    assert!(
        completions
            .await
            .unwrap()
            .into_iter()
            .flat_map(|response| response.completions)
            .next()
            .is_none()
    );
}

#[gpui::test]
async fn test_completions_with_edit_ranges(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![".".to_string()]),
                    ..lsp::CompletionOptions::default()
                }),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();
    let text = "let a = obj.fqn";

    // Test 1: When text_edit is None but text_edit_text exists with default edit_range
    {
        buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
        let completions = project.update(cx, |project, cx| {
            project.completions(&buffer, text.len(), DEFAULT_COMPLETION_CONTEXT, cx)
        });

        fake_server
            .set_request_handler::<lsp::request::Completion, _, _>(|_, _| async {
                Ok(Some(lsp::CompletionResponse::List(lsp::CompletionList {
                    is_incomplete: false,
                    item_defaults: Some(lsp::CompletionListItemDefaults {
                        edit_range: Some(lsp::CompletionListItemDefaultsEditRange::Range(
                            lsp::Range::new(
                                lsp::Position::new(0, text.len() as u32 - 3),
                                lsp::Position::new(0, text.len() as u32),
                            ),
                        )),
                        ..lsp::CompletionListItemDefaults::default()
                    }),
                    items: vec![lsp::CompletionItem {
                        label: "labelText".into(),
                        text_edit_text: Some("textEditText".into()),
                        text_edit: None,
                        ..lsp::CompletionItem::default()
                    }],
                })))
            })
            .next()
            .await;

        let completions = completions
            .await
            .unwrap()
            .into_iter()
            .flat_map(|response| response.completions)
            .collect::<Vec<_>>();
        let snapshot = buffer.update(cx, |buffer, _| buffer.snapshot());

        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].new_text, "textEditText");
        assert_eq!(
            completions[0].replace_range.to_offset(&snapshot),
            text.len() - 3..text.len()
        );
    }

    // Test 2: When both text_edit and text_edit_text are None with default edit_range
    {
        buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
        let completions = project.update(cx, |project, cx| {
            project.completions(&buffer, text.len(), DEFAULT_COMPLETION_CONTEXT, cx)
        });

        fake_server
            .set_request_handler::<lsp::request::Completion, _, _>(|_, _| async {
                Ok(Some(lsp::CompletionResponse::List(lsp::CompletionList {
                    is_incomplete: false,
                    item_defaults: Some(lsp::CompletionListItemDefaults {
                        edit_range: Some(lsp::CompletionListItemDefaultsEditRange::Range(
                            lsp::Range::new(
                                lsp::Position::new(0, text.len() as u32 - 3),
                                lsp::Position::new(0, text.len() as u32),
                            ),
                        )),
                        ..lsp::CompletionListItemDefaults::default()
                    }),
                    items: vec![lsp::CompletionItem {
                        label: "labelText".into(),
                        text_edit_text: None,
                        insert_text: Some("irrelevant".into()),
                        text_edit: None,
                        ..lsp::CompletionItem::default()
                    }],
                })))
            })
            .next()
            .await;

        let completions = completions
            .await
            .unwrap()
            .into_iter()
            .flat_map(|response| response.completions)
            .collect::<Vec<_>>();
        let snapshot = buffer.update(cx, |buffer, _| buffer.snapshot());

        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].new_text, "labelText");
        assert_eq!(
            completions[0].replace_range.to_offset(&snapshot),
            text.len() - 3..text.len()
        );
    }
}

#[gpui::test]
async fn test_completions_without_edit_ranges(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![":".to_string()]),
                    ..lsp::CompletionOptions::default()
                }),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    // Test 1: When text_edit is None but insert_text exists (no edit_range in defaults)
    let text = "let a = b.fqn";
    buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
    let completions = project.update(cx, |project, cx| {
        project.completions(&buffer, text.len(), DEFAULT_COMPLETION_CONTEXT, cx)
    });

    fake_server
        .set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
            Ok(Some(lsp::CompletionResponse::Array(vec![
                lsp::CompletionItem {
                    label: "fullyQualifiedName?".into(),
                    insert_text: Some("fullyQualifiedName".into()),
                    ..lsp::CompletionItem::default()
                },
            ])))
        })
        .next()
        .await;
    let completions = completions
        .await
        .unwrap()
        .into_iter()
        .flat_map(|response| response.completions)
        .collect::<Vec<_>>();
    let snapshot = buffer.update(cx, |buffer, _| buffer.snapshot());
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].new_text, "fullyQualifiedName");
    assert_eq!(
        completions[0].replace_range.to_offset(&snapshot),
        text.len() - 3..text.len()
    );

    // Test 2: When both text_edit and insert_text are None (no edit_range in defaults)
    let text = "let a = \"atoms/cmp\"";
    buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
    let completions = project.update(cx, |project, cx| {
        project.completions(&buffer, text.len() - 1, DEFAULT_COMPLETION_CONTEXT, cx)
    });

    fake_server
        .set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
            Ok(Some(lsp::CompletionResponse::Array(vec![
                lsp::CompletionItem {
                    label: "component".into(),
                    ..lsp::CompletionItem::default()
                },
            ])))
        })
        .next()
        .await;
    let completions = completions
        .await
        .unwrap()
        .into_iter()
        .flat_map(|response| response.completions)
        .collect::<Vec<_>>();
    let snapshot = buffer.update(cx, |buffer, _| buffer.snapshot());
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].new_text, "component");
    assert_eq!(
        completions[0].replace_range.to_offset(&snapshot),
        text.len() - 4..text.len() - 1
    );
}

#[gpui::test]
async fn test_completions_without_edit_ranges_after_concurrent_edits(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.ts": "" })).await;
    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions::default()),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .expect("open buffer with the language server");
    let fake_server = fake_language_servers
        .next()
        .await
        .expect("start the language server");
    cx.executor().run_until_parked();
    fake_server.set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
        Ok(Some(lsp::CompletionResponse::Array(vec![
            lsp::CompletionItem {
                label: String::from("foobar"),
                ..lsp::CompletionItem::default()
            },
        ])))
    });

    let long_word = "a".repeat(128);
    let long_word_continued = format!("{long_word}a");
    for (text, position, edit, expected_ranges) in [
        ("keep foo", 8, (4..8, ""), None),
        ("keep foo bar", 8, (0..0, "x\n"), Some(("foo", "foo"))),
        ("keep foo bar", 8, (8..8, " baz"), None),
        ("keep foo bar", 7, (5..5, " "), Some(("foo", "fo"))),
        ("keep 𝒳oo bar", 11, (5..5, "\t"), Some(("𝒳oo", "𝒳oo"))),
        ("foobar", 4, (3..4, ""), Some(("fooar", "foo"))),
        ("foo", 3, (0..1, ""), Some(("oo", "oo"))),
        ("bar", 3, (0..0, "foo"), Some(("foobar", "foobar"))),
        ("keep foo bar", 8, (4..5, ""), None),
        ("keep foo bar", 8, (8..9, ""), Some(("foobar", "foo"))),
        ("keep   bar", 6, (5..6, ""), None),
        (
            long_word.as_str(),
            128,
            (128..128, "a"),
            Some((long_word_continued.as_str(), long_word_continued.as_str())),
        ),
        ("foo.", 4, (4..4, "b"), Some(("b", "b"))),
        ("foo.", 4, (3..4, ""), None),
    ] {
        buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
        let completions = project.update(cx, |project, cx| {
            let completions =
                project.completions(&buffer, position, DEFAULT_COMPLETION_CONTEXT, cx);
            buffer.update(cx, |buffer, cx| buffer.edit([edit.clone()], None, cx));
            completions
        });
        let completions = completions.await.expect("request completions");
        assert_eq!(
            completion_edit_texts(completions, &buffer, cx),
            expected_ranges
                .into_iter()
                .map(|(replaced, inserted)| (replaced.to_string(), Some(inserted.to_string())))
                .collect::<Vec<_>>(),
            "completions in {text:?} after edit {edit:?}",
        );
    }
}

#[gpui::test]
async fn test_completions_without_edit_ranges_after_reparse(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.ts": "" })).await;
    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(Arc::new(
        Language::new(
            LanguageConfig {
                name: LanguageName::new("TypeScript"),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec![SharedString::from("ts")],
                    ..LanguageMatcher::default()
                }),
                overrides: HashMap::from_iter([(
                    String::from("string"),
                    LanguageConfigOverride {
                        completion_query_characters: Override::Set(HashSet::from_iter(['-'])),
                        ..LanguageConfigOverride::default()
                    },
                )]),
                ..LanguageConfig::default()
            },
            Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        )
        .with_override_query("(string) @string")
        .expect("parse the override query"),
    ));
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions::default()),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .expect("open buffer with the language server");
    let fake_server = fake_language_servers
        .next()
        .await
        .expect("start the language server");
    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| buffer.set_sync_parse_timeout(None));

    for (text, edits_before_request, position, edits_after_request, expected) in [
        (
            "let a = alpha-bet;",
            vec![(8..8, "\""), (17..17, "\"")],
            18,
            vec![(18..18, "a")],
            "alpha-beta",
        ),
        (
            "let a = \"alpha-bet \";",
            vec![(8..9, "")],
            17,
            Vec::new(),
            "bet",
        ),
    ] {
        buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
        cx.executor().run_until_parked();
        let (respond_tx, respond_rx) = oneshot::channel();
        let mut respond_rx = Some(respond_rx);
        fake_server.set_request_handler::<lsp::request::Completion, _, _>(move |_, _| {
            let respond_rx = respond_rx.take();
            async move {
                if let Some(respond_rx) = respond_rx {
                    respond_rx.await?;
                }
                Ok(Some(lsp::CompletionResponse::Array(vec![
                    lsp::CompletionItem {
                        label: String::from("alpha-beta"),
                        ..lsp::CompletionItem::default()
                    },
                ])))
            }
        });

        let completions = project.update(cx, |project, cx| {
            buffer.update(cx, |buffer, cx| {
                buffer.edit(edits_before_request.clone(), None, cx);
            });
            let completions =
                project.completions(&buffer, position, DEFAULT_COMPLETION_CONTEXT, cx);
            buffer.update(cx, |buffer, cx| {
                buffer.edit(edits_after_request.clone(), None, cx);
            });
            completions
        });
        cx.executor().run_until_parked();
        respond_tx
            .send(())
            .expect("the language server should wait for the response signal");
        let completions = completions.await.expect("request completions");
        assert_eq!(
            completion_edit_texts(completions, &buffer, cx),
            vec![(String::from(expected), Some(String::from(expected)))],
            "completions in {text:?}",
        );
    }
}

#[gpui::test]
async fn test_completions_without_edit_ranges_after_edits_between_servers(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.ts": "" })).await;
    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let [mut fast_servers, mut slow_servers] = ["fast", "slow"].map(|name| {
        language_registry.register_fake_lsp(
            "TypeScript",
            FakeLspAdapter {
                name,
                capabilities: lsp::ServerCapabilities {
                    completion_provider: Some(lsp::CompletionOptions::default()),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        )
    });
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .expect("open buffer with both language servers");
    let fast_server = fast_servers.next().await.expect("start the fast server");
    let slow_server = slow_servers.next().await.expect("start the slow server");
    cx.executor().run_until_parked();
    fast_server.set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
        Ok(Some(lsp::CompletionResponse::Array(vec![
            lsp::CompletionItem {
                label: String::from("kept"),
                text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                    range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 4)),
                    new_text: String::from("kept"),
                })),
                ..lsp::CompletionItem::default()
            },
            lsp::CompletionItem {
                label: String::from("foobar"),
                ..lsp::CompletionItem::default()
            },
        ])))
    });

    for (edit, expected_edits, expected_incomplete) in [
        ((5..8, ""), vec![("keep", None)], true),
        (
            (5..5, "\t"),
            vec![("keep", None), ("foo", Some("foo"))],
            false,
        ),
    ] {
        buffer.update(cx, |buffer, cx| buffer.set_text("keep foo bar", cx));
        let (respond_tx, respond_rx) = oneshot::channel();
        let mut respond_rx = Some(respond_rx);
        slow_server.set_request_handler::<lsp::request::Completion, _, _>(move |_, _| {
            let respond_rx = respond_rx.take();
            async move {
                if let Some(respond_rx) = respond_rx {
                    respond_rx.await?;
                }
                Ok(Some(lsp::CompletionResponse::Array(Vec::new())))
            }
        });
        let completions = project.update(cx, |project, cx| {
            project.completions(&buffer, 8, DEFAULT_COMPLETION_CONTEXT, cx)
        });
        cx.executor().run_until_parked();
        buffer.update(cx, |buffer, cx| buffer.edit([edit.clone()], None, cx));
        respond_tx
            .send(())
            .expect("the slow server should wait for the response signal");
        let completions = completions.await.expect("request completions");
        assert_eq!(
            completions.iter().any(|response| response.is_incomplete),
            expected_incomplete,
            "incompleteness after edit {edit:?}",
        );
        assert_eq!(
            completion_edit_texts(completions, &buffer, cx),
            expected_edits
                .into_iter()
                .map(|(replaced, inserted)| (replaced.to_string(), inserted.map(String::from)))
                .collect::<Vec<_>>(),
            "completions after edit {edit:?}",
        );
    }
}

#[gpui::test]
async fn test_completions_with_carriage_returns(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![":".to_string()]),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let text = "let a = b.fqn";
    buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
    let completions = project.update(cx, |project, cx| {
        project.completions(&buffer, text.len(), DEFAULT_COMPLETION_CONTEXT, cx)
    });

    fake_server
        .set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
            Ok(Some(lsp::CompletionResponse::Array(vec![
                lsp::CompletionItem {
                    label: "fullyQualifiedName?".into(),
                    insert_text: Some("fully\rQualified\r\nName".into()),
                    ..lsp::CompletionItem::default()
                },
            ])))
        })
        .next()
        .await;
    let completions = completions
        .await
        .unwrap()
        .into_iter()
        .flat_map(|response| response.completions)
        .collect::<Vec<_>>();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].new_text, "fully\nQualified\nName");
}

#[gpui::test]
async fn test_supports_range_formatting_ignores_unrelated_language_servers(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current),
                ));
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "",
            "b.rs": "",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    language_registry.add(rust_lang());

    let mut typescript_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            name: "typescript-fake-language-server",
            capabilities: lsp::ServerCapabilities {
                document_range_formatting_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );
    let mut rust_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "rust-fake-language-server",
            capabilities: lsp::ServerCapabilities {
                document_formatting_provider: Some(lsp::OneOf::Left(true)),
                document_range_formatting_provider: Some(lsp::OneOf::Left(false)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (typescript_buffer, _typescript_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();
    let (rust_buffer, _rust_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/b.rs"), cx)
        })
        .await
        .unwrap();

    let _typescript_language_server = typescript_language_servers.next().await.unwrap();
    let _rust_language_server = rust_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    assert!(project.read_with(cx, |project, cx| {
        project.supports_range_formatting(&typescript_buffer, cx)
    }));
    assert!(!project.read_with(cx, |project, cx| {
        project.supports_range_formatting(&rust_buffer, cx)
    }));
}

#[gpui::test]
async fn test_range_formatting_prefers_range_capable_current_server(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current),
                ));
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let value = 1;" }))
        .await;
    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut full_format_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "full-format-server",
            capabilities: lsp::ServerCapabilities {
                document_formatting_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );
    let mut range_format_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "range-format-server",
            capabilities: lsp::ServerCapabilities {
                document_range_formatting_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let full_format_server = full_format_servers.next().await.unwrap();
    let range_format_server = range_format_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let full_format_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _full_format_requests = full_format_server
        .set_request_handler::<lsp::request::Formatting, _, _>({
            let full_format_request_count = full_format_request_count.clone();
            move |_, _| {
                full_format_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });
    let range_format_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _range_format_requests = range_format_server
        .set_request_handler::<lsp::request::RangeFormatting, _, _>({
            let range_format_request_count = range_format_request_count.clone();
            move |_, _| {
                range_format_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });

    let (buffer_id, range) = buffer.read_with(cx, |buffer, _| {
        (
            buffer.remote_id(),
            buffer.anchor_before(0)..buffer.anchor_after(buffer.len()),
        )
    });
    project
        .update(cx, |project, cx| {
            project.format(
                HashSet::from_iter([buffer]),
                project::lsp_store::LspFormatTarget::Ranges(std::collections::BTreeMap::from_iter(
                    [(buffer_id, vec![range])],
                )),
                false,
                project::lsp_store::FormatTrigger::Manual,
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(
        range_format_request_count.load(atomic::Ordering::SeqCst),
        1,
        "expected the range-capable server to handle the range formatting request",
    );
    assert_eq!(
        full_format_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected manual range formatting not to use the full-format-only server",
    );
}

#[gpui::test]
async fn test_full_buffer_formatting_edit_preserves_unchanged_anchors(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current),
                ));
            });
        });
    });

    let initial_text = "fn main() {\n    println!(\"🙂\");  \n}\n";
    let formatted_text = "fn main() {\n    println!(\"🙂\");\n}\n";
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "main.rs": initial_text }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                document_formatting_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/main.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let _format_requests = fake_server.set_request_handler::<lsp::request::Formatting, _, _>({
        let formatted_text = formatted_text.to_string();
        move |_, _| {
            let formatted_text = formatted_text.clone();
            async move {
                Ok(Some(vec![lsp::TextEdit {
                    range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(3, 0)),
                    new_text: formatted_text,
                }]))
            }
        }
    });
    let unchanged_anchor = buffer.read_with(cx, |buffer, _| {
        buffer.anchor_before(initial_text.find("println!").unwrap())
    });

    project
        .update(cx, |project, cx| {
            project.format(
                HashSet::from_iter([buffer.clone()]),
                project::lsp_store::LspFormatTarget::Buffers,
                false,
                project::lsp_store::FormatTrigger::Manual,
                cx,
            )
        })
        .await
        .unwrap();

    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), formatted_text);
        assert_eq!(
            unchanged_anchor.to_offset(buffer),
            formatted_text.find("println!").unwrap()
        );
    });
}

#[gpui::test(iterations = 10)]
async fn test_apply_code_actions_with_commands(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "a",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                    lsp::CodeActionOptions {
                        resolve_provider: Some(true),
                        ..lsp::CodeActionOptions::default()
                    },
                )),
                execute_command_provider: Some(lsp::ExecuteCommandOptions {
                    commands: vec!["_the/command".to_string()],
                    ..lsp::ExecuteCommandOptions::default()
                }),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    // Language server returns code actions that contain commands, and not edits.
    let actions = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..0, None, cx)
    });
    fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(|_, _| async move {
            Ok(Some(vec![
                lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
                    title: "The code action".into(),
                    data: Some(serde_json::json!({
                        "command": "_the/command",
                    })),
                    ..lsp::CodeAction::default()
                }),
                lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
                    title: "two".into(),
                    ..lsp::CodeAction::default()
                }),
            ]))
        })
        .next()
        .await;

    let action = actions.await.unwrap().unwrap()[0].clone();
    let apply = project.update(cx, |project, cx| {
        project.apply_code_action(buffer.clone(), action, true, cx)
    });

    // Resolving the code action does not populate its edits. In absence of
    // edits, we must execute the given command.
    fake_server.set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>(
        |mut action, _| async move {
            if action.data.is_some() {
                action.command = Some(lsp::Command {
                    title: "The command".into(),
                    command: "_the/command".into(),
                    arguments: Some(vec![json!("the-argument")]),
                });
            }
            Ok(action)
        },
    );

    // While executing the command, the language server sends the editor
    // a `workspaceEdit` request.
    fake_server
        .set_request_handler::<lsp::request::ExecuteCommand, _, _>({
            let fake = fake_server.clone();
            move |params, _| {
                assert_eq!(params.command, "_the/command");
                let fake = fake.clone();
                async move {
                    fake.server
                        .request::<lsp::request::ApplyWorkspaceEdit>(
                            lsp::ApplyWorkspaceEditParams {
                                label: None,
                                edit: lsp::WorkspaceEdit {
                                    changes: Some(
                                        [(
                                            lsp::Uri::from_file_path(path!("/dir/a.ts")).unwrap(),
                                            vec![lsp::TextEdit {
                                                range: lsp::Range::new(
                                                    lsp::Position::new(0, 0),
                                                    lsp::Position::new(0, 0),
                                                ),
                                                new_text: "X".into(),
                                            }],
                                        )]
                                        .into_iter()
                                        .collect(),
                                    ),
                                    ..lsp::WorkspaceEdit::default()
                                },
                            },
                            DEFAULT_LSP_REQUEST_TIMEOUT,
                        )
                        .await
                        .into_response()
                        .unwrap();
                    Ok(Some(json!(null)))
                }
            }
        })
        .next()
        .await;

    // Applying the code action returns a project transaction containing the edits
    // sent by the language server in its `workspaceEdit` request.
    let transaction = apply.await.unwrap();
    assert!(transaction.0.contains_key(&buffer));
    buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "Xa");
        buffer.undo(cx);
        assert_eq!(buffer.text(), "a");
    });
}

#[gpui::test]
async fn test_rename_file_to_new_directory(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.background_executor.clone());
    let expected_contents = "content";
    fs.as_fake()
        .insert_tree(
            "/root",
            json!({
                "test.txt": expected_contents
            }),
        )
        .await;

    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;

    let (worktree, entry_id) = project.read_with(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap();
        let entry_id = worktree
            .read(cx)
            .entry_for_path(rel_path("test.txt"))
            .unwrap()
            .id;
        (worktree, entry_id)
    });
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let _result = project
        .update(cx, |project, cx| {
            project.rename_entry(
                entry_id,
                (worktree_id, rel_path("dir1/dir2/dir3/test.txt")).into(),
                cx,
            )
        })
        .await
        .unwrap();
    worktree.read_with(cx, |worktree, _| {
        assert!(
            worktree.entry_for_path(rel_path("test.txt")).is_none(),
            "Old file should have been removed"
        );
        assert!(
            worktree
                .entry_for_path(rel_path("dir1/dir2/dir3/test.txt"))
                .is_some(),
            "Whole directory hierarchy and the new file should have been created"
        );
    });
    assert_eq!(
        worktree
            .update(cx, |worktree, cx| {
                worktree.load_file(rel_path("dir1/dir2/dir3/test.txt"), cx)
            })
            .await
            .unwrap()
            .text
            .to_string(),
        expected_contents,
        "Moved file's contents should be preserved"
    );

    let entry_id = worktree.read_with(cx, |worktree, _| {
        worktree
            .entry_for_path(rel_path("dir1/dir2/dir3/test.txt"))
            .unwrap()
            .id
    });

    let _result = project
        .update(cx, |project, cx| {
            project.rename_entry(
                entry_id,
                (worktree_id, rel_path("dir1/dir2/test.txt")).into(),
                cx,
            )
        })
        .await
        .unwrap();
    worktree.read_with(cx, |worktree, _| {
        assert!(
            worktree.entry_for_path(rel_path("test.txt")).is_none(),
            "First file should not reappear"
        );
        assert!(
            worktree
                .entry_for_path(rel_path("dir1/dir2/dir3/test.txt"))
                .is_none(),
            "Old file should have been removed"
        );
        assert!(
            worktree
                .entry_for_path(rel_path("dir1/dir2/test.txt"))
                .is_some(),
            "No error should have occurred after moving into existing directory"
        );
    });
    assert_eq!(
        worktree
            .update(cx, |worktree, cx| {
                worktree.load_file(rel_path("dir1/dir2/test.txt"), cx)
            })
            .await
            .unwrap()
            .text
            .to_string(),
        expected_contents,
        "Moved file's contents should be preserved"
    );
}

#[gpui::test(iterations = 10)]
async fn test_save_file(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "file1": "the old contents",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file1"), cx))
        .await
        .unwrap();
    buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "the old contents");
        buffer.edit([(0..0, "a line of text.\n".repeat(10 * 1024))], None, cx);
    });

    project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .unwrap();

    let new_text = fs
        .load(Path::new(path!("/dir/file1")))
        .await
        .unwrap()
        .replace("\r\n", "\n");
    assert_eq!(new_text, buffer.update(cx, |buffer, _| buffer.text()));
}

#[gpui::test(iterations = 10)]
async fn test_save_file_spawns_language_server(cx: &mut gpui::TestAppContext) {
    // Issue: #24349
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({})).await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());

    language_registry.add(rust_lang());
    let mut fake_rust_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-rust-language-server",
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    trigger_characters: Some(vec![".".to_string(), "::".to_string()]),
                    ..lsp::CompletionOptions::default()
                }),
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
                    lsp::TextDocumentSyncOptions {
                        save: Some(lsp::TextDocumentSyncSaveOptions::Supported(true)),
                        ..lsp::TextDocumentSyncOptions::default()
                    },
                )),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let buffer = project
        .update(cx, |this, cx| this.create_buffer(None, false, cx))
        .unwrap()
        .await;
    project.update(cx, |this, cx| {
        this.register_buffer_with_language_servers(&buffer, cx);
        buffer.update(cx, |buffer, cx| {
            assert!(!this.has_language_servers_for(buffer, cx));
        })
    });

    project
        .update(cx, |this, cx| {
            let worktree_id = this.worktrees(cx).next().unwrap().read(cx).id();
            this.save_buffer_as(
                buffer.clone(),
                ProjectPath {
                    worktree_id,
                    path: rel_path("file.rs").into(),
                },
                cx,
            )
        })
        .await
        .unwrap();
    // A server is started up, and it is notified about Rust files.
    let mut fake_rust_server = fake_rust_servers.next().await.unwrap();
    assert_eq!(
        fake_rust_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document,
        lsp::TextDocumentItem {
            uri: lsp::Uri::from_file_path(path!("/dir/file.rs")).unwrap(),
            version: 0,
            text: "".to_string(),
            language_id: "rust".to_string(),
        }
    );

    project.update(cx, |this, cx| {
        buffer.update(cx, |buffer, cx| {
            assert!(this.has_language_servers_for(buffer, cx));
        })
    });
}

#[gpui::test(iterations = 30)]
async fn test_file_changes_multiple_times_on_disk(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "file1": "the original contents",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let worktree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file1"), cx))
        .await
        .unwrap();

    // Change the buffer's file on disk, and then wait for the file change
    // to be detected by the worktree, so that the buffer starts reloading.
    fs.save(
        path!("/dir/file1").as_ref(),
        &"the first contents".into(),
        LineEnding::default(),
    )
    .await
    .unwrap();
    worktree.next_event(cx).await;

    // Change the buffer's file again. Depending on the random seed, the
    // previous file change may still be in progress.
    fs.save(
        path!("/dir/file1").as_ref(),
        &"the second contents".into(),
        LineEnding::default(),
    )
    .await
    .unwrap();
    worktree.next_event(cx).await;

    cx.executor().run_until_parked();
    let on_disk_text = fs.load(Path::new(path!("/dir/file1"))).await.unwrap();
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), on_disk_text);
        assert!(!buffer.is_dirty(), "buffer should not be dirty");
        assert!(!buffer.has_conflict(), "buffer should not be dirty");
    });
}

#[gpui::test(iterations = 30)]
async fn test_edit_buffer_while_it_reloads(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "file1": "the original contents",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let worktree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file1"), cx))
        .await
        .unwrap();

    // Change the buffer's file on disk, and then wait for the file change
    // to be detected by the worktree, so that the buffer starts reloading.
    fs.save(
        path!("/dir/file1").as_ref(),
        &"the first contents".into(),
        LineEnding::default(),
    )
    .await
    .unwrap();
    worktree.next_event(cx).await;

    cx.executor()
        .spawn(cx.executor().simulate_random_delay())
        .await;

    // Perform a noop edit, causing the buffer's version to increase.
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, " ")], None, cx);
        buffer.undo(cx);
    });

    cx.executor().run_until_parked();
    let on_disk_text = fs.load(Path::new(path!("/dir/file1"))).await.unwrap();
    buffer.read_with(cx, |buffer, _| {
        let buffer_text = buffer.text();
        if buffer_text == on_disk_text {
            assert!(
                !buffer.is_dirty() && !buffer.has_conflict(),
                "buffer shouldn't be dirty. text: {buffer_text:?}, disk text: {on_disk_text:?}",
            );
        }
        // If the file change occurred while the buffer was processing the first
        // change, the buffer will be in a conflicting state.
        else {
            assert!(buffer.is_dirty(), "buffer should report that it is dirty. text: {buffer_text:?}, disk text: {on_disk_text:?}");
            assert!(buffer.has_conflict(), "buffer should report that it is dirty. text: {buffer_text:?}, disk text: {on_disk_text:?}");
        }
    });
}

#[gpui::test]
async fn test_save_in_single_file_worktree(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "file1": "the old contents",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir/file1").as_ref()], cx).await;
    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file1"), cx))
        .await
        .unwrap();
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "a line of text.\n".repeat(10 * 1024))], None, cx);
    });

    project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .unwrap();

    let new_text = fs
        .load(Path::new(path!("/dir/file1")))
        .await
        .unwrap()
        .replace("\r\n", "\n");
    assert_eq!(new_text, buffer.update(cx, |buffer, _| buffer.text()));
}

#[gpui::test]
async fn test_save_as(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/dir", json!({})).await;

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;

    let languages = project.update(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());

    let buffer = project.update(cx, |project, cx| {
        project.create_local_buffer("", None, false, cx)
    });
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "abc")], None, cx);
        assert!(buffer.is_dirty());
        assert!(!buffer.has_conflict());
        assert_eq!(buffer.language().unwrap().name(), "Plain Text");
    });
    project
        .update(cx, |project, cx| {
            let worktree_id = project.worktrees(cx).next().unwrap().read(cx).id();
            let path = ProjectPath {
                worktree_id,
                path: rel_path("file1.rs").into(),
            };
            project.save_buffer_as(buffer.clone(), path, cx)
        })
        .await
        .unwrap();
    assert_eq!(fs.load(Path::new("/dir/file1.rs")).await.unwrap(), "abc");

    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, cx| {
        assert_eq!(
            buffer.file().unwrap().full_path(cx),
            Path::new("dir/file1.rs")
        );
        assert!(!buffer.is_dirty());
        assert!(!buffer.has_conflict());
        assert_eq!(buffer.language().unwrap().name(), "Rust");
    });

    let opened_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file1.rs", cx)
        })
        .await
        .unwrap();
    assert_eq!(opened_buffer, buffer);
}

#[gpui::test]
async fn test_save_as_existing_file(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    fs.insert_tree(
        path!("/dir"),
        json!({
                "data_a.txt": "data about a"
        }),
    )
    .await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/data_a.txt"), cx)
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(11..12, "b")], None, cx);
    });

    // Save buffer's contents as a new file and confirm that the buffer's now
    // associated with `data_b.txt` instead of `data_a.txt`, confirming that the
    // file associated with the buffer has now been updated to `data_b.txt`
    project
        .update(cx, |project, cx| {
            let worktree_id = project.worktrees(cx).next().unwrap().read(cx).id();
            let new_path = ProjectPath {
                worktree_id,
                path: rel_path("data_b.txt").into(),
            };

            project.save_buffer_as(buffer.clone(), new_path, cx)
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        assert_eq!(
            buffer.file().unwrap().full_path(cx),
            Path::new("dir/data_b.txt")
        )
    });

    // Open the original `data_a.txt` file, confirming that its contents are
    // unchanged and the resulting buffer's associated file is `data_a.txt`.
    let original_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/data_a.txt"), cx)
        })
        .await
        .unwrap();

    original_buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "data about a");
        assert_eq!(
            buffer.file().unwrap().full_path(cx),
            Path::new("dir/data_a.txt")
        )
    });
}

#[gpui::test(retries = 5)]
async fn test_rescan_and_remote_updates(cx: &mut gpui::TestAppContext) {
    use worktree::WorktreeModelHandle as _;

    init_test(cx);
    cx.executor().allow_parking();

    let dir = TempTree::new(json!({
        "a": {
            "file1": "",
            "file2": "",
            "file3": "",
        },
        "b": {
            "c": {
                "file4": "",
                "file5": "",
            }
        }
    }));

    let project = Project::test(RealFs::new(None, cx.executor()), [dir.path()], cx).await;

    let buffer_for_path = |path: &'static str, cx: &mut gpui::TestAppContext| {
        let buffer = project.update(cx, |p, cx| p.open_local_buffer(dir.path().join(path), cx));
        async move { buffer.await.unwrap() }
    };
    let id_for_path = |path: &'static str, cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            let tree = project.worktrees(cx).next().unwrap();
            tree.read(cx)
                .entry_for_path(rel_path(path))
                .unwrap_or_else(|| panic!("no entry for path {}", path))
                .id
        })
    };

    let buffer2 = buffer_for_path("a/file2", cx).await;
    let buffer3 = buffer_for_path("a/file3", cx).await;
    let buffer4 = buffer_for_path("b/c/file4", cx).await;
    let buffer5 = buffer_for_path("b/c/file5", cx).await;

    let file2_id = id_for_path("a/file2", cx);
    let file3_id = id_for_path("a/file3", cx);
    let file4_id = id_for_path("b/c/file4", cx);

    // Create a remote copy of this worktree.
    let tree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let metadata = tree.update(cx, |tree, _| tree.metadata_proto());

    let updates = Arc::new(Mutex::new(Vec::new()));
    tree.update(cx, |tree, cx| {
        let updates = updates.clone();
        tree.observe_updates(0, cx, move |update| {
            updates.lock().push(update);
            async { true }
        });
    });

    let remote = cx.update(|cx| {
        Worktree::remote(
            0,
            ReplicaId::REMOTE_SERVER,
            metadata,
            project.read(cx).client().into(),
            project.read(cx).path_style(cx),
            cx,
        )
    });

    cx.executor().run_until_parked();

    cx.update(|cx| {
        assert!(!buffer2.read(cx).is_dirty());
        assert!(!buffer3.read(cx).is_dirty());
        assert!(!buffer4.read(cx).is_dirty());
        assert!(!buffer5.read(cx).is_dirty());
    });

    // Rename and delete files and directories.
    tree.flush_fs_events(cx).await;
    std::fs::rename(dir.path().join("a/file3"), dir.path().join("b/c/file3")).unwrap();
    std::fs::remove_file(dir.path().join("b/c/file5")).unwrap();
    std::fs::rename(dir.path().join("b/c"), dir.path().join("d")).unwrap();
    std::fs::rename(dir.path().join("a/file2"), dir.path().join("a/file2.new")).unwrap();
    tree.flush_fs_events(cx).await;

    cx.update(|app| {
        assert_eq!(
            tree.read(app).paths().collect::<Vec<_>>(),
            vec![
                rel_path("a"),
                rel_path("a/file1"),
                rel_path("a/file2.new"),
                rel_path("b"),
                rel_path("d"),
                rel_path("d/file3"),
                rel_path("d/file4"),
            ]
        );
    });

    assert_eq!(id_for_path("a/file2.new", cx), file2_id);
    assert_eq!(id_for_path("d/file3", cx), file3_id);
    assert_eq!(id_for_path("d/file4", cx), file4_id);

    cx.update(|cx| {
        assert_eq!(
            buffer2.read(cx).file().unwrap().path().as_ref(),
            rel_path("a/file2.new")
        );
        assert_eq!(
            buffer3.read(cx).file().unwrap().path().as_ref(),
            rel_path("d/file3")
        );
        assert_eq!(
            buffer4.read(cx).file().unwrap().path().as_ref(),
            rel_path("d/file4")
        );
        assert_eq!(
            buffer5.read(cx).file().unwrap().path().as_ref(),
            rel_path("b/c/file5")
        );

        assert_matches!(
            buffer2.read(cx).file().unwrap().disk_state(),
            DiskState::Present { .. }
        );
        assert_matches!(
            buffer3.read(cx).file().unwrap().disk_state(),
            DiskState::Present { .. }
        );
        assert_matches!(
            buffer4.read(cx).file().unwrap().disk_state(),
            DiskState::Present { .. }
        );
        assert_eq!(
            buffer5.read(cx).file().unwrap().disk_state(),
            DiskState::Deleted
        );
    });

    // Update the remote worktree. Check that it becomes consistent with the
    // local worktree.
    cx.executor().run_until_parked();

    remote.update(cx, |remote, _| {
        for update in updates.lock().drain(..) {
            remote.as_remote_mut().unwrap().update_from_remote(update);
        }
    });
    cx.executor().run_until_parked();
    remote.update(cx, |remote, _| {
        assert_eq!(
            remote.paths().collect::<Vec<_>>(),
            vec![
                rel_path("a"),
                rel_path("a/file1"),
                rel_path("a/file2.new"),
                rel_path("b"),
                rel_path("d"),
                rel_path("d/file3"),
                rel_path("d/file4"),
            ]
        );
    });
}

#[cfg(target_os = "linux")]
#[gpui::test(retries = 5)]
async fn test_recreated_directory_receives_child_events(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let dir = TempTree::new(json!({}));
    let project = Project::test(RealFs::new(None, cx.executor()), [dir.path()], cx).await;
    let tree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());

    tree.flush_fs_events(cx).await;

    let repro_dir = dir.path().join("repro");
    std::fs::create_dir(&repro_dir).unwrap();
    tree.flush_fs_events(cx).await;

    cx.update(|cx| {
        assert!(tree.read(cx).entry_for_path(rel_path("repro")).is_some());
    });

    std::fs::remove_dir_all(&repro_dir).unwrap();
    tree.flush_fs_events(cx).await;

    cx.update(|cx| {
        assert!(tree.read(cx).entry_for_path(rel_path("repro")).is_none());
    });

    std::fs::create_dir(&repro_dir).unwrap();
    tree.flush_fs_events(cx).await;

    cx.update(|cx| {
        assert!(tree.read(cx).entry_for_path(rel_path("repro")).is_some());
    });

    std::fs::write(repro_dir.join("repro-marker"), "").unwrap();
    tree.flush_fs_events(cx).await;

    cx.update(|cx| {
        assert!(
            tree.read(cx)
                .entry_for_path(rel_path("repro/repro-marker"))
                .is_some()
        );
    });
}

#[gpui::test(iterations = 10)]
async fn test_buffer_identity_across_renames(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a": {
                "file1": "",
            }
        }),
    )
    .await;

    let project = Project::test(fs, [Path::new(path!("/dir"))], cx).await;
    let tree = project.update(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let tree_id = tree.update(cx, |tree, _| tree.id());

    let id_for_path = |path: &'static str, cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            let tree = project.worktrees(cx).next().unwrap();
            tree.read(cx)
                .entry_for_path(rel_path(path))
                .unwrap_or_else(|| panic!("no entry for path {}", path))
                .id
        })
    };

    let dir_id = id_for_path("a", cx);
    let file_id = id_for_path("a/file1", cx);
    let buffer = project
        .update(cx, |p, cx| {
            p.open_buffer((tree_id, rel_path("a/file1")), cx)
        })
        .await
        .unwrap();
    buffer.update(cx, |buffer, _| assert!(!buffer.is_dirty()));

    project
        .update(cx, |project, cx| {
            project.rename_entry(dir_id, (tree_id, rel_path("b")).into(), cx)
        })
        .unwrap()
        .await
        .into_included()
        .unwrap();
    cx.executor().run_until_parked();

    assert_eq!(id_for_path("b", cx), dir_id);
    assert_eq!(id_for_path("b/file1", cx), file_id);
    buffer.update(cx, |buffer, _| assert!(!buffer.is_dirty()));
}

#[gpui::test]
async fn test_buffer_deduping(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/dir",
        json!({
            "a.txt": "a-contents",
            "b.txt": "b-contents",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;

    // Spawn multiple tasks to open paths, repeating some paths.
    let (buffer_a_1, buffer_b, buffer_a_2) = project.update(cx, |p, cx| {
        (
            p.open_local_buffer("/dir/a.txt", cx),
            p.open_local_buffer("/dir/b.txt", cx),
            p.open_local_buffer("/dir/a.txt", cx),
        )
    });

    let buffer_a_1 = buffer_a_1.await.unwrap();
    let buffer_a_2 = buffer_a_2.await.unwrap();
    let buffer_b = buffer_b.await.unwrap();
    assert_eq!(buffer_a_1.update(cx, |b, _| b.text()), "a-contents");
    assert_eq!(buffer_b.update(cx, |b, _| b.text()), "b-contents");

    // There is only one buffer per path.
    let buffer_a_id = buffer_a_1.entity_id();
    assert_eq!(buffer_a_2.entity_id(), buffer_a_id);

    // Open the same path again while it is still open.
    drop(buffer_a_1);
    let buffer_a_3 = project
        .update(cx, |p, cx| p.open_local_buffer("/dir/a.txt", cx))
        .await
        .unwrap();

    // There's still only one buffer per path.
    assert_eq!(buffer_a_3.entity_id(), buffer_a_id);
}

#[gpui::test]
async fn test_buffer_is_dirty(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "file1": "abc",
            "file2": "def",
            "file3": "ghi",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    let buffer1 = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file1"), cx))
        .await
        .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));

    // initially, the buffer isn't dirty.
    buffer1.update(cx, |buffer, cx| {
        cx.subscribe(&buffer1, {
            let events = events.clone();
            move |_, _, event, _| match event {
                BufferEvent::Operation { .. } => {}
                _ => events.lock().push(event.clone()),
            }
        })
        .detach();

        assert!(!buffer.is_dirty());
        assert!(events.lock().is_empty());

        buffer.edit([(1..2, "")], None, cx);
    });

    // after the first edit, the buffer is dirty, and emits a dirtied event.
    buffer1.update(cx, |buffer, cx| {
        assert!(buffer.text() == "ac");
        assert!(buffer.is_dirty());
        assert_eq!(
            *events.lock(),
            &[
                language::BufferEvent::Edited {
                    source: language::BufferEditSource::User
                },
                language::BufferEvent::DirtyChanged
            ]
        );
        events.lock().clear();
        buffer.did_save(
            buffer.version(),
            buffer.file().unwrap().disk_state().mtime(),
            cx,
        );
    });

    // after saving, the buffer is not dirty, and emits a saved event.
    buffer1.update(cx, |buffer, cx| {
        assert!(!buffer.is_dirty());
        assert_eq!(*events.lock(), &[language::BufferEvent::Saved]);
        events.lock().clear();

        buffer.edit([(1..1, "B")], None, cx);
        buffer.edit([(2..2, "D")], None, cx);
    });

    // after editing again, the buffer is dirty, and emits another dirty event.
    buffer1.update(cx, |buffer, cx| {
        assert!(buffer.text() == "aBDc");
        assert!(buffer.is_dirty());
        assert_eq!(
            *events.lock(),
            &[
                language::BufferEvent::Edited {
                    source: language::BufferEditSource::User
                },
                language::BufferEvent::DirtyChanged,
                language::BufferEvent::Edited {
                    source: language::BufferEditSource::User
                },
            ],
        );
        events.lock().clear();

        // After restoring the buffer to its previously-saved state,
        // the buffer is not considered dirty anymore.
        buffer.edit([(1..3, "")], None, cx);
        assert!(buffer.text() == "ac");
        assert!(!buffer.is_dirty());
    });

    assert_eq!(
        *events.lock(),
        &[
            language::BufferEvent::Edited {
                source: language::BufferEditSource::User
            },
            language::BufferEvent::DirtyChanged
        ]
    );

    // When a file is deleted, it is not considered dirty.
    let events = Arc::new(Mutex::new(Vec::new()));
    let buffer2 = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file2"), cx))
        .await
        .unwrap();
    buffer2.update(cx, |_, cx| {
        cx.subscribe(&buffer2, {
            let events = events.clone();
            move |_, _, event, _| match event {
                BufferEvent::Operation { .. } => {}
                _ => events.lock().push(event.clone()),
            }
        })
        .detach();
    });

    fs.remove_file(path!("/dir/file2").as_ref(), fs::RemoveOptions::default())
        .await
        .unwrap();
    cx.executor().run_until_parked();
    buffer2.update(cx, |buffer, _| assert!(!buffer.is_dirty()));
    assert_eq!(
        mem::take(&mut *events.lock()),
        &[language::BufferEvent::FileHandleChanged]
    );

    // Buffer becomes dirty when edited.
    buffer2.update(cx, |buffer, cx| {
        buffer.edit([(2..3, "")], None, cx);
        assert_eq!(buffer.is_dirty(), true);
    });
    assert_eq!(
        mem::take(&mut *events.lock()),
        &[
            language::BufferEvent::Edited {
                source: language::BufferEditSource::User
            },
            language::BufferEvent::DirtyChanged
        ]
    );

    // Buffer becomes clean again when all of its content is removed, because
    // the file was deleted.
    buffer2.update(cx, |buffer, cx| {
        buffer.edit([(0..2, "")], None, cx);
        assert_eq!(buffer.is_empty(), true);
        assert_eq!(buffer.is_dirty(), false);
    });
    assert_eq!(
        *events.lock(),
        &[
            language::BufferEvent::Edited {
                source: language::BufferEditSource::User
            },
            language::BufferEvent::DirtyChanged
        ]
    );

    // When a file is already dirty when deleted, we don't emit a Dirtied event.
    let events = Arc::new(Mutex::new(Vec::new()));
    let buffer3 = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file3"), cx))
        .await
        .unwrap();
    buffer3.update(cx, |_, cx| {
        cx.subscribe(&buffer3, {
            let events = events.clone();
            move |_, _, event, _| match event {
                BufferEvent::Operation { .. } => {}
                _ => events.lock().push(event.clone()),
            }
        })
        .detach();
    });

    buffer3.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "x")], None, cx);
    });
    events.lock().clear();
    fs.remove_file(path!("/dir/file3").as_ref(), fs::RemoveOptions::default())
        .await
        .unwrap();
    cx.executor().run_until_parked();
    assert_eq!(*events.lock(), &[language::BufferEvent::FileHandleChanged]);
    cx.update(|cx| assert!(buffer3.read(cx).is_dirty()));
}

#[gpui::test]
async fn test_dirty_buffer_reloads_after_undo(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "file.txt": "version 1",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file.txt"), cx))
        .await
        .unwrap();

    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "version 1");
        assert!(!buffer.is_dirty());
    });

    // User makes an edit, making the buffer dirty.
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "user edit: ")], None, cx);
    });

    buffer.read_with(cx, |buffer, _| {
        assert!(buffer.is_dirty());
        assert_eq!(buffer.text(), "user edit: version 1");
    });

    // External tool writes new content while buffer is dirty.
    // file_updated() updates the File but suppresses ReloadNeeded.
    fs.save(
        path!("/dir/file.txt").as_ref(),
        &"version 2 from external tool".into(),
        LineEnding::default(),
    )
    .await
    .unwrap();
    cx.executor().run_until_parked();

    buffer.read_with(cx, |buffer, _| {
        assert!(buffer.has_conflict());
        assert_eq!(buffer.text(), "user edit: version 1");
    });

    // User undoes their edit. Buffer becomes clean, but disk has different
    // content. did_edit() detects the dirty->clean transition and checks if
    // disk changed while dirty. Since mtime differs from saved_mtime, it
    // emits ReloadNeeded.
    buffer.update(cx, |buffer, cx| {
        buffer.undo(cx);
    });
    cx.executor().run_until_parked();

    buffer.read_with(cx, |buffer, _| {
        assert_eq!(
            buffer.text(),
            "version 2 from external tool",
            "buffer should reload from disk after undo makes it clean"
        );
        assert!(!buffer.is_dirty());
    });
}

#[gpui::test]
async fn test_buffer_file_change_to_binary_fails(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "file.txt": "",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file.txt"), cx))
        .await
        .unwrap();

    fs.write(
        path!("/dir/file.txt").as_ref(),
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01",
    )
    .await
    .unwrap();
    cx.executor().run_until_parked();

    // Test that existing buffer is left untouched
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "");
    });
}

#[gpui::test]
async fn test_buffer_file_changes_on_disk(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let (initial_contents, initial_offsets) =
        marked_text_offsets("one twoˇ\nthree ˇfourˇ five\nsixˇ seven\n");
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "the-file": initial_contents,
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/the-file"), cx))
        .await
        .unwrap();

    let anchors = initial_offsets
        .iter()
        .map(|offset| buffer.update(cx, |b, _| b.anchor_before(offset)))
        .collect::<Vec<_>>();

    // Change the file on disk, adding two new lines of text, and removing
    // one line.
    buffer.update(cx, |buffer, _| {
        assert!(!buffer.is_dirty());
        assert!(!buffer.has_conflict());
    });

    let (new_contents, new_offsets) =
        marked_text_offsets("oneˇ\nthree ˇFOURˇ five\nsixtyˇ seven\n");
    fs.save(
        path!("/dir/the-file").as_ref(),
        &new_contents.as_str().into(),
        LineEnding::Unix,
    )
    .await
    .unwrap();

    // Because the buffer was not modified, it is reloaded from disk. Its
    // contents are edited according to the diff between the old and new
    // file contents.
    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(buffer.text(), new_contents);
        assert!(!buffer.is_dirty());
        assert!(!buffer.has_conflict());

        let anchor_offsets = anchors
            .iter()
            .map(|anchor| anchor.to_offset(&*buffer))
            .collect::<Vec<_>>();
        assert_eq!(anchor_offsets, new_offsets);
    });

    // Modify the buffer
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, " ")], None, cx);
        assert!(buffer.is_dirty());
        assert!(!buffer.has_conflict());
    });

    // Change the file on disk again, adding blank lines to the beginning.
    fs.save(
        path!("/dir/the-file").as_ref(),
        &"\n\n\nAAAA\naaa\nBB\nbbbbb\n".into(),
        LineEnding::Unix,
    )
    .await
    .unwrap();

    // Because the buffer is modified, it doesn't reload from disk, but is
    // marked as having a conflict.
    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(buffer.text(), " ".to_string() + &new_contents);
        assert!(buffer.has_conflict());
    });
}

#[gpui::test]
async fn test_buffer_line_endings(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "file1": "a\nb\nc\n",
            "file2": "one\r\ntwo\r\nthree\r\n",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer1 = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file1"), cx))
        .await
        .unwrap();
    let buffer2 = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/file2"), cx))
        .await
        .unwrap();

    buffer1.update(cx, |buffer, _| {
        assert_eq!(buffer.text(), "a\nb\nc\n");
        assert_eq!(buffer.line_ending(), LineEnding::Unix);
    });
    buffer2.update(cx, |buffer, _| {
        assert_eq!(buffer.text(), "one\ntwo\nthree\n");
        assert_eq!(buffer.line_ending(), LineEnding::Windows);
    });

    // Change a file's line endings on disk from unix to windows. The buffer's
    // state updates correctly.
    fs.save(
        path!("/dir/file1").as_ref(),
        &"aaa\nb\nc\n".into(),
        LineEnding::Windows,
    )
    .await
    .unwrap();
    cx.executor().run_until_parked();
    buffer1.update(cx, |buffer, _| {
        assert_eq!(buffer.text(), "aaa\nb\nc\n");
        assert_eq!(buffer.line_ending(), LineEnding::Windows);
    });

    // Save a file with windows line endings. The file is written correctly.
    buffer2.update(cx, |buffer, cx| {
        buffer.set_text("one\ntwo\nthree\nfour\n", cx);
    });
    project
        .update(cx, |project, cx| project.save_buffer(buffer2, cx))
        .await
        .unwrap();
    assert_eq!(
        fs.load(path!("/dir/file2").as_ref()).await.unwrap(),
        "one\r\ntwo\r\nthree\r\nfour\r\n",
    );
}

#[gpui::test]
async fn test_line_ending_user_settings_on_format(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let cases = [
        (
            "default",
            None,
            [
                ("crlf_file.rs", LineEnding::Windows),
                ("lf_file.rs", LineEnding::Unix),
                ("no_newline.rs", LineEnding::default()),
            ],
        ),
        (
            "detect",
            Some(LineEndingSetting::Detect),
            [
                ("crlf_file.rs", LineEnding::Windows),
                ("lf_file.rs", LineEnding::Unix),
                ("no_newline.rs", LineEnding::default()),
            ],
        ),
        (
            "prefer_lf",
            Some(LineEndingSetting::PreferLf),
            [
                ("crlf_file.rs", LineEnding::Windows),
                ("lf_file.rs", LineEnding::Unix),
                ("no_newline.rs", LineEnding::Unix),
            ],
        ),
        (
            "prefer_crlf",
            Some(LineEndingSetting::PreferCrlf),
            [
                ("crlf_file.rs", LineEnding::Windows),
                ("lf_file.rs", LineEnding::Unix),
                ("no_newline.rs", LineEnding::Windows),
            ],
        ),
        (
            "enforce_lf",
            Some(LineEndingSetting::EnforceLf),
            [
                ("crlf_file.rs", LineEnding::Unix),
                ("lf_file.rs", LineEnding::Unix),
                ("no_newline.rs", LineEnding::Unix),
            ],
        ),
        (
            "enforce_crlf",
            Some(LineEndingSetting::EnforceCrlf),
            [
                ("crlf_file.rs", LineEnding::Windows),
                ("lf_file.rs", LineEnding::Windows),
                ("no_newline.rs", LineEnding::Windows),
            ],
        ),
    ];

    for (case_name, line_ending_setting, expected_line_endings) in cases {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/dir"),
            json!({
                "crlf_file.rs": "one\r\ntwo\r\nthree\r\n",
                "lf_file.rs": "one\ntwo\nthree\n",
                "no_newline.rs": "single line",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let language_registry = project.read_with(cx, |project, _| project.languages().clone());
        language_registry.add(rust_lang());
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.line_ending = line_ending_setting;
                });
            });
        });
        cx.executor().run_until_parked();

        assert_line_endings_after_format(
            cx,
            &project,
            worktree_id,
            case_name,
            &expected_line_endings,
        )
        .await;
    }
}

#[gpui::test]
async fn test_line_ending_editorconfig_on_format_and_save(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let cases = [
        (
            "editorconfig lf",
            "lf",
            "crlf_file.rs",
            LineEnding::Windows,
            [
                ("crlf_file.rs", LineEnding::Unix),
                ("lf_file.rs", LineEnding::Unix),
                ("no_newline.rs", LineEnding::Unix),
            ],
            "one\ntwo\nthree\n",
        ),
        (
            "editorconfig crlf",
            "crlf",
            "lf_file.rs",
            LineEnding::Unix,
            [
                ("crlf_file.rs", LineEnding::Windows),
                ("lf_file.rs", LineEnding::Windows),
                ("no_newline.rs", LineEnding::Windows),
            ],
            "one\r\ntwo\r\nthree\r\n",
        ),
    ];

    for (
        case_name,
        editorconfig_end_of_line,
        buffer_path,
        initial_line_ending,
        expected_line_endings,
        expected_saved_contents,
    ) in cases
    {
        let file_system = FakeFs::new(cx.executor());
        file_system
            .insert_tree(
                path!("/dir"),
                json!({
                    ".editorconfig": format!("root = true\n[*.rs]\nend_of_line = {editorconfig_end_of_line}\n"),
                    "crlf_file.rs": "one\r\ntwo\r\nthree\r\n",
                    "lf_file.rs": "one\ntwo\nthree\n",
                    "no_newline.rs": "single line",
                }),
            )
            .await;

        let project = Project::test(file_system.clone(), [path!("/dir").as_ref()], cx).await;
        let language_registry = project.read_with(cx, |project, _| project.languages().clone());
        language_registry.add(rust_lang());
        cx.executor().run_until_parked();
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path(buffer_path)), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, _| {
            assert_eq!(buffer.line_ending(), initial_line_ending);
        });

        assert_line_endings_after_format(
            cx,
            &project,
            worktree_id,
            case_name,
            &expected_line_endings,
        )
        .await;

        project
            .update(cx, |project, cx| project.save_buffer(buffer, cx))
            .await
            .unwrap();
        let saved_path = PathBuf::from(path!("/dir")).join(buffer_path);
        assert_eq!(
            file_system.load(&saved_path).await.unwrap(),
            expected_saved_contents,
        );
    }
}

#[gpui::test]
async fn test_line_ending_initialization_for_new_buffers(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let cases = [
        (Some(LineEndingSetting::Detect), LineEnding::default()),
        (Some(LineEndingSetting::PreferLf), LineEnding::Unix),
        (Some(LineEndingSetting::PreferCrlf), LineEnding::Windows),
        (Some(LineEndingSetting::EnforceLf), LineEnding::Unix),
        (Some(LineEndingSetting::EnforceCrlf), LineEnding::Windows),
    ];

    for (line_ending_setting, expected_line_ending) in cases {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), json!({})).await;

        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.line_ending = line_ending_setting;
                });
            });
        });
        cx.executor().run_until_parked();

        let created_buffer = project
            .update(cx, |project, cx| project.create_buffer(None, false, cx))
            .unwrap()
            .await;
        created_buffer.update(cx, |buffer, _| {
            assert_eq!(buffer.line_ending(), expected_line_ending);
        });

        let local_buffer = project.update(cx, |project, cx| {
            project.create_local_buffer("single line", None, false, cx)
        });
        local_buffer.update(cx, |buffer, _| {
            assert_eq!(buffer.line_ending(), expected_line_ending);
        });

        let opened_missing_buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/dir/new_file.rs"), cx)
            })
            .await
            .unwrap();
        opened_missing_buffer.update(cx, |buffer, _| {
            assert_eq!(buffer.line_ending(), expected_line_ending);
        });
    }
}

async fn assert_line_endings_after_format(
    cx: &mut gpui::TestAppContext,
    project: &Entity<Project>,
    worktree_id: WorktreeId,
    case_name: &str,
    expected_line_endings: &[(&str, LineEnding)],
) {
    for (path, expected_line_ending) in expected_line_endings {
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path(path)), cx)
            })
            .await
            .unwrap();
        let mut buffers = HashSet::default();
        buffers.insert(buffer.clone());
        project
            .update(cx, |project, cx| {
                project.format(
                    buffers,
                    project::lsp_store::LspFormatTarget::Buffers,
                    false,
                    project::lsp_store::FormatTrigger::Save,
                    cx,
                )
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, _| {
            assert_eq!(
                buffer.line_ending(),
                *expected_line_ending,
                "unexpected line ending for {path} in {case_name}"
            );
        });
    }
}

#[gpui::test]
async fn test_grouped_diagnostics(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.rs": "
                fn foo(mut v: Vec<usize>) {
                    for x in &v {
                        v.push(1);
                    }
                }
            "
            .unindent(),
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/a.rs"), cx))
        .await
        .unwrap();

    let buffer_uri = Uri::from_file_path(path!("/dir/a.rs")).unwrap();
    let error_1_related_information: Arc<[lsp::DiagnosticRelatedInformation]> =
        Arc::from([lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: buffer_uri.clone(),
                range: lsp::Range::new(lsp::Position::new(1, 8), lsp::Position::new(1, 9)),
            },
            message: "error 1 hint 1".to_string(),
        }]);
    let error_2_related_information: Arc<[lsp::DiagnosticRelatedInformation]> = Arc::from([
        lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: buffer_uri.clone(),
                range: lsp::Range::new(lsp::Position::new(1, 13), lsp::Position::new(1, 15)),
            },
            message: "error 2 hint 1".to_string(),
        },
        lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: buffer_uri.clone(),
                range: lsp::Range::new(lsp::Position::new(1, 13), lsp::Position::new(1, 15)),
            },
            message: "error 2 hint 2".to_string(),
        },
    ]);
    let error_1_hint_related_information: Arc<[lsp::DiagnosticRelatedInformation]> =
        Arc::from([lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: buffer_uri.clone(),
                range: lsp::Range::new(lsp::Position::new(1, 8), lsp::Position::new(1, 9)),
            },
            message: "original diagnostic".to_string(),
        }]);
    let error_2_hint_related_information: Arc<[lsp::DiagnosticRelatedInformation]> =
        Arc::from([lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: buffer_uri.clone(),
                range: lsp::Range::new(lsp::Position::new(2, 8), lsp::Position::new(2, 17)),
            },
            message: "original diagnostic".to_string(),
        }]);
    let message = lsp::PublishDiagnosticsParams {
        uri: buffer_uri,
        diagnostics: vec![
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(1, 8), lsp::Position::new(1, 9)),
                severity: Some(DiagnosticSeverity::WARNING),
                message: lsp::DiagnosticMessage::from("error 1"),
                related_information: Some(error_1_related_information.to_vec()),
                ..lsp::Diagnostic::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(1, 8), lsp::Position::new(1, 9)),
                severity: Some(DiagnosticSeverity::HINT),
                message: lsp::DiagnosticMessage::from("error 1 hint 1"),
                related_information: Some(error_1_hint_related_information.to_vec()),
                ..lsp::Diagnostic::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(2, 8), lsp::Position::new(2, 17)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::from("error 2"),
                related_information: Some(error_2_related_information.to_vec()),
                ..lsp::Diagnostic::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(1, 13), lsp::Position::new(1, 15)),
                severity: Some(DiagnosticSeverity::HINT),
                message: lsp::DiagnosticMessage::from("error 2 hint 1"),
                related_information: Some(error_2_hint_related_information.to_vec()),
                ..lsp::Diagnostic::default()
            },
            lsp::Diagnostic {
                range: lsp::Range::new(lsp::Position::new(1, 13), lsp::Position::new(1, 15)),
                severity: Some(DiagnosticSeverity::HINT),
                message: lsp::DiagnosticMessage::from("error 2 hint 2"),
                related_information: Some(error_2_hint_related_information.to_vec()),
                ..lsp::Diagnostic::default()
            },
        ],
        version: None,
    };

    lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.update_diagnostics(
                LanguageServerId(0),
                message,
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
        })
        .unwrap();
    let buffer = buffer.update(cx, |buffer, _| buffer.snapshot());

    assert_eq!(
        buffer
            .diagnostic_entries_in_range(0..buffer.len(), false)
            .map(|entry| entry.clone().map_coordinates(|range| {
                range.start.to_point(&buffer)..range.end.to_point(&buffer)
            }))
            .collect::<Vec<_>>(),
        &[
            DiagnosticEntry {
                range: Point::new(1, 8)..Point::new(1, 9),
                related_information: expected_related_information(&error_1_related_information),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::WARNING,
                    message: "error 1".into(),
                    group_id: 1,
                    is_primary: true,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            },
            DiagnosticEntry {
                range: Point::new(1, 8)..Point::new(1, 9),
                related_information: expected_related_information(
                    &error_1_hint_related_information
                ),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::HINT,
                    message: "error 1 hint 1".into(),
                    group_id: 1,
                    is_primary: false,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            },
            DiagnosticEntry {
                range: Point::new(1, 13)..Point::new(1, 15),
                related_information: expected_related_information(
                    &error_2_hint_related_information
                ),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::HINT,
                    message: "error 2 hint 1".into(),
                    group_id: 0,
                    is_primary: false,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            },
            DiagnosticEntry {
                range: Point::new(1, 13)..Point::new(1, 15),
                related_information: expected_related_information(
                    &error_2_hint_related_information
                ),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::HINT,
                    message: "error 2 hint 2".into(),
                    group_id: 0,
                    is_primary: false,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            },
            DiagnosticEntry {
                range: Point::new(2, 8)..Point::new(2, 17),
                related_information: expected_related_information(&error_2_related_information),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::ERROR,
                    message: "error 2".into(),
                    group_id: 0,
                    is_primary: true,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            }
        ]
    );

    assert_eq!(
        buffer.diagnostic_group::<Point>(0).collect::<Vec<_>>(),
        &[
            DiagnosticEntry {
                range: Point::new(1, 13)..Point::new(1, 15),
                related_information: expected_related_information(
                    &error_2_hint_related_information
                ),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::HINT,
                    message: "error 2 hint 1".into(),
                    group_id: 0,
                    is_primary: false,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            },
            DiagnosticEntry {
                range: Point::new(1, 13)..Point::new(1, 15),
                related_information: expected_related_information(
                    &error_2_hint_related_information
                ),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::HINT,
                    message: "error 2 hint 2".into(),
                    group_id: 0,
                    is_primary: false,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            },
            DiagnosticEntry {
                range: Point::new(2, 8)..Point::new(2, 17),
                related_information: expected_related_information(&error_2_related_information),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::ERROR,
                    message: "error 2".into(),
                    group_id: 0,
                    is_primary: true,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            }
        ]
    );

    assert_eq!(
        buffer.diagnostic_group::<Point>(1).collect::<Vec<_>>(),
        &[
            DiagnosticEntry {
                range: Point::new(1, 8)..Point::new(1, 9),
                related_information: expected_related_information(&error_1_related_information),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::WARNING,
                    message: "error 1".into(),
                    group_id: 1,
                    is_primary: true,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            },
            DiagnosticEntry {
                range: Point::new(1, 8)..Point::new(1, 9),
                related_information: expected_related_information(
                    &error_1_hint_related_information
                ),
                diagnostic: Diagnostic {
                    severity: DiagnosticSeverity::HINT,
                    message: "error 1 hint 1".into(),
                    group_id: 1,
                    is_primary: false,
                    source_kind: DiagnosticSourceKind::Pushed,
                    ..Diagnostic::default()
                },
            },
        ]
    );
}

#[gpui::test]
async fn test_lsp_rename_notifications(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
            "two": {
                "two.rs": "const TWO: usize = one::ONE + one::ONE;"
            }

        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let watched_paths = lsp::FileOperationRegistrationOptions {
        filters: vec![
            FileOperationFilter {
                scheme: Some("file".to_owned()),
                pattern: lsp::FileOperationPattern {
                    glob: "**/*.rs".to_owned(),
                    matches: Some(lsp::FileOperationPatternKind::File),
                    options: None,
                },
            },
            FileOperationFilter {
                scheme: Some("file".to_owned()),
                pattern: lsp::FileOperationPattern {
                    glob: "**/**".to_owned(),
                    matches: Some(lsp::FileOperationPatternKind::Folder),
                    options: None,
                },
            },
        ],
    };
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                workspace: Some(lsp::WorkspaceServerCapabilities {
                    workspace_folders: None,
                    file_operations: Some(lsp::WorkspaceFileOperationsServerCapabilities {
                        did_rename: Some(watched_paths.clone()),
                        will_rename: Some(watched_paths),
                        ..lsp::WorkspaceFileOperationsServerCapabilities::default()
                    }),
                }),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let _ = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();
    let response = project.update(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap();
        let entry = worktree
            .read(cx)
            .entry_for_path(rel_path("one.rs"))
            .unwrap();
        project.rename_entry(
            entry.id,
            (worktree.read(cx).id(), rel_path("three.rs")).into(),
            cx,
        )
    });
    let expected_edit = lsp::WorkspaceEdit {
        changes: None,
        document_changes: Some(DocumentChanges::Edits({
            vec![TextDocumentEdit {
                edits: vec![lsp::Edit::Plain(lsp::TextEdit {
                    range: lsp::Range {
                        start: lsp::Position {
                            line: 0,
                            character: 1,
                        },
                        end: lsp::Position {
                            line: 0,
                            character: 3,
                        },
                    },
                    new_text: "This is not a drill".to_owned(),
                })],
                text_document: lsp::OptionalVersionedTextDocumentIdentifier {
                    uri: Uri::from_str(uri!("file:///dir/two/two.rs")).unwrap(),
                    version: Some(1337),
                },
            }]
        })),
        change_annotations: None,
    };
    let resolved_workspace_edit = Arc::new(OnceLock::new());
    fake_server
        .set_request_handler::<WillRenameFiles, _, _>({
            let resolved_workspace_edit = resolved_workspace_edit.clone();
            let expected_edit = expected_edit.clone();
            move |params, _| {
                let resolved_workspace_edit = resolved_workspace_edit.clone();
                let expected_edit = expected_edit.clone();
                async move {
                    assert_eq!(params.files.len(), 1);
                    assert_eq!(params.files[0].old_uri, uri!("file:///dir/one.rs"));
                    assert_eq!(params.files[0].new_uri, uri!("file:///dir/three.rs"));
                    resolved_workspace_edit.set(expected_edit.clone()).unwrap();
                    Ok(Some(expected_edit))
                }
            }
        })
        .next()
        .await
        .unwrap();
    let _ = response.await.unwrap();
    fake_server
        .handle_notification::<DidRenameFiles, _>(|params, _| {
            assert_eq!(params.files.len(), 1);
            assert_eq!(params.files[0].old_uri, uri!("file:///dir/one.rs"));
            assert_eq!(params.files[0].new_uri, uri!("file:///dir/three.rs"));
        })
        .next()
        .await
        .unwrap();
    assert_eq!(resolved_workspace_edit.get(), Some(&expected_edit));
}

#[gpui::test]
async fn test_dynamic_call_hierarchy_followups_use_prepared_server(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "fn one() {}",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "file-call-hierarchy".to_string(),
                    method: "textDocument/prepareCallHierarchy".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "rust", "scheme": "file" }],
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    let item = lsp::CallHierarchyItem {
        name: "one".to_string(),
        kind: lsp::SymbolKind::FUNCTION,
        tags: None,
        detail: None,
        uri: Uri::from_file_path(path!("/dir/one.rs")).unwrap(),
        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 11)),
        selection_range: lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 6)),
        data: None,
    };
    let _prepare_requests = fake_server
        .set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let item = item.clone();
            move |_, _| {
                let item = item.clone();
                async move { Ok(Some(vec![item])) }
            }
        });
    let incoming_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _incoming_requests = fake_server
        .set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            let incoming_request_count = incoming_request_count.clone();
            move |_, _| {
                incoming_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });
    let outgoing_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _outgoing_requests = fake_server
        .set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
            let outgoing_request_count = outgoing_request_count.clone();
            move |_, _| {
                outgoing_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });

    let items = project
        .update(cx, |project, cx| {
            project.prepare_call_hierarchy(&buffer, 0, cx)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(items.len(), 1);
    let item = items.into_iter().next().unwrap();

    project
        .update(cx, |project, cx| project.incoming_calls(item.clone(), cx))
        .await
        .unwrap()
        .unwrap();
    project
        .update(cx, |project, cx| project.outgoing_calls(item, cx))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(incoming_request_count.load(atomic::Ordering::SeqCst), 1);
    assert_eq!(outgoing_request_count.load(atomic::Ordering::SeqCst), 1);
}

#[gpui::test]
async fn test_dynamic_rename_registration_routes_prepare_rename(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![
                    lsp::Registration {
                        id: "file-rename".to_string(),
                        method: "textDocument/rename".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "language": "rust", "scheme": "file" }],
                            "prepareProvider": true,
                        })),
                    },
                    lsp::Registration {
                        id: "untitled-rename".to_string(),
                        method: "textDocument/rename".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "language": "rust", "scheme": "untitled" }],
                            "prepareProvider": false,
                        })),
                    },
                ],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    let _prepare_rename_requests = fake_server
        .set_request_handler::<lsp::request::PrepareRenameRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::PrepareRenameResponse::Range(lsp::Range::new(
                lsp::Position::new(0, 6),
                lsp::Position::new(0, 9),
            ))))
        });

    let response = project
        .update(cx, |project, cx| {
            project.prepare_rename(buffer.clone(), 7, cx)
        })
        .await
        .unwrap();
    let PrepareRenameResponse::Success { range, .. } = response else {
        panic!("expected prepare rename request, got {response:?}");
    };
    let range = buffer.update(cx, |buffer, _| range.to_offset(buffer));
    assert_eq!(range, 6..9);
}

#[gpui::test]
async fn test_dynamic_rename_registration_without_prepare_provider_skips_prepare_rename(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![
                    lsp::Registration {
                        id: "file-rename".to_string(),
                        method: "textDocument/rename".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "language": "rust", "scheme": "file" }],
                            "prepareProvider": false,
                        })),
                    },
                    lsp::Registration {
                        id: "untitled-rename".to_string(),
                        method: "textDocument/rename".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "language": "rust", "scheme": "untitled" }],
                            "prepareProvider": true,
                        })),
                    },
                ],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    let prepare_rename_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _prepare_rename_requests = fake_server
        .set_request_handler::<lsp::request::PrepareRenameRequest, _, _>({
            let prepare_rename_request_count = prepare_rename_request_count.clone();
            move |_, _| {
                prepare_rename_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move {
                    Ok(Some(lsp::PrepareRenameResponse::Range(lsp::Range::new(
                        lsp::Position::new(0, 6),
                        lsp::Position::new(0, 9),
                    ))))
                }
            }
        });

    let response = project
        .update(cx, |project, cx| {
            project.prepare_rename(buffer.clone(), 7, cx)
        })
        .await
        .unwrap();

    assert_matches!(
        response,
        PrepareRenameResponse::OnlyUnpreparedRenameSupported
    );
    assert_eq!(
        prepare_rename_request_count.load(atomic::Ordering::SeqCst),
        0
    );
}

#[gpui::test]
async fn test_prepare_rename_prefers_server_with_prepare_support(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut unprepared_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "unprepared-rename-server",
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Right(lsp::RenameOptions {
                    prepare_provider: Some(false),
                    work_done_progress_options: lsp::WorkDoneProgressOptions::default(),
                })),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );
    let mut prepared_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "prepared-rename-server",
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Right(lsp::RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: lsp::WorkDoneProgressOptions::default(),
                })),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();
    let unprepared_server = unprepared_servers.next().await.unwrap();
    let prepared_server = prepared_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let unprepared_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _unprepared_requests = unprepared_server
        .set_request_handler::<lsp::request::PrepareRenameRequest, _, _>({
            let unprepared_request_count = unprepared_request_count.clone();
            move |_, _| {
                unprepared_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });
    let _prepared_requests = prepared_server
        .set_request_handler::<lsp::request::PrepareRenameRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::PrepareRenameResponse::Range(lsp::Range::new(
                lsp::Position::new(0, 6),
                lsp::Position::new(0, 9),
            ))))
        });
    let unprepared_rename_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _unprepared_rename_requests = unprepared_server
        .set_request_handler::<lsp::request::Rename, _, _>({
            let unprepared_rename_request_count = unprepared_rename_request_count.clone();
            move |_, _| {
                unprepared_rename_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });
    let prepared_rename_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _prepared_rename_requests = prepared_server
        .set_request_handler::<lsp::request::Rename, _, _>({
            let prepared_rename_request_count = prepared_rename_request_count.clone();
            move |_, _| {
                prepared_rename_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });

    let response = project
        .update(cx, |project, cx| {
            project.prepare_rename(buffer.clone(), 7, cx)
        })
        .await
        .unwrap();

    let PrepareRenameResponse::Success {
        range,
        language_server_id,
    } = response
    else {
        panic!("expected the prepare-capable server to serve the request, got {response:?}");
    };
    let range = buffer.update(cx, |buffer, _| range.to_offset(buffer));
    assert_eq!(range, 6..9);
    assert_eq!(language_server_id, Some(prepared_server.server.server_id()),);
    assert_eq!(unprepared_request_count.load(atomic::Ordering::SeqCst), 0);

    project
        .update(cx, |project, cx| {
            project.perform_rename(buffer, 7, "TWO".to_string(), language_server_id, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        unprepared_rename_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected rename not to switch back to the first rename-capable server",
    );
    assert_eq!(
        prepared_rename_request_count.load(atomic::Ordering::SeqCst),
        1,
        "expected rename to use the server that prepared it",
    );
}

#[gpui::test]
async fn test_perform_rename_falls_back_when_prepared_server_is_gone(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let rename_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _rename_requests = fake_server.set_request_handler::<lsp::request::Rename, _, _>({
        let rename_request_count = rename_request_count.clone();
        move |params, _| {
            rename_request_count.fetch_add(1, atomic::Ordering::SeqCst);
            async move {
                assert_eq!(params.new_name, "TWO");
                Ok(Some(lsp::WorkspaceEdit {
                    changes: Some(
                        [(
                            lsp::Uri::from_file_path(path!("/dir/one.rs")).unwrap(),
                            vec![lsp::TextEdit::new(
                                lsp::Range::new(lsp::Position::new(0, 6), lsp::Position::new(0, 9)),
                                "TWO".to_string(),
                            )],
                        )]
                        .into_iter()
                        .collect(),
                    ),
                    ..lsp::WorkspaceEdit::default()
                }))
            }
        }
    });

    let transaction = project
        .update(cx, |project, cx| {
            project.perform_rename(
                buffer.clone(),
                7,
                "TWO".to_string(),
                Some(LanguageServerId(4242)),
                cx,
            )
        })
        .await
        .unwrap()
        .0;

    assert_eq!(
        rename_request_count.load(atomic::Ordering::SeqCst),
        1,
        "expected the rename to fall back to the live rename-capable server",
    );
    assert_eq!(
        transaction.len(),
        1,
        "expected a transaction for the renamed buffer",
    );
    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.text()),
        "const TWO: usize = 1;"
    );
}

#[gpui::test]
async fn test_perform_rename_falls_back_when_server_unregisters_rename(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut dynamic_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "dynamic-rename-server",
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );
    let mut static_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "static-rename-server",
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();
    let dynamic_server = dynamic_servers.next().await.unwrap();
    let static_server = static_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    dynamic_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "file-rename".to_string(),
                    method: "textDocument/rename".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "rust", "scheme": "file" }],
                        "prepareProvider": false,
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    let dynamic_rename_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _dynamic_rename_requests = dynamic_server
        .set_request_handler::<lsp::request::Rename, _, _>({
            let dynamic_rename_request_count = dynamic_rename_request_count.clone();
            move |_, _| {
                dynamic_rename_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });
    let static_rename_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _static_rename_requests =
        static_server.set_request_handler::<lsp::request::Rename, _, _>({
            let static_rename_request_count = static_rename_request_count.clone();
            move |params, _| {
                static_rename_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move {
                    assert_eq!(params.new_name, "TWO");
                    Ok(None)
                }
            }
        });

    dynamic_server
        .request::<lsp::request::UnregisterCapability>(
            lsp::UnregistrationParams {
                unregisterations: vec![lsp::Unregistration {
                    id: "file-rename".to_string(),
                    method: "textDocument/rename".to_string(),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    let dynamic_server_id = dynamic_server.server.server_id();
    project
        .update(cx, |project, cx| {
            project.perform_rename(
                buffer.clone(),
                7,
                "TWO".to_string(),
                Some(dynamic_server_id),
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(
        dynamic_rename_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected no rename request for the server that unregistered its rename capability",
    );
    assert_eq!(
        static_rename_request_count.load(atomic::Ordering::SeqCst),
        1,
        "expected the rename to fall back to the rename-capable server",
    );
}

#[gpui::test]
async fn test_dynamic_formatting_registrations_honor_document_selectors(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current),
                ));
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let  value = 1;" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let format_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _format_requests = fake_server.set_request_handler::<lsp::request::Formatting, _, _>({
        let format_request_count = format_request_count.clone();
        move |_, _| {
            format_request_count.fetch_add(1, atomic::Ordering::SeqCst);
            async move { Ok(None) }
        }
    });
    let format_buffer = |cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            project.format(
                HashSet::from_iter([buffer.clone()]),
                project::lsp_store::LspFormatTarget::Buffers,
                false,
                project::lsp_store::FormatTrigger::Manual,
                cx,
            )
        })
    };

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "untitled-formatting".to_string(),
                    method: "textDocument/formatting".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "rust", "scheme": "untitled" }],
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    format_buffer(cx).await.unwrap();
    assert_eq!(
        format_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected no formatting request for a buffer outside the registration's selector",
    );

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "file-formatting".to_string(),
                    method: "textDocument/formatting".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "rust", "scheme": "file" }],
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    format_buffer(cx).await.unwrap();
    assert_eq!(
        format_request_count.load(atomic::Ordering::SeqCst),
        1,
        "expected a formatting request once a matching registration exists",
    );
}

#[gpui::test]
async fn test_dynamic_formatting_registration_with_pattern_only_selector(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current),
                ));
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let  value = 1;" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let format_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _format_requests = fake_server.set_request_handler::<lsp::request::Formatting, _, _>({
        let format_request_count = format_request_count.clone();
        move |_, _| {
            format_request_count.fetch_add(1, atomic::Ordering::SeqCst);
            async move { Ok(None) }
        }
    });

    let register_formatting = async |id: &str, pattern: &str| {
        fake_server
            .request::<lsp::request::RegisterCapability>(
                lsp::RegistrationParams {
                    registrations: vec![lsp::Registration {
                        id: id.to_string(),
                        method: "textDocument/formatting".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "pattern": pattern }],
                        })),
                    }],
                },
                DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await
            .into_response()
            .unwrap();
    };
    let format = async |cx: &mut gpui::TestAppContext| {
        project
            .update(cx, |project, cx| {
                project.format(
                    HashSet::from_iter([buffer.clone()]),
                    project::lsp_store::LspFormatTarget::Buffers,
                    false,
                    project::lsp_store::FormatTrigger::Manual,
                    cx,
                )
            })
            .await
            .unwrap();
    };

    register_formatting("pattern-only-formatting", "**/*.nomatch").await;
    cx.executor().run_until_parked();
    format(cx).await;
    assert_eq!(
        format_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected a pattern-only filter not matching the buffer's path not to route the formatting request",
    );

    register_formatting("matching-pattern-formatting", "**/*.rs").await;
    cx.executor().run_until_parked();
    format(cx).await;
    assert_eq!(
        format_request_count.load(atomic::Ordering::SeqCst),
        1,
        "expected a pattern-only filter matching the buffer's path to route the formatting request",
    );
}

#[gpui::test]
async fn test_dynamic_formatting_registration_with_empty_selector_matches_nothing(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current),
                ));
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let  value = 1;" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let format_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _format_requests = fake_server.set_request_handler::<lsp::request::Formatting, _, _>({
        let format_request_count = format_request_count.clone();
        move |_, _| {
            format_request_count.fetch_add(1, atomic::Ordering::SeqCst);
            async move { Ok(None) }
        }
    });

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "empty-selector-formatting".to_string(),
                    method: "textDocument/formatting".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [],
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    project
        .update(cx, |project, cx| {
            project.format(
                HashSet::from_iter([buffer.clone()]),
                project::lsp_store::LspFormatTarget::Buffers,
                false,
                project::lsp_store::FormatTrigger::Manual,
                cx,
            )
        })
        .await
        .unwrap();
    assert_eq!(
        format_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected an empty document selector to match no buffers",
    );
}

#[gpui::test]
async fn test_dynamic_formatting_registration_honors_language_selector(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current),
                ));
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let  value = 1;" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let format_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _format_requests = fake_server.set_request_handler::<lsp::request::Formatting, _, _>({
        let format_request_count = format_request_count.clone();
        move |_, _| {
            format_request_count.fetch_add(1, atomic::Ordering::SeqCst);
            async move { Ok(None) }
        }
    });
    let format_buffer = |cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            project.format(
                HashSet::from_iter([buffer.clone()]),
                project::lsp_store::LspFormatTarget::Buffers,
                false,
                project::lsp_store::FormatTrigger::Manual,
                cx,
            )
        })
    };

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "plaintext-formatting".to_string(),
                    method: "textDocument/formatting".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "plaintext" }],
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    format_buffer(cx).await.unwrap();
    assert_eq!(
        format_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected no formatting request for a registration with a different language filter",
    );

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "rust-formatting".to_string(),
                    method: "textDocument/formatting".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "rust" }],
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    format_buffer(cx).await.unwrap();
    assert_eq!(
        format_request_count.load(atomic::Ordering::SeqCst),
        1,
        "expected a formatting request once a registration with the buffer's language id exists",
    );
}

#[gpui::test]
async fn test_dynamic_range_formatting_registrations_honor_document_selectors(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(settings::LanguageServerFormatterSpecifier::Current),
                ));
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.rs": "let  value = 1;" }))
        .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let range_format_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _range_format_requests = fake_server
        .set_request_handler::<lsp::request::RangeFormatting, _, _>({
            let range_format_request_count = range_format_request_count.clone();
            move |_, _| {
                range_format_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(None) }
            }
        });
    let (buffer_id, range) = buffer.read_with(cx, |buffer, _| {
        (
            buffer.remote_id(),
            buffer.anchor_before(0)..buffer.anchor_after(buffer.len()),
        )
    });
    let format_ranges = |cx: &mut gpui::TestAppContext| {
        let ranges = std::collections::BTreeMap::from_iter([(buffer_id, vec![range.clone()])]);
        project.update(cx, |project, cx| {
            project.format(
                HashSet::from_iter([buffer.clone()]),
                project::lsp_store::LspFormatTarget::Ranges(ranges),
                false,
                project::lsp_store::FormatTrigger::Manual,
                cx,
            )
        })
    };

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "untitled-range-formatting".to_string(),
                    method: "textDocument/rangeFormatting".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "rust", "scheme": "untitled" }],
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    format_ranges(cx).await.unwrap();
    assert_eq!(
        range_format_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected no range formatting request for a buffer outside the registration's selector",
    );

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "file-range-formatting".to_string(),
                    method: "textDocument/rangeFormatting".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "rust", "scheme": "file" }],
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    format_ranges(cx).await.unwrap();
    assert_eq!(
        range_format_request_count.load(atomic::Ordering::SeqCst),
        1,
        "expected a range formatting request once a matching registration exists",
    );
}

#[gpui::test]
async fn test_dynamic_on_type_formatting_registration_routes_matching_trigger(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities::default(),
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![
                    lsp::Registration {
                        id: "file-on-type-formatting".to_string(),
                        method: "textDocument/onTypeFormatting".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "language": "rust", "scheme": "file" }],
                            "firstTriggerCharacter": ";",
                        })),
                    },
                    lsp::Registration {
                        id: "untitled-on-type-formatting".to_string(),
                        method: "textDocument/onTypeFormatting".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "language": "rust", "scheme": "untitled" }],
                            "firstTriggerCharacter": ":",
                        })),
                    },
                ],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    let on_type_format_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _on_type_format_requests = fake_server
        .set_request_handler::<lsp::request::OnTypeFormatting, _, _>({
            let on_type_format_request_count = on_type_format_request_count.clone();
            move |params, _| {
                on_type_format_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                assert_eq!(params.ch, ";");
                async move { Ok(None) }
            }
        });

    let on_type_format = project
        .update(cx, |project, cx| {
            project.on_type_format(buffer.clone(), 7, ";".to_string(), false, cx)
        })
        .expect("matching dynamic registration should support on-type formatting");
    let response = on_type_format.await.unwrap();

    assert!(response.is_none());
    assert_eq!(
        on_type_format_request_count.load(atomic::Ordering::SeqCst),
        1
    );
}

#[gpui::test]
async fn test_rename(cx: &mut gpui::TestAppContext) {
    // hi
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
            "two.rs": "const TWO: usize = one::ONE + one::ONE;"
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Right(lsp::RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let response = project.update(cx, |project, cx| {
        project.prepare_rename(buffer.clone(), 7, cx)
    });
    fake_server
        .set_request_handler::<lsp::request::PrepareRenameRequest, _, _>(|params, _| async move {
            assert_eq!(
                params.text_document.uri.as_str(),
                uri!("file:///dir/one.rs")
            );
            assert_eq!(params.position, lsp::Position::new(0, 7));
            Ok(Some(lsp::PrepareRenameResponse::Range(lsp::Range::new(
                lsp::Position::new(0, 6),
                lsp::Position::new(0, 9),
            ))))
        })
        .next()
        .await
        .unwrap();
    let response = response.await.unwrap();
    let PrepareRenameResponse::Success {
        range,
        language_server_id,
    } = response
    else {
        panic!("{:?}", response);
    };
    let range = buffer.update(cx, |buffer, _| range.to_offset(buffer));
    assert_eq!(range, 6..9);

    let response = project.update(cx, |project, cx| {
        project.perform_rename(
            buffer.clone(),
            7,
            "THREE".to_string(),
            language_server_id,
            cx,
        )
    });
    fake_server
        .set_request_handler::<lsp::request::Rename, _, _>(|params, _| async move {
            assert_eq!(
                params.text_document_position.text_document.uri.as_str(),
                uri!("file:///dir/one.rs")
            );
            assert_eq!(
                params.text_document_position.position,
                lsp::Position::new(0, 7)
            );
            assert_eq!(params.new_name, "THREE");
            Ok(Some(lsp::WorkspaceEdit {
                changes: Some(
                    [
                        (
                            lsp::Uri::from_file_path(path!("/dir/one.rs")).unwrap(),
                            vec![lsp::TextEdit::new(
                                lsp::Range::new(lsp::Position::new(0, 6), lsp::Position::new(0, 9)),
                                "THREE".to_string(),
                            )],
                        ),
                        (
                            lsp::Uri::from_file_path(path!("/dir/two.rs")).unwrap(),
                            vec![
                                lsp::TextEdit::new(
                                    lsp::Range::new(
                                        lsp::Position::new(0, 24),
                                        lsp::Position::new(0, 27),
                                    ),
                                    "THREE".to_string(),
                                ),
                                lsp::TextEdit::new(
                                    lsp::Range::new(
                                        lsp::Position::new(0, 35),
                                        lsp::Position::new(0, 38),
                                    ),
                                    "THREE".to_string(),
                                ),
                            ],
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            }))
        })
        .next()
        .await
        .unwrap();
    let mut transaction = response.await.unwrap().0;
    assert_eq!(transaction.len(), 2);
    assert_eq!(
        transaction
            .remove_entry(&buffer)
            .unwrap()
            .0
            .update(cx, |buffer, _| buffer.text()),
        "const THREE: usize = 1;"
    );
    assert_eq!(
        transaction
            .into_keys()
            .next()
            .unwrap()
            .update(cx, |buffer, _| buffer.text()),
        "const TWO: usize = one::THREE + one::THREE;"
    );
}

// Regression test for https://github.com/zed-industries/zed/issues/59077:
// a "rename symbol" whose workspace edit also renames the file used to swap the
// two files' contents. The edited content must end up in the renamed file, and
// the open buffer must follow the rename regardless of the order the filesystem
// watcher reports the change (hence the seed iterations).
#[gpui::test(iterations = 30)]
async fn test_rename_that_also_renames_file(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Right(lsp::RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/one.rs"), cx)
        })
        .await
        .unwrap();

    let fake_server = fake_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    let response = project.update(cx, |project, cx| {
        project.perform_rename(buffer.clone(), 7, "THREE".to_string(), None, cx)
    });
    fake_server
        .set_request_handler::<lsp::request::Rename, _, _>(|_params, _| async move {
            Ok(Some(lsp::WorkspaceEdit {
                changes: None,
                document_changes: Some(DocumentChanges::Operations(vec![
                    lsp::DocumentChangeOperation::Edit(lsp::TextDocumentEdit {
                        text_document: lsp::OptionalVersionedTextDocumentIdentifier {
                            uri: Uri::from_file_path(path!("/dir/one.rs")).unwrap(),
                            version: None,
                        },
                        edits: vec![lsp::Edit::Plain(lsp::TextEdit::new(
                            lsp::Range::new(lsp::Position::new(0, 6), lsp::Position::new(0, 9)),
                            "THREE".to_string(),
                        ))],
                    }),
                    lsp::DocumentChangeOperation::Op(lsp::ResourceOp::Rename(lsp::RenameFile {
                        old_uri: Uri::from_file_path(path!("/dir/one.rs")).unwrap(),
                        new_uri: Uri::from_file_path(path!("/dir/three.rs")).unwrap(),
                        options: None,
                        annotation_id: None,
                    })),
                ])),
                change_annotations: None,
            }))
        })
        .next()
        .await
        .unwrap();
    response.await.unwrap();
    cx.executor().run_until_parked();

    // The renamed file must contain the edited content, not the stale pre-edit
    // content, and the old file must be gone (no content swap).
    assert_eq!(
        fs.load(Path::new(path!("/dir/three.rs"))).await.unwrap(),
        "const THREE: usize = 1;"
    );
    assert!(
        fs.load(Path::new(path!("/dir/one.rs"))).await.is_err(),
        "old file should not exist after the rename"
    );

    // The buffer should follow the rename to the new path, hold the edited
    // content, and be saved (so it can't be written back to the old path).
    buffer.read_with(cx, |buffer, _cx| {
        assert_eq!(buffer.text(), "const THREE: usize = 1;");
        assert_eq!(
            buffer.file().unwrap().path().as_ref(),
            rel_path("three.rs"),
            "buffer should be associated with the renamed file"
        );
        assert!(
            !buffer.is_dirty(),
            "buffer should be saved after the rename"
        );
    });
}

#[gpui::test]
async fn test_search(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "const ONE: usize = 1;",
            "two.rs": "const TWO: usize = one::ONE + one::ONE;",
            "three.rs": "const THREE: usize = one::ONE + two::TWO;",
            "four.rs": "const FOUR: usize = one::ONE + three::THREE;",
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "TWO",
                false,
                true,
                false,
                Default::default(),
                Default::default(),
                false,
                None
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/two.rs").to_string(), vec![6..9]),
            (path!("dir/three.rs").to_string(), vec![37..40])
        ])
    );

    let buffer_4 = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/four.rs"), cx)
        })
        .await
        .unwrap();
    buffer_4.update(cx, |buffer, cx| {
        let text = "two::TWO";
        buffer.edit([(20..28, text), (31..43, text)], None, cx);
    });

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "TWO",
                false,
                true,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/two.rs").to_string(), vec![6..9]),
            (path!("dir/three.rs").to_string(), vec![37..40]),
            (path!("dir/four.rs").to_string(), vec![25..28, 36..39])
        ])
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "THREE",
                false,
                true,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([(path!("dir/three.rs").to_string(), vec![6..11])])
    );
}

#[gpui::test]
async fn test_search_without_symlinks(cx: &mut TestAppContext) {
    init_test(cx);
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.scan_symlinks = Some(settings::ScanSymlinksSetting::Always);
            settings.project.worktree.file_scan_inclusions =
                Some(SplicingVec::from(vec!["*included.txt".to_string()]));
        });
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "app": {
                ".git": {},
                ".gitignore": "ignored.txt\nincluded.txt\nsrc-ignored-alias/\n",
                "local.txt": "hit",
                "src": { "real.txt": "hit", "ignored.txt": "hit", "included.txt": "hit" }
            },
            "lib": { "shared.txt": "hit" },
            "other": { "outside.txt": "hit" }
        }),
    )
    .await;
    fs.insert_symlink(path!("/root/app/alias.txt"), "local.txt".into())
        .await;
    fs.insert_symlink(path!("/root/app/alias-dir"), "src".into())
        .await;
    // Sort this after `src`, not another symlink. Jumping past a previous
    // symlink can skip the ignored directory and its included file together.
    fs.insert_symlink(path!("/root/app/src-ignored-alias"), "src".into())
        .await;
    fs.insert_symlink(path!("/root/app/lib"), "../lib".into())
        .await;
    fs.insert_symlink(path!("/root/lib/nested"), "../other".into())
        .await;
    fs.insert_symlink(
        path!("/root/app/external.txt"),
        "../other/outside.txt".into(),
    )
    .await;
    let project = Project::test(
        fs,
        [path!("/root/app").as_ref(), path!("/root/lib").as_ref()],
        cx,
    )
    .await;
    let (_invisible, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/other"), false, cx)
        })
        .await
        .expect("open invisible worktree");
    cx.run_until_parked();

    project
        .update(cx, |project, cx| {
            let path = project.find_project_path(path!("app/src-ignored-alias"), cx)?;
            let entry = project.entry_for_path(&path, cx)?;
            assert!(entry.is_ignored && !entry.is_always_included);
            project.expand_entry(path.worktree_id, entry.id, cx)
        })
        .expect("ignored symlink")
        .await
        .expect("expand ignored symlink");

    let query = |scope| {
        SearchQuery::text(
            "hit",
            false,
            false,
            false,
            PathMatcher::new(["app/**"], PathStyle::local()).expect("valid glob"),
            Default::default(),
            true,
            scope,
        )
        .expect("valid query")
    };
    let ordinary = search(
        &project,
        query(SearchScope::Project {
            skip_symlinks: false,
        }),
        cx,
    )
    .await
    .expect("ordinary search");
    assert!(ordinary.contains_key(path!("app/alias.txt")));
    assert!(ordinary.contains_key(path!("app/alias-dir/real.txt")));
    assert!(ordinary.contains_key(path!("app/alias-dir/included.txt")));
    assert!(ordinary.contains_key(path!("app/src-ignored-alias/included.txt")));
    assert!(!ordinary.contains_key(path!("app/src/ignored.txt")));
    assert!(ordinary.contains_key(path!("app/lib/shared.txt")));
    assert!(ordinary.contains_key(path!("app/external.txt")));
    assert!(ordinary.contains_key(path!("app/lib/nested/outside.txt")));

    let restricted = search(
        &project,
        query(SearchScope::Project {
            skip_symlinks: true,
        }),
        cx,
    )
    .await
    .expect("restricted search");
    assert_eq!(
        restricted,
        HashMap::from_iter([
            (path!("app/local.txt").to_string(), vec![0..3]),
            (path!("app/src/real.txt").to_string(), vec![0..3]),
            (path!("app/src/included.txt").to_string(), vec![0..3]),
        ])
    );
}

#[gpui::test]
async fn test_search_without_symlinks_in_linked_root(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "app": { "local.txt": "hit" } }))
        .await;
    fs.insert_symlink(path!("/root/linked"), "app".into()).await;
    fs.insert_symlink(path!("/root/app/alias.txt"), "local.txt".into())
        .await;
    let project = Project::test(fs, [path!("/root/linked").as_ref()], cx).await;
    let query = SearchQuery::text(
        "hit",
        false,
        false,
        false,
        Default::default(),
        Default::default(),
        false,
        SearchScope::Project {
            skip_symlinks: true,
        },
    )
    .expect("valid query");
    let results = search(&project, query, cx)
        .await
        .expect("search linked root");
    assert_eq!(
        results,
        HashMap::from_iter([(path!("linked/local.txt").to_string(), vec![0..3])])
    );
}

#[gpui::test]
async fn test_search_without_symlinks_after_rescan(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "app": {
                "file.txt": "hit",
                "link": { "child.txt": "hit" },
                "local": { "child.txt": "hit" }
            },
            "outside": { "child.txt": "hit" }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/root/app").as_ref()], cx).await;

    fs.insert_symlink(path!("/root/app/file.txt"), "local/child.txt".into())
        .await;
    fs.insert_symlink(path!("/root/app/link"), "../outside".into())
        .await;
    cx.run_until_parked();

    let query = SearchQuery::text(
        "hit",
        false,
        false,
        false,
        Default::default(),
        Default::default(),
        false,
        SearchScope::Project {
            skip_symlinks: true,
        },
    )
    .expect("valid query");
    let results = search(&project, query, cx)
        .await
        .expect("restricted search");

    assert_eq!(
        results,
        HashMap::from_iter([(path!("app/local/child.txt").to_string(), vec![0..3])])
    );
}

#[gpui::test]
async fn test_search_without_symlinks_before_file_limit(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({ "app": { "b.txt": "hit" }, "outside.txt": "hit" }),
    )
    .await;
    fs.insert_symlink(path!("/root/app/a.txt"), "../outside.txt".into())
        .await;
    fs.insert_symlink(path!("/root/app/alias.txt"), "b.txt".into())
        .await;
    fs.insert_symlink(path!("/root/app/also.txt"), "b.txt".into())
        .await;
    let project = Project::test(fs.clone(), [path!("/root/app").as_ref()], cx).await;
    let mut open_buffers = Vec::new();
    for path in [
        path!("/root/app/a.txt"),
        path!("/root/app/alias.txt"),
        path!("/root/app/also.txt"),
    ] {
        open_buffers.push(
            project
                .update(cx, |project, cx| project.open_local_buffer(path, cx))
                .await
                .expect("open link"),
        );
    }
    // The worktree still identifies both open files as symlinks, even though
    // one link is now broken and the other has been replaced by a regular file.
    fs.pause_events();
    fs.insert_symlink(path!("/root/app/alias.txt"), "missing.txt".into())
        .await;
    fs.remove_file(path!("/root/app/also.txt").as_ref(), Default::default())
        .await
        .expect("remove symlink");
    fs.insert_file(path!("/root/app/also.txt"), b"hit".to_vec())
        .await;
    let query = SearchQuery::text(
        "hit",
        false,
        false,
        false,
        Default::default(),
        Default::default(),
        false,
        SearchScope::Project {
            skip_symlinks: true,
        },
    )
    .expect("valid query");
    let results = project.update(cx, |project, cx| {
        Search::local(
            fs.clone(),
            project.buffer_store().clone(),
            project.worktree_store(),
            1,
            cx,
        )
        .into_handle(query, cx)
        .matching_buffers(cx)
    });
    let (buffer, _) = results.rx.recv().await.expect("local match");
    assert_eq!(
        buffer.read_with(cx, |buffer, cx| buffer.file().expect("file").full_path(cx)),
        PathBuf::from(path!("app/b.txt"))
    );
    assert!(results.rx.recv().await.is_err());
    fs.unpause_events_and_flush();
}

#[gpui::test]
async fn test_search_multiline_crlf(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "crlf.rs": "alpha\r\nbeta\r\ngamma",
            "lf.rs": "alpha\nbeta\ngamma",
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    // A query with CRLF line endings should match buffers regardless of their
    // on-disk line endings (buffers always store normalized `\n`).
    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "alpha\r\nbeta",
                false,
                true,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/crlf.rs").to_string(), vec![0..10]),
            (path!("dir/lf.rs").to_string(), vec![0..10]),
        ])
    );

    // The reverse: a query with LF line endings should match a file that is
    // stored with CRLF line endings on disk.
    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "alpha\nbeta",
                false,
                true,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/crlf.rs").to_string(), vec![0..10]),
            (path!("dir/lf.rs").to_string(), vec![0..10]),
        ])
    );
}

#[gpui::test]
async fn test_search_reports_limit_when_only_file_is_truncated(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({ "one.txt": "x\n".repeat(Search::MAX_SEARCH_RESULT_RANGES + 2) }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let query = SearchQuery::text(
        "x",
        false,
        false,
        false,
        Default::default(),
        Default::default(),
        false,
        None,
    )
    .unwrap();

    let search_results = project.update(cx, |project, cx| project.search(query, cx));
    let mut reported_matches = 0;
    let mut limit_reached = false;
    while let Ok(result) = search_results.rx.recv().await {
        match result {
            SearchResult::Buffer { ranges, .. } => reported_matches += ranges.len(),
            SearchResult::LimitReached => limit_reached = true,
            SearchResult::WaitingForScan | SearchResult::Searching => {}
        }
    }

    assert_eq!(reported_matches, Search::MAX_SEARCH_RESULT_RANGES + 1);
    assert!(
        limit_reached,
        "Truncating the only matching file should report that the limit was reached"
    );
}

#[gpui::test]
async fn test_search_with_inclusions(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let search_query = "file";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": r#"// Rust file one"#,
            "one.ts": r#"// TypeScript file one"#,
            "two.rs": r#"// Rust file two"#,
            "two.ts": r#"// TypeScript file two"#,
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    assert!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                PathMatcher::new(&["*.odd".to_owned()], PathStyle::local()).unwrap(),
                Default::default(),
                false,
                None
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap()
        .is_empty(),
        "If no inclusions match, no files should be returned"
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                PathMatcher::new(&["*.rs".to_owned()], PathStyle::local()).unwrap(),
                Default::default(),
                false,
                None
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.rs").to_string(), vec![8..12]),
            (path!("dir/two.rs").to_string(), vec![8..12]),
        ]),
        "Rust only search should give only Rust files"
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                PathMatcher::new(&["*.ts".to_owned(), "*.odd".to_owned()], PathStyle::local())
                    .unwrap(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.ts").to_string(), vec![14..18]),
            (path!("dir/two.ts").to_string(), vec![14..18]),
        ]),
        "TypeScript only search should give only TypeScript files, even if other inclusions don't match anything"
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                PathMatcher::new(
                    &["*.rs".to_owned(), "*.ts".to_owned(), "*.odd".to_owned()],
                    PathStyle::local()
                )
                .unwrap(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/two.ts").to_string(), vec![14..18]),
            (path!("dir/one.rs").to_string(), vec![8..12]),
            (path!("dir/one.ts").to_string(), vec![14..18]),
            (path!("dir/two.rs").to_string(), vec![8..12]),
        ]),
        "Rust and typescript search should give both Rust and TypeScript files, even if other inclusions don't match anything"
    );
}

#[gpui::test]
async fn test_search_with_exclusions(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let search_query = "file";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": r#"// Rust file one"#,
            "one.ts": r#"// TypeScript file one"#,
            "two.rs": r#"// Rust file two"#,
            "two.ts": r#"// TypeScript file two"#,
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                Default::default(),
                PathMatcher::new(&["*.odd".to_owned()], PathStyle::local()).unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.rs").to_string(), vec![8..12]),
            (path!("dir/one.ts").to_string(), vec![14..18]),
            (path!("dir/two.rs").to_string(), vec![8..12]),
            (path!("dir/two.ts").to_string(), vec![14..18]),
        ]),
        "If no exclusions match, all files should be returned"
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                Default::default(),
                PathMatcher::new(&["*.rs".to_owned()], PathStyle::local()).unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.ts").to_string(), vec![14..18]),
            (path!("dir/two.ts").to_string(), vec![14..18]),
        ]),
        "Rust exclusion search should give only TypeScript files"
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                Default::default(),
                PathMatcher::new(&["*.ts".to_owned(), "*.odd".to_owned()], PathStyle::local())
                    .unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.rs").to_string(), vec![8..12]),
            (path!("dir/two.rs").to_string(), vec![8..12]),
        ]),
        "TypeScript exclusion search should give only Rust files, even if other exclusions don't match anything"
    );

    assert!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                Default::default(),
                PathMatcher::new(
                    &["*.rs".to_owned(), "*.ts".to_owned(), "*.odd".to_owned()],
                    PathStyle::local(),
                )
                .unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap()
        .is_empty(),
        "Rust and typescript exclusion should give no files, even if other exclusions don't match anything"
    );
}

#[gpui::test]
async fn test_search_with_buffer_exclusions(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let search_query = "file";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": r#"// Rust file one"#,
            "one.ts": r#"// TypeScript file one"#,
            "two.rs": r#"// Rust file two"#,
            "two.ts": r#"// TypeScript file two"#,
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let path_style = PathStyle::local();
    let _buffer = project.update(cx, |project, cx| {
        project.create_local_buffer("file", None, false, cx)
    });

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                Default::default(),
                PathMatcher::new(&["*.odd".to_owned()], path_style).unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.rs").to_string(), vec![8..12]),
            (path!("dir/one.ts").to_string(), vec![14..18]),
            (path!("dir/two.rs").to_string(), vec![8..12]),
            (path!("dir/two.ts").to_string(), vec![14..18]),
        ]),
        "If no exclusions match, all files should be returned"
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                Default::default(),
                PathMatcher::new(&["*.rs".to_owned()], path_style).unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.ts").to_string(), vec![14..18]),
            (path!("dir/two.ts").to_string(), vec![14..18]),
        ]),
        "Rust exclusion search should give only TypeScript files"
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                Default::default(),
                PathMatcher::new(&["*.ts".to_owned(), "*.odd".to_owned()], path_style).unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.rs").to_string(), vec![8..12]),
            (path!("dir/two.rs").to_string(), vec![8..12]),
        ]),
        "TypeScript exclusion search should give only Rust files, even if other exclusions don't match anything"
    );

    assert!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                Default::default(),
                PathMatcher::new(
                    &["*.rs".to_owned(), "*.ts".to_owned(), "*.odd".to_owned()],
                    PathStyle::local(),
                )
                .unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap()
        .is_empty(),
        "Rust and typescript exclusion should give no files, even if other exclusions don't match anything"
    );
}

#[gpui::test]
async fn test_search_with_exclusions_and_inclusions(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let search_query = "file";

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": r#"// Rust file one"#,
            "one.ts": r#"// TypeScript file one"#,
            "two.rs": r#"// Rust file two"#,
            "two.ts": r#"// TypeScript file two"#,
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    assert!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                PathMatcher::new(&["*.odd".to_owned()], PathStyle::local()).unwrap(),
                PathMatcher::new(&["*.odd".to_owned()], PathStyle::local()).unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap()
        .is_empty(),
        "If both no exclusions and inclusions match, exclusions should win and return nothing"
    );

    assert!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                PathMatcher::new(&["*.ts".to_owned()], PathStyle::local()).unwrap(),
                PathMatcher::new(&["*.ts".to_owned()], PathStyle::local()).unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap()
        .is_empty(),
        "If both TypeScript exclusions and inclusions match, exclusions should win and return nothing files."
    );

    assert!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                PathMatcher::new(&["*.ts".to_owned(), "*.odd".to_owned()], PathStyle::local())
                    .unwrap(),
                PathMatcher::new(&["*.ts".to_owned(), "*.odd".to_owned()], PathStyle::local())
                    .unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap()
        .is_empty(),
        "Non-matching inclusions and exclusions should not change that."
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                search_query,
                false,
                true,
                false,
                PathMatcher::new(&["*.ts".to_owned(), "*.odd".to_owned()], PathStyle::local())
                    .unwrap(),
                PathMatcher::new(&["*.rs".to_owned(), "*.odd".to_owned()], PathStyle::local())
                    .unwrap(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.ts").to_string(), vec![14..18]),
            (path!("dir/two.ts").to_string(), vec![14..18]),
        ]),
        "Non-intersecting TypeScript inclusions and Rust exclusions should return TypeScript files"
    );
}

#[gpui::test]
async fn test_search_multiple_worktrees_with_inclusions(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/worktree-a"),
        json!({
            "haystack.rs": r#"// NEEDLE"#,
            "haystack.ts": r#"// NEEDLE"#,
        }),
    )
    .await;
    fs.insert_tree(
        path!("/worktree-b"),
        json!({
            "haystack.rs": r#"// NEEDLE"#,
            "haystack.ts": r#"// NEEDLE"#,
        }),
    )
    .await;

    let path_style = PathStyle::local();
    let project = Project::test(
        fs.clone(),
        [path!("/worktree-a").as_ref(), path!("/worktree-b").as_ref()],
        cx,
    )
    .await;

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "NEEDLE",
                false,
                true,
                false,
                PathMatcher::new(&["worktree-a/*.rs".to_owned()], path_style).unwrap(),
                Default::default(),
                true,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([(path!("worktree-a/haystack.rs").to_string(), vec![3..9])]),
        "should only return results from included worktree"
    );
    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "NEEDLE",
                false,
                true,
                false,
                PathMatcher::new(&["worktree-b/*.rs".to_owned()], path_style).unwrap(),
                Default::default(),
                true,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([(path!("worktree-b/haystack.rs").to_string(), vec![3..9])]),
        "should only return results from included worktree"
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "NEEDLE",
                false,
                true,
                false,
                PathMatcher::new(&["*.ts".to_owned()], path_style).unwrap(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("worktree-a/haystack.ts").to_string(), vec![3..9]),
            (path!("worktree-b/haystack.ts").to_string(), vec![3..9])
        ]),
        "should return results from both worktrees"
    );
}

#[gpui::test]
async fn test_search_in_gitignored_dirs(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".git": {},
            ".gitignore": "**/target\n/node_modules\n",
            "target": {
                "index.txt": "index_key:index_value"
            },
            "node_modules": {
                "eslint": {
                    "index.ts": "const eslint_key = 'eslint value'",
                    "package.json": r#"{ "some_key": "some value" }"#,
                },
                "prettier": {
                    "index.ts": "const prettier_key = 'prettier value'",
                    "package.json": r#"{ "other_key": "other value" }"#,
                },
            },
            "package.json": r#"{ "main_key": "main value" }"#,
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    let query = "key";
    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                query,
                false,
                false,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([(path!("dir/package.json").to_string(), vec![8..11])]),
        "Only one non-ignored file should have the query"
    );

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let path_style = PathStyle::local();
    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                query,
                false,
                false,
                true,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/package.json").to_string(), vec![8..11]),
            (path!("dir/target/index.txt").to_string(), vec![6..9]),
            (
                path!("dir/node_modules/prettier/package.json").to_string(),
                vec![9..12]
            ),
            (
                path!("dir/node_modules/prettier/index.ts").to_string(),
                vec![15..18]
            ),
            (
                path!("dir/node_modules/eslint/index.ts").to_string(),
                vec![13..16]
            ),
            (
                path!("dir/node_modules/eslint/package.json").to_string(),
                vec![8..11]
            ),
        ]),
        "Unrestricted search with ignored directories should find every file with the query"
    );

    let files_to_include =
        PathMatcher::new(&["node_modules/prettier/**".to_owned()], path_style).unwrap();
    let files_to_exclude = PathMatcher::new(&["*.ts".to_owned()], path_style).unwrap();
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                query,
                false,
                false,
                true,
                files_to_include,
                files_to_exclude,
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([(
            path!("dir/node_modules/prettier/package.json").to_string(),
            vec![9..12]
        )]),
        "With search including ignored prettier directory and excluding TS files, only one file should be found"
    );
}

#[gpui::test]
async fn test_visibility_for_paths_in_gitignored_dirs(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".git": {},
            ".gitignore": ".checkouts/\n",
            "src": {
                "main.rs": "fn main() {}"
            },
            ".checkouts": {
                "worktrees": {
                    "foo": {
                        "README.md": "hello"
                    }
                }
            },
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        let root = PathBuf::from(path!("/dir"));
        let file = PathBuf::from(path!("/dir/src/main.rs"));
        let ignored_dir = PathBuf::from(path!("/dir/.checkouts/worktrees/foo"));
        let file_in_ignored_dir = PathBuf::from(path!("/dir/.checkouts/worktrees/foo/README.md"));

        assert_eq!(
            project.visibility_for_paths(std::slice::from_ref(&root.as_path()), true, cx),
            Some(true)
        );
        assert_eq!(
            project.visibility_for_paths(std::slice::from_ref(&file.as_path()), true, cx),
            Some(true)
        );
        assert_eq!(
            project.visibility_for_subpaths(std::slice::from_ref(&file.as_path()), cx),
            Some(true)
        );

        // Paths inside gitignored directories aren't scanned, so they aren't
        // considered contained by the project; opening one should behave like
        // opening an unrelated path.
        for path in [&ignored_dir, &file_in_ignored_dir] {
            assert_eq!(
                project.visibility_for_paths(std::slice::from_ref(&path.as_path()), true, cx),
                None,
                "{path:?} should not be considered contained"
            );
            assert_eq!(
                project.visibility_for_paths(std::slice::from_ref(&path.as_path()), false, cx),
                None,
                "{path:?} should not be considered contained"
            );
            assert_eq!(
                project.visibility_for_subpaths(std::slice::from_ref(&path.as_path()), cx),
                None,
                "{path:?} should not be considered a contained subpath"
            );
        }
    });
}

#[gpui::test]
async fn test_search_with_unicode(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "one.rs": "// ПРИВЕТ? привет!",
            "two.rs": "// ПРИВЕТ.",
            "three.rs": "// привет",
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let unicode_case_sensitive_query = SearchQuery::text(
        "привет",
        false,
        true,
        false,
        Default::default(),
        Default::default(),
        false,
        None,
    );
    assert_matches!(unicode_case_sensitive_query, Ok(SearchQuery::Text { .. }));
    assert_eq!(
        search(&project, unicode_case_sensitive_query.unwrap(), cx)
            .await
            .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.rs").to_string(), vec![17..29]),
            (path!("dir/three.rs").to_string(), vec![3..15]),
        ])
    );

    let unicode_case_insensitive_query = SearchQuery::text(
        "привет",
        false,
        false,
        false,
        Default::default(),
        Default::default(),
        false,
        None,
    );
    assert_matches!(
        unicode_case_insensitive_query,
        Ok(SearchQuery::Regex { .. })
    );
    assert_eq!(
        search(&project, unicode_case_insensitive_query.unwrap(), cx)
            .await
            .unwrap(),
        HashMap::from_iter([
            (path!("dir/one.rs").to_string(), vec![3..15, 17..29]),
            (path!("dir/two.rs").to_string(), vec![3..15]),
            (path!("dir/three.rs").to_string(), vec![3..15]),
        ])
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "привет.",
                false,
                false,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([(path!("dir/two.rs").to_string(), vec![3..16]),])
    );
}

#[gpui::test]
async fn test_search_in_unopened_non_utf8_files(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let text = "// 你好世界 hello\n// 这是一个中文注释，包含很多汉字，用来帮助编码检测器正确判断文件编码。\n// 编码检测需要足够多的中文内容才能可靠工作。\n";

    let gb2312 = encoding_rs::Encoding::for_label(b"gb2312").unwrap();
    assert_eq!(gb2312, encoding_rs::GBK);
    let (gbk_bytes, _, had_errors) = gb2312.encode(text);
    assert!(!had_errors);

    let korean_text = "// 안녕하세요 세계 hello\n// 이것은 한국어 주석입니다. 인코딩 감지기가 파일 인코딩을 올바르게 판단할 수 있도록 충분히 많은 한글 내용을 담고 있습니다.\n// 인코딩 감지는 충분한 한국어 내용이 있어야 안정적으로 작동합니다.\n";
    let (euc_kr_bytes, _, had_errors) = encoding_rs::EUC_KR.encode(korean_text);
    assert!(!had_errors);

    let mut utf16_bytes = vec![0xFF, 0xFE];
    utf16_bytes.extend(text.encode_utf16().flat_map(|u| u.to_le_bytes()));

    let mut binary_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    binary_bytes.extend_from_slice(text.as_bytes());

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "utf8.rs": text,
        }),
    )
    .await;
    fs.insert_file(path!("/dir/gbk.rs"), gbk_bytes.into_owned())
        .await;
    fs.insert_file(path!("/dir/euc_kr.rs"), euc_kr_bytes.into_owned())
        .await;
    fs.insert_file(path!("/dir/utf16.rs"), utf16_bytes).await;
    fs.insert_file(path!("/dir/binary.dat"), binary_bytes).await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "世界",
                false,
                true,
                false,
                PathMatcher::default(),
                PathMatcher::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/utf8.rs").to_string(), vec![9..15]),
            (path!("dir/gbk.rs").to_string(), vec![9..15]),
            (path!("dir/utf16.rs").to_string(), vec![9..15]),
        ])
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "HELLO",
                false,
                false,
                false,
                PathMatcher::default(),
                PathMatcher::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([
            (path!("dir/utf8.rs").to_string(), vec![16..21]),
            (path!("dir/gbk.rs").to_string(), vec![16..21]),
            (path!("dir/euc_kr.rs").to_string(), vec![26..31]),
            (path!("dir/utf16.rs").to_string(), vec![16..21]),
        ])
    );

    assert_eq!(
        search(
            &project,
            SearchQuery::text(
                "세계",
                false,
                true,
                false,
                PathMatcher::default(),
                PathMatcher::default(),
                false,
                None,
            )
            .unwrap(),
            cx
        )
        .await
        .unwrap(),
        HashMap::from_iter([(path!("dir/euc_kr.rs").to_string(), vec![19..25])])
    );
}

#[gpui::test]
async fn test_create_entry(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/one/two",
        json!({
            "three": {
                "a.txt": "",
                "four": {}
            },
            "c.rs": ""
        }),
    )
    .await;

    let project = Project::test(fs.clone(), ["/one/two/three".as_ref()], cx).await;
    project
        .update(cx, |project, cx| {
            let id = project.worktrees(cx).next().unwrap().read(cx).id();
            project.create_entry((id, rel_path("b..")), true, cx)
        })
        .await
        .unwrap()
        .into_included()
        .unwrap();

    assert_eq!(
        fs.paths(true),
        vec![
            PathBuf::from(path!("/")),
            PathBuf::from(path!("/one")),
            PathBuf::from(path!("/one/two")),
            PathBuf::from(path!("/one/two/c.rs")),
            PathBuf::from(path!("/one/two/three")),
            PathBuf::from(path!("/one/two/three/a.txt")),
            PathBuf::from(path!("/one/two/three/b..")),
            PathBuf::from(path!("/one/two/three/four")),
        ]
    );
}

#[gpui::test]
async fn test_restore_entry_rejects_entries_trashed_outside_worktree(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    // Create two separate directories, which we'll use for different projects,
    // ensuring that trashing a file on one should fail when attempting to
    // restore that same file from the other.
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "project_a": { "a.txt": "" },
            "project_b": { "b.txt": "" },
        }),
    )
    .await;

    let project_a = Project::test(fs.clone(), [path!("/root/project_a").as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), [path!("/root/project_b").as_ref()], cx).await;
    let entry_id = project_b.read_with(cx, |project, cx| {
        let worktree_id = project.worktrees(cx).next().unwrap().read(cx).id();

        project
            .entry_for_path(&(worktree_id, rel_path("b.txt")).into(), cx)
            .unwrap()
            .id
    });

    let trash_id = project_b
        .update(cx, |project, cx| project.trash_entry(entry_id, cx))
        .unwrap()
        .await
        .unwrap();

    let worktree_a_id = project_a.read_with(cx, |project, cx| {
        project.worktrees(cx).next().unwrap().read(cx).id()
    });

    assert_eq!(
        project_a
            .update(cx, |project, cx| {
                project.restore_entry(worktree_a_id, trash_id, cx)
            })
            .await
            .unwrap_err()
            .to_string(),
        "trashed entry is outside of the worktree"
    );
    assert_eq!(
        fs.trashed_paths(),
        vec![PathBuf::from(path!("/root/project_b/b.txt"))]
    );
}

#[gpui::test]
async fn test_multiple_language_server_hovers(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.tsx": "a",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(tsx_lang());
    let language_server_names = [
        "TypeScriptServer",
        "TailwindServer",
        "ESLintServer",
        "NoHoverCapabilitiesServer",
        "DuplicateTypeScriptServer",
    ];
    let mut language_servers = [
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[0],
                capabilities: lsp::ServerCapabilities {
                    hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[1],
                capabilities: lsp::ServerCapabilities {
                    hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[2],
                capabilities: lsp::ServerCapabilities {
                    hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[3],
                capabilities: lsp::ServerCapabilities {
                    hover_provider: None,
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[4],
                capabilities: lsp::ServerCapabilities {
                    hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
    ];

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.tsx"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let mut servers_with_hover_requests = HashMap::default();
    for i in 0..language_server_names.len() {
        let new_server = language_servers[i].next().await.unwrap_or_else(|| {
            panic!(
                "Failed to get language server #{i} with name {}",
                language_server_names[i]
            )
        });
        let new_server_name = new_server.server.name();
        assert!(
            !servers_with_hover_requests.contains_key(&new_server_name),
            "Unexpected: initialized server with the same name twice. Name: `{new_server_name}`"
        );
        match new_server_name.as_ref() {
            "TailwindServer" | "TypeScriptServer" => {
                servers_with_hover_requests.insert(
                    new_server_name.clone(),
                    new_server.set_request_handler::<lsp::request::HoverRequest, _, _>(
                        move |_, _| {
                            let name = new_server_name.clone();
                            async move {
                                Ok(Some(lsp::Hover {
                                    contents: lsp::HoverContents::Scalar(
                                        lsp::MarkedString::String(format!("{name} hover")),
                                    ),
                                    range: None,
                                }))
                            }
                        },
                    ),
                );
            }
            "DuplicateTypeScriptServer" => {
                servers_with_hover_requests.insert(
                    new_server_name,
                    new_server.set_request_handler::<lsp::request::HoverRequest, _, _>(
                        |_, _| async move {
                            Ok(Some(lsp::Hover {
                                contents: lsp::HoverContents::Scalar(lsp::MarkedString::String(
                                    "TypeScriptServer hover".to_string(),
                                )),
                                range: None,
                            }))
                        },
                    ),
                );
            }
            "ESLintServer" => {
                servers_with_hover_requests.insert(
                    new_server_name,
                    new_server.set_request_handler::<lsp::request::HoverRequest, _, _>(
                        |_, _| async move { Ok(None) },
                    ),
                );
            }
            "NoHoverCapabilitiesServer" => {
                let _never_handled = new_server
                    .set_request_handler::<lsp::request::HoverRequest, _, _>(|_, _| async move {
                        panic!(
                            "Should not call for hovers server with no corresponding capabilities"
                        )
                    });
            }
            unexpected => panic!("Unexpected server name: {unexpected}"),
        }
    }

    let hover_task = project.update(cx, |project, cx| {
        project.hover(&buffer, Point::new(0, 0), cx)
    });
    let _: Vec<()> = futures::future::join_all(servers_with_hover_requests.into_values().map(
        |mut hover_request| async move {
            hover_request
                .next()
                .await
                .expect("All hover requests should have been triggered")
        },
    ))
    .await;
    assert_eq!(
        vec!["TailwindServer hover", "TypeScriptServer hover"],
        hover_task
            .await
            .into_iter()
            .flatten()
            .map(|hover| hover.contents.iter().map(|block| &block.text).join("|"))
            .sorted()
            .collect::<Vec<_>>(),
        "Should receive unique hover responses from all related servers with hover capabilities"
    );
}

#[gpui::test]
async fn test_hovers_with_empty_parts(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "a",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let fake_server = fake_language_servers
        .next()
        .await
        .expect("failed to get the language server");

    let mut request_handled = fake_server.set_request_handler::<lsp::request::HoverRequest, _, _>(
        move |_, _| async move {
            Ok(Some(lsp::Hover {
                contents: lsp::HoverContents::Array(vec![
                    lsp::MarkedString::String("".to_string()),
                    lsp::MarkedString::String("      ".to_string()),
                    lsp::MarkedString::String("\n\n\n".to_string()),
                ]),
                range: None,
            }))
        },
    );

    let hover_task = project.update(cx, |project, cx| {
        project.hover(&buffer, Point::new(0, 0), cx)
    });
    let () = request_handled
        .next()
        .await
        .expect("All hover requests should have been triggered");
    assert_eq!(
        Vec::<String>::new(),
        hover_task
            .await
            .into_iter()
            .flatten()
            .map(|hover| hover.contents.iter().map(|block| &block.text).join("|"))
            .sorted()
            .collect::<Vec<_>>(),
        "Empty hover parts should be ignored"
    );
}

#[gpui::test]
async fn test_code_actions_only_kinds(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "a",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let fake_server = fake_language_servers
        .next()
        .await
        .expect("failed to get the language server");

    let mut request_handled = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(move |_, _| async move {
            Ok(Some(vec![
                lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
                    title: "organize imports".to_string(),
                    kind: Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS),
                    ..lsp::CodeAction::default()
                }),
                lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
                    title: "fix code".to_string(),
                    kind: Some(CodeActionKind::SOURCE_FIX_ALL),
                    ..lsp::CodeAction::default()
                }),
            ]))
        });

    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(
            &buffer,
            0..buffer.read(cx).len(),
            Some(vec![CodeActionKind::SOURCE_ORGANIZE_IMPORTS]),
            cx,
        )
    });

    let () = request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");

    let code_actions = code_actions_task.await.unwrap().unwrap();
    assert_eq!(code_actions.len(), 1);
    assert_eq!(
        code_actions[0].lsp_action.action_kind(),
        Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS)
    );
}

#[gpui::test]
async fn test_code_actions_include_related_information(cx: &mut gpui::TestAppContext) {
    let (project, buffer, _handle, fake_servers) =
        code_action_project(&["test-language-server"], cx).await;
    let fake_server = &fake_servers[0];

    let uri = Uri::from_file_path(path!("/dir/a.ts")).unwrap();
    let other_uri = Uri::from_file_path(path!("/dir/b.ts")).unwrap();
    let related_information = vec![
        lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: uri.clone(),
                range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
            },
            message: "overlapping related diagnostic".to_string(),
        },
        lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: uri.clone(),
                range: lsp::Range::new(lsp::Position::new(0, 2), lsp::Position::new(0, 3)),
            },
            message: "non-overlapping related diagnostic".to_string(),
        },
        // Flattening drops this one, as it points at another file.
        lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: other_uri,
                range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
            },
            message: "related diagnostic in another file".to_string(),
        },
        // Flattening drops this one, as its message is empty.
        lsp::DiagnosticRelatedInformation {
            location: lsp::Location {
                uri: uri.clone(),
                range: lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 4)),
            },
            message: String::new(),
        },
    ];
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri,
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(lsp::NumberOrString::String("test-code".to_string())),
            source: Some("test-language-server".to_string()),
            message: lsp::DiagnosticMessage::from("primary diagnostic"),
            related_information: Some(related_information.clone()),
            data: Some(json!({ "fix_id": "test-fix" })),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    let mut request_handled = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(move |params, _| {
            let related_information = related_information.clone();
            async move {
                assert_eq!(
                    params.context.diagnostics,
                    vec![
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 1)
                            ),
                            severity: Some(DiagnosticSeverity::ERROR),
                            code: Some(lsp::NumberOrString::String("test-code".to_string())),
                            source: Some("test-language-server".to_string()),
                            message: lsp::DiagnosticMessage::from("primary diagnostic"),
                            related_information: Some(related_information),
                            data: Some(json!({ "fix_id": "test-fix" })),
                            ..Default::default()
                        },
                        // The flattened entry is still sent as its own diagnostic.
                        lsp::Diagnostic {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 1)
                            ),
                            severity: Some(DiagnosticSeverity::INFORMATION),
                            code: Some(lsp::NumberOrString::String("test-code".to_string())),
                            source: Some("test-language-server".to_string()),
                            message: lsp::DiagnosticMessage::from("overlapping related diagnostic"),
                            data: Some(json!({ "fix_id": "test-fix" })),
                            ..Default::default()
                        },
                    ]
                );
                Ok(Some(Vec::new()))
            }
        });

    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..1, None, cx)
    });

    request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");
    assert!(code_actions_task.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_code_actions_without_related_information(cx: &mut gpui::TestAppContext) {
    let (project, buffer, _handle, fake_servers) =
        code_action_project(&["test-language-server"], cx).await;
    let fake_server = &fake_servers[0];

    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: Uri::from_file_path(path!("/dir/a.ts")).unwrap(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("test-language-server".to_string()),
            message: lsp::DiagnosticMessage::from("primary diagnostic"),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    let mut request_handled = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(|params, _| async move {
            assert_eq!(
                params.context.diagnostics,
                vec![lsp::Diagnostic {
                    range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
                    severity: Some(DiagnosticSeverity::ERROR),
                    source: Some("test-language-server".to_string()),
                    message: lsp::DiagnosticMessage::from("primary diagnostic"),
                    related_information: None,
                    ..Default::default()
                }]
            );
            Ok(Some(Vec::new()))
        });

    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..1, None, cx)
    });

    request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");
    assert!(code_actions_task.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_code_actions_with_primary_diagnostic_outside_of_the_range(
    cx: &mut gpui::TestAppContext,
) {
    let (project, buffer, _handle, fake_servers) =
        code_action_project(&["test-language-server"], cx).await;
    let fake_server = &fake_servers[0];

    let uri = Uri::from_file_path(path!("/dir/a.ts")).unwrap();
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: uri.clone(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(lsp::NumberOrString::String("test-code".to_string())),
            source: Some("test-language-server".to_string()),
            message: lsp::DiagnosticMessage::from("primary diagnostic"),
            related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                location: lsp::Location {
                    uri,
                    range: lsp::Range::new(lsp::Position::new(0, 2), lsp::Position::new(0, 3)),
                },
                message: "related diagnostic".to_string(),
            }]),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    let mut request_handled = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(|params, _| async move {
            // The primary is out of range, so only the flattened entry is sent.
            assert_eq!(
                params.context.diagnostics,
                vec![lsp::Diagnostic {
                    range: lsp::Range::new(lsp::Position::new(0, 2), lsp::Position::new(0, 3)),
                    severity: Some(DiagnosticSeverity::INFORMATION),
                    code: Some(lsp::NumberOrString::String("test-code".to_string())),
                    source: Some("test-language-server".to_string()),
                    message: lsp::DiagnosticMessage::from("related diagnostic"),
                    related_information: None,
                    ..Default::default()
                }]
            );
            Ok(Some(Vec::new()))
        });

    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 2..3, None, cx)
    });

    request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");
    assert!(code_actions_task.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_code_actions_preserve_supporting_diagnostic_entry(cx: &mut gpui::TestAppContext) {
    let (project, buffer, _handle, fake_servers) =
        code_action_project(&["test-language-server"], cx).await;
    let fake_server = &fake_servers[0];

    let uri = Uri::from_file_path(path!("/dir/a.ts")).unwrap();
    let primary_range = lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1));
    let supporting_range = lsp::Range::new(lsp::Position::new(0, 2), lsp::Position::new(0, 3));
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: uri.clone(),
        version: None,
        diagnostics: vec![
            lsp::Diagnostic {
                range: primary_range,
                severity: Some(DiagnosticSeverity::ERROR),
                code: Some(lsp::NumberOrString::String("test-code".to_string())),
                source: Some("test-language-server".to_string()),
                message: lsp::DiagnosticMessage::from("primary diagnostic"),
                related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                    location: lsp::Location {
                        uri: uri.clone(),
                        range: supporting_range,
                    },
                    message: "supporting diagnostic".to_string(),
                }]),
                ..Default::default()
            },
            // Sorted by severity first, so this is merged into the error's flattened entry.
            lsp::Diagnostic {
                range: supporting_range,
                severity: Some(DiagnosticSeverity::WARNING),
                code: Some(lsp::NumberOrString::String("test-code".to_string())),
                source: Some("test-language-server".to_string()),
                message: lsp::DiagnosticMessage::from("supporting diagnostic"),
                related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                    location: lsp::Location {
                        uri: uri.clone(),
                        range: primary_range,
                    },
                    message: "primary diagnostic".to_string(),
                }]),
                ..Default::default()
            },
        ],
    });
    cx.executor().run_until_parked();

    let mut request_handled = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(
            move |params, _| async move {
                assert_eq!(
                    params.context.diagnostics,
                    vec![
                        lsp::Diagnostic {
                            range: primary_range,
                            severity: Some(DiagnosticSeverity::ERROR),
                            code: Some(lsp::NumberOrString::String("test-code".to_string())),
                            source: Some("test-language-server".to_string()),
                            message: lsp::DiagnosticMessage::from("primary diagnostic"),
                            related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                                location: lsp::Location {
                                    uri: Uri::from_file_path(path!("/dir/a.ts")).unwrap(),
                                    range: supporting_range,
                                },
                                message: "supporting diagnostic".to_string(),
                            }]),
                            ..Default::default()
                        },
                        // With the severity and related information of the supporting diagnostic.
                        lsp::Diagnostic {
                            range: supporting_range,
                            severity: Some(DiagnosticSeverity::WARNING),
                            code: Some(lsp::NumberOrString::String("test-code".to_string())),
                            source: Some("test-language-server".to_string()),
                            message: lsp::DiagnosticMessage::from("supporting diagnostic"),
                            related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                                location: lsp::Location {
                                    uri: Uri::from_file_path(path!("/dir/a.ts")).unwrap(),
                                    range: primary_range,
                                },
                                message: "primary diagnostic".to_string(),
                            }]),
                            ..Default::default()
                        },
                    ]
                );
                Ok(Some(Vec::new()))
            },
        );

    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..4, None, cx)
    });

    request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");
    assert!(code_actions_task.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_code_actions_related_information_follows_edits(cx: &mut gpui::TestAppContext) {
    let (project, buffer, _handle, fake_server) = code_action_project_with(
        FakeLspAdapter {
            name: "test-language-server",
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
        cx,
    )
    .await;

    let uri = Uri::from_file_path(path!("/dir/a.ts")).unwrap();
    let note_line = 5;
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: uri.clone(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(1, 3)),
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("test-language-server".to_string()),
            message: lsp::DiagnosticMessage::from("primary diagnostic"),
            related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                location: lsp::Location {
                    uri,
                    range: lsp::Range::new(
                        lsp::Position::new(note_line, 0),
                        lsp::Position::new(note_line, 3),
                    ),
                },
                message: "note".to_string(),
            }]),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    let inserted_lines = 2;
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "zzz\nzzz\n")], None, cx);
    });
    cx.executor().run_until_parked();

    let mut request_handled = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(
            move |params, _| async move {
                let primary = &params.context.diagnostics[0];
                let flattened_note = &params.context.diagnostics[1];
                let related_note = &primary
                    .related_information
                    .as_ref()
                    .expect("the primary diagnostic carries its related information")[0];

                // Both entries are anchored, so they followed the edit.
                assert_eq!(primary.range.start.line, 1 + inserted_lines);
                assert_eq!(flattened_note.range.start.line, note_line + inserted_lines);

                // The related information of the primary points at the same note as the
                // flattened entry, so it should have followed it.
                assert_eq!(
                    related_note.location.range.start.line, flattened_note.range.start.line,
                    "the same note is reported at two different lines in one request"
                );
                Ok(Some(Vec::new()))
            },
        );

    let buffer_length = buffer.read_with(cx, |buffer, _| buffer.len());
    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..buffer_length, None, cx)
    });

    request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");
    assert!(code_actions_task.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_code_actions_related_information_of_disk_based_diagnostics(
    cx: &mut gpui::TestAppContext,
) {
    let (project, buffer, _handle, fake_server) = code_action_project_with(
        FakeLspAdapter {
            name: "test-language-server",
            disk_based_diagnostics_sources: vec!["disk".into()],
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
        cx,
    )
    .await;

    // The diagnostic below is computed against the file on disk, so its positions have
    // to be moved by this edit, which the buffer has not saved.
    let unsaved_lines = 1;
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "zzz\n")], None, cx);
    });
    cx.executor().run_until_parked();

    let uri = Uri::from_file_path(path!("/dir/a.ts")).unwrap();
    let note_line = 5;
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: uri.clone(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(1, 3)),
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("disk".to_string()),
            message: lsp::DiagnosticMessage::from("primary diagnostic"),
            related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                location: lsp::Location {
                    uri,
                    range: lsp::Range::new(
                        lsp::Position::new(note_line, 0),
                        lsp::Position::new(note_line, 3),
                    ),
                },
                message: "note".to_string(),
            }]),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    let mut request_handled = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(
            move |params, _| async move {
                let primary = &params.context.diagnostics[0];
                let flattened_note = &params.context.diagnostics[1];
                let related_note = &primary
                    .related_information
                    .as_ref()
                    .expect("the primary diagnostic carries its related information")[0];

                assert_eq!(primary.range.start.line, 1 + unsaved_lines);
                assert_eq!(flattened_note.range.start.line, note_line + unsaved_lines);
                assert_eq!(
                    related_note.location.range.start.line, flattened_note.range.start.line,
                    "the related information is moved by the unsaved edits like the rest"
                );
                Ok(Some(Vec::new()))
            },
        );

    let buffer_length = buffer.read_with(cx, |buffer, _| buffer.len());
    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..buffer_length, None, cx)
    });

    request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");
    assert!(code_actions_task.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_code_actions_related_information_drifts_across_merges(cx: &mut gpui::TestAppContext) {
    let (project, buffer, _handle, fake_server) = code_action_project_with(
        FakeLspAdapter {
            name: "test-language-server",
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                diagnostic_provider: Some(lsp::DiagnosticServerCapabilities::Options(
                    lsp::DiagnosticOptions {
                        identifier: Some("test-pull".to_string()),
                        inter_file_dependencies: true,
                        workspace_diagnostics: false,
                        work_done_progress_options: Default::default(),
                    },
                )),
                ..lsp::ServerCapabilities::default()
            },
            initializer: Some(Box::new(|fake_server| {
                fake_server.set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>(
                    |_, _| async move {
                        Ok(lsp::DocumentDiagnosticReportResult::Report(
                            lsp::DocumentDiagnosticReport::Full(
                                lsp::RelatedFullDocumentDiagnosticReport {
                                    related_documents: None,
                                    full_document_diagnostic_report:
                                        lsp::FullDocumentDiagnosticReport {
                                            result_id: None,
                                            items: Vec::new(),
                                        },
                                },
                            ),
                        ))
                    },
                );
            })),
            ..FakeLspAdapter::default()
        },
        cx,
    )
    .await;
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());

    let uri = Uri::from_file_path(path!("/dir/a.ts")).unwrap();
    let note_line = 5;
    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: uri.clone(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(1, 3)),
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("test-language-server".to_string()),
            message: lsp::DiagnosticMessage::from("primary diagnostic"),
            related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                location: lsp::Location {
                    uri,
                    range: lsp::Range::new(
                        lsp::Position::new(note_line, 0),
                        lsp::Position::new(note_line, 3),
                    ),
                },
                message: "note".to_string(),
            }]),
            ..Default::default()
        }],
    });
    cx.executor().run_until_parked();

    // Each round edits the buffer and then pulls diagnostics. The pull reports nothing,
    // so the pushed diagnostic is not replaced but merged: it is re-collected from its
    // anchors, which is what keeps its own range current.
    let mut inserted_lines = 0;
    for lines in ["zzz\nzzz\n", "zzz\nzzz\nzzz\n"] {
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, lines)], None, cx);
        });
        cx.executor().run_until_parked();

        let pull = lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.pull_diagnostics_for_buffer(buffer.clone(), cx)
        });
        pull.await.unwrap();
        cx.executor().run_until_parked();

        inserted_lines += lines.lines().count() as u32;
    }

    let mut request_handled = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(
            move |params, _| async move {
                let primary = &params.context.diagnostics[0];
                let flattened_note = &params.context.diagnostics[1];
                let related_note = &primary
                    .related_information
                    .as_ref()
                    .expect("the primary diagnostic carries its related information")[0];

                // The diagnostic survived both merges, and both of its entries were
                // brought up to date each time.
                assert_eq!(primary.range.start.line, 1 + inserted_lines);
                assert_eq!(flattened_note.range.start.line, note_line + inserted_lines);

                // The related information was cloned as it was published, so the two
                // positions for the same note are now apart by every line inserted since.
                assert_eq!(
                    related_note.location.range.start.line, flattened_note.range.start.line,
                    "the same note is reported at two different lines, {inserted_lines} apart"
                );
                Ok(Some(Vec::new()))
            },
        );

    let buffer_length = buffer.read_with(cx, |buffer, _| buffer.len());
    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..buffer_length, None, cx)
    });

    request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");
    assert!(code_actions_task.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_code_actions_with_related_information_from_multiple_servers(
    cx: &mut gpui::TestAppContext,
) {
    let (project, buffer, _handle, fake_servers) =
        code_action_project(&["first-language-server", "second-language-server"], cx).await;

    let uri = Uri::from_file_path(path!("/dir/a.ts")).unwrap();
    for (index, fake_server) in fake_servers.iter().enumerate() {
        let name = fake_server.server.name();
        let column = index as u32 * 2;
        fake_server.notify::<lsp::notification::PublishDiagnostics>(
            lsp::PublishDiagnosticsParams {
                uri: uri.clone(),
                version: None,
                diagnostics: vec![lsp::Diagnostic {
                    range: lsp::Range::new(
                        lsp::Position::new(0, column),
                        lsp::Position::new(0, column + 1),
                    ),
                    severity: Some(DiagnosticSeverity::ERROR),
                    source: Some(name.to_string()),
                    message: lsp::DiagnosticMessage::from(format!("{name} primary diagnostic")),
                    related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                        location: lsp::Location {
                            uri: uri.clone(),
                            range: lsp::Range::new(
                                lsp::Position::new(0, column + 1),
                                lsp::Position::new(0, column + 2),
                            ),
                        },
                        message: format!("{name} related diagnostic"),
                    }]),
                    ..Default::default()
                }],
            },
        );
    }
    cx.executor().run_until_parked();

    // Both servers receive the same list, each primary with its own related information.
    let expected_diagnostics = fake_servers
        .iter()
        .enumerate()
        .flat_map(|(index, fake_server)| {
            let name = fake_server.server.name();
            let column = index as u32 * 2;
            [
                lsp::Diagnostic {
                    range: lsp::Range::new(
                        lsp::Position::new(0, column),
                        lsp::Position::new(0, column + 1),
                    ),
                    severity: Some(DiagnosticSeverity::ERROR),
                    source: Some(name.to_string()),
                    message: lsp::DiagnosticMessage::from(format!("{name} primary diagnostic")),
                    related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                        location: lsp::Location {
                            uri: uri.clone(),
                            range: lsp::Range::new(
                                lsp::Position::new(0, column + 1),
                                lsp::Position::new(0, column + 2),
                            ),
                        },
                        message: format!("{name} related diagnostic"),
                    }]),
                    ..Default::default()
                },
                lsp::Diagnostic {
                    range: lsp::Range::new(
                        lsp::Position::new(0, column + 1),
                        lsp::Position::new(0, column + 2),
                    ),
                    severity: Some(DiagnosticSeverity::INFORMATION),
                    source: Some(name.to_string()),
                    message: lsp::DiagnosticMessage::from(format!("{name} related diagnostic")),
                    ..Default::default()
                },
            ]
        })
        .collect::<Vec<_>>();

    let mut requests_handled = fake_servers
        .iter()
        .map(|fake_server| {
            let expected_diagnostics = expected_diagnostics.clone();
            fake_server.set_request_handler::<lsp::request::CodeActionRequest, _, _>(
                move |params, _| {
                    let expected_diagnostics = expected_diagnostics.clone();
                    async move {
                        assert_eq!(params.context.diagnostics, expected_diagnostics);
                        Ok(Some(Vec::new()))
                    }
                },
            )
        })
        .collect::<Vec<_>>();

    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..4, None, cx)
    });

    for request_handled in &mut requests_handled {
        request_handled
            .next()
            .await
            .expect("The code action request should have been triggered");
    }
    assert!(code_actions_task.await.unwrap().unwrap().is_empty());
}

#[gpui::test]
async fn test_dynamic_code_action_registrations_use_matching_options(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), json!({ "a.ts": "a" })).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
                    lsp::TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(lsp::TextDocumentSyncKind::FULL),
                        ..lsp::TextDocumentSyncOptions::default()
                    },
                )),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![
                    lsp::Registration {
                        id: "file-code-actions".to_string(),
                        method: "textDocument/codeAction".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "language": "typescript", "scheme": "file" }],
                            "codeActionKinds": [CodeActionKind::SOURCE_ORGANIZE_IMPORTS.as_str()],
                        })),
                    },
                    lsp::Registration {
                        id: "untitled-code-actions".to_string(),
                        method: "textDocument/codeAction".to_string(),
                        register_options: Some(json!({
                            "documentSelector": [{ "language": "typescript", "scheme": "untitled" }],
                            "codeActionKinds": [CodeActionKind::SOURCE_FIX_ALL.as_str()],
                        })),
                    },
                ],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    let code_action_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let mut code_action_requests = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>({
            let code_action_request_count = code_action_request_count.clone();
            move |params, _| {
                code_action_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                assert_eq!(
                    params.context.only,
                    Some(vec![CodeActionKind::SOURCE_ORGANIZE_IMPORTS])
                );
                async {
                    Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(
                        lsp::CodeAction {
                            title: "organize imports".to_string(),
                            kind: Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS),
                            ..lsp::CodeAction::default()
                        },
                    )]))
                }
            }
        });

    let code_actions = project.update(cx, |project, cx| {
        project.code_actions(
            &buffer,
            0..buffer.read(cx).len(),
            Some(vec![CodeActionKind::SOURCE_ORGANIZE_IMPORTS]),
            cx,
        )
    });
    code_action_requests
        .next()
        .await
        .expect("The matching code action registration should receive the request");
    let code_actions = code_actions.await.unwrap().unwrap();

    assert_eq!(code_action_request_count.load(atomic::Ordering::SeqCst), 1);
    assert_eq!(code_actions.len(), 1);
}

#[gpui::test]
async fn test_format_code_actions_skip_resolve_from_non_matching_registration(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "a",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "untitled-code-actions".to_string(),
                    method: "textDocument/codeAction".to_string(),
                    register_options: Some(json!({
                        "documentSelector": [{ "language": "typescript", "scheme": "untitled" }],
                        "codeActionKinds": [CodeActionKind::SOURCE_ORGANIZE_IMPORTS.as_str()],
                        "resolveProvider": true,
                    })),
                }],
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.executor().run_until_parked();

    let _code_action_requests = fake_server
        .set_request_handler::<lsp::request::CodeActionRequest, _, _>(|params, _| async move {
            Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(
                lsp::CodeAction {
                    title: "organize imports".to_string(),
                    kind: Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS),
                    data: Some(json!({ "marker": true })),
                    edit: Some(lsp::WorkspaceEdit {
                        changes: Some(
                            [(
                                params.text_document.uri,
                                vec![lsp::TextEdit::new(
                                    lsp::Range::new(
                                        lsp::Position::new(0, 0),
                                        lsp::Position::new(0, 0),
                                    ),
                                    "organized ".to_string(),
                                )],
                            )]
                            .into_iter()
                            .collect(),
                        ),
                        ..lsp::WorkspaceEdit::default()
                    }),
                    ..lsp::CodeAction::default()
                },
            )]))
        });
    let resolve_request_count = Arc::new(atomic::AtomicUsize::new(0));
    let _resolve_requests = fake_server
        .set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>({
            let resolve_request_count = resolve_request_count.clone();
            move |action, _| {
                resolve_request_count.fetch_add(1, atomic::Ordering::SeqCst);
                async move { Ok(action) }
            }
        });

    project
        .update(cx, |project, cx| {
            project.apply_code_action_kind(
                HashSet::from_iter([buffer.clone()]),
                CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                true,
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(
        resolve_request_count.load(atomic::Ordering::SeqCst),
        0,
        "expected no resolve request when the resolve capability comes from a non-matching registration",
    );
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "organized a");
    });
}

#[gpui::test]
async fn test_code_actions_without_requested_kinds_do_not_send_only_filter(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "a",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                    lsp::CodeActionOptions {
                        code_action_kinds: Some(vec![
                            CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                            "source.doc".into(),
                        ]),
                        ..lsp::CodeActionOptions::default()
                    },
                )),
                ..lsp::ServerCapabilities::default()
            },
            ..FakeLspAdapter::default()
        },
    );

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let fake_server = fake_language_servers
        .next()
        .await
        .expect("failed to get the language server");

    let mut request_handled = fake_server.set_request_handler::<
        lsp::request::CodeActionRequest,
        _,
        _,
    >(move |params, _| async move {
        assert_eq!(
            params.context.only, None,
            "Code action requests without explicit kind filters should not send `context.only`"
        );
        Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(
            lsp::CodeAction {
                title: "Add test".to_string(),
                kind: Some("source.addTest".into()),
                ..lsp::CodeAction::default()
            },
        )]))
    });

    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..buffer.read(cx).len(), None, cx)
    });

    let () = request_handled
        .next()
        .await
        .expect("The code action request should have been triggered");

    let code_actions = code_actions_task.await.unwrap().unwrap();
    assert_eq!(code_actions.len(), 1);
    assert_eq!(
        code_actions[0].lsp_action.action_kind(),
        Some("source.addTest".into())
    );
}

#[gpui::test]
async fn test_multiple_language_server_actions(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.tsx": "a",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(tsx_lang());
    let language_server_names = [
        "TypeScriptServer",
        "TailwindServer",
        "ESLintServer",
        "NoActionsCapabilitiesServer",
    ];

    let mut language_server_rxs = [
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[0],
                capabilities: lsp::ServerCapabilities {
                    code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[1],
                capabilities: lsp::ServerCapabilities {
                    code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[2],
                capabilities: lsp::ServerCapabilities {
                    code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
        language_registry.register_fake_lsp(
            "tsx",
            FakeLspAdapter {
                name: language_server_names[3],
                capabilities: lsp::ServerCapabilities {
                    code_action_provider: None,
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        ),
    ];

    let (buffer, _handle) = project
        .update(cx, |p, cx| {
            p.open_local_buffer_with_lsp(path!("/dir/a.tsx"), cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let mut servers_with_actions_requests = HashMap::default();
    for i in 0..language_server_names.len() {
        let new_server = language_server_rxs[i].next().await.unwrap_or_else(|| {
            panic!(
                "Failed to get language server #{i} with name {}",
                language_server_names[i]
            )
        });
        let new_server_name = new_server.server.name();

        assert!(
            !servers_with_actions_requests.contains_key(&new_server_name),
            "Unexpected: initialized server with the same name twice. Name: `{new_server_name}`"
        );
        match new_server_name.0.as_ref() {
            "TailwindServer" | "TypeScriptServer" => {
                servers_with_actions_requests.insert(
                    new_server_name.clone(),
                    new_server.set_request_handler::<lsp::request::CodeActionRequest, _, _>(
                        move |_, _| {
                            let name = new_server_name.clone();
                            async move {
                                Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(
                                    lsp::CodeAction {
                                        title: format!("{name} code action"),
                                        ..lsp::CodeAction::default()
                                    },
                                )]))
                            }
                        },
                    ),
                );
            }
            "ESLintServer" => {
                servers_with_actions_requests.insert(
                    new_server_name,
                    new_server.set_request_handler::<lsp::request::CodeActionRequest, _, _>(
                        |_, _| async move { Ok(None) },
                    ),
                );
            }
            "NoActionsCapabilitiesServer" => {
                let _never_handled = new_server
                    .set_request_handler::<lsp::request::CodeActionRequest, _, _>(|_, _| async move {
                        panic!(
                            "Should not call for code actions server with no corresponding capabilities"
                        )
                    });
            }
            unexpected => panic!("Unexpected server name: {unexpected}"),
        }
    }

    let code_actions_task = project.update(cx, |project, cx| {
        project.code_actions(&buffer, 0..buffer.read(cx).len(), None, cx)
    });

    // cx.run_until_parked();
    let _: Vec<()> = futures::future::join_all(servers_with_actions_requests.into_values().map(
        |mut code_actions_request| async move {
            code_actions_request
                .next()
                .await
                .expect("All code actions requests should have been triggered")
        },
    ))
    .await;
    assert_eq!(
        vec!["TailwindServer code action", "TypeScriptServer code action"],
        code_actions_task
            .await
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|code_action| code_action.lsp_action.title().to_owned())
            .sorted()
            .collect::<Vec<_>>(),
        "Should receive code actions responses from all related servers with hover capabilities"
    );
}

#[gpui::test]
async fn test_reordering_worktrees(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/dir",
        json!({
            "a.rs": "let a = 1;",
            "b.rs": "let b = 2;",
            "c.rs": "let c = 2;",
        }),
    )
    .await;

    let project = Project::test(
        fs,
        [
            "/dir/a.rs".as_ref(),
            "/dir/b.rs".as_ref(),
            "/dir/c.rs".as_ref(),
        ],
        cx,
    )
    .await;

    // check the initial state and get the worktrees
    let (worktree_a, worktree_b, worktree_c) = project.update(cx, |project, cx| {
        let worktrees = project.visible_worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 3);

        let worktree_a = worktrees[0].read(cx);
        let worktree_b = worktrees[1].read(cx);
        let worktree_c = worktrees[2].read(cx);

        // check they start in the right order
        assert_eq!(worktree_a.abs_path().to_str().unwrap(), "/dir/a.rs");
        assert_eq!(worktree_b.abs_path().to_str().unwrap(), "/dir/b.rs");
        assert_eq!(worktree_c.abs_path().to_str().unwrap(), "/dir/c.rs");

        (
            worktrees[0].clone(),
            worktrees[1].clone(),
            worktrees[2].clone(),
        )
    });

    // move first worktree to after the second
    // [a, b, c] -> [b, a, c]
    project
        .update(cx, |project, cx| {
            let first = worktree_a.read(cx);
            let second = worktree_b.read(cx);
            project.move_worktree(first.id(), second.id(), cx)
        })
        .expect("moving first after second");

    // check the state after moving
    project.update(cx, |project, cx| {
        let worktrees = project.visible_worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 3);

        let first = worktrees[0].read(cx);
        let second = worktrees[1].read(cx);
        let third = worktrees[2].read(cx);

        // check they are now in the right order
        assert_eq!(first.abs_path().to_str().unwrap(), "/dir/b.rs");
        assert_eq!(second.abs_path().to_str().unwrap(), "/dir/a.rs");
        assert_eq!(third.abs_path().to_str().unwrap(), "/dir/c.rs");
    });

    // move the second worktree to before the first
    // [b, a, c] -> [a, b, c]
    project
        .update(cx, |project, cx| {
            let second = worktree_a.read(cx);
            let first = worktree_b.read(cx);
            project.move_worktree(first.id(), second.id(), cx)
        })
        .expect("moving second before first");

    // check the state after moving
    project.update(cx, |project, cx| {
        let worktrees = project.visible_worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 3);

        let first = worktrees[0].read(cx);
        let second = worktrees[1].read(cx);
        let third = worktrees[2].read(cx);

        // check they are now in the right order
        assert_eq!(first.abs_path().to_str().unwrap(), "/dir/a.rs");
        assert_eq!(second.abs_path().to_str().unwrap(), "/dir/b.rs");
        assert_eq!(third.abs_path().to_str().unwrap(), "/dir/c.rs");
    });

    // move the second worktree to after the third
    // [a, b, c] -> [a, c, b]
    project
        .update(cx, |project, cx| {
            let second = worktree_b.read(cx);
            let third = worktree_c.read(cx);
            project.move_worktree(second.id(), third.id(), cx)
        })
        .expect("moving second after third");

    // check the state after moving
    project.update(cx, |project, cx| {
        let worktrees = project.visible_worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 3);

        let first = worktrees[0].read(cx);
        let second = worktrees[1].read(cx);
        let third = worktrees[2].read(cx);

        // check they are now in the right order
        assert_eq!(first.abs_path().to_str().unwrap(), "/dir/a.rs");
        assert_eq!(second.abs_path().to_str().unwrap(), "/dir/c.rs");
        assert_eq!(third.abs_path().to_str().unwrap(), "/dir/b.rs");
    });

    // move the third worktree to before the second
    // [a, c, b] -> [a, b, c]
    project
        .update(cx, |project, cx| {
            let third = worktree_c.read(cx);
            let second = worktree_b.read(cx);
            project.move_worktree(third.id(), second.id(), cx)
        })
        .expect("moving third before second");

    // check the state after moving
    project.update(cx, |project, cx| {
        let worktrees = project.visible_worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 3);

        let first = worktrees[0].read(cx);
        let second = worktrees[1].read(cx);
        let third = worktrees[2].read(cx);

        // check they are now in the right order
        assert_eq!(first.abs_path().to_str().unwrap(), "/dir/a.rs");
        assert_eq!(second.abs_path().to_str().unwrap(), "/dir/b.rs");
        assert_eq!(third.abs_path().to_str().unwrap(), "/dir/c.rs");
    });

    // move the first worktree to after the third
    // [a, b, c] -> [b, c, a]
    project
        .update(cx, |project, cx| {
            let first = worktree_a.read(cx);
            let third = worktree_c.read(cx);
            project.move_worktree(first.id(), third.id(), cx)
        })
        .expect("moving first after third");

    // check the state after moving
    project.update(cx, |project, cx| {
        let worktrees = project.visible_worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 3);

        let first = worktrees[0].read(cx);
        let second = worktrees[1].read(cx);
        let third = worktrees[2].read(cx);

        // check they are now in the right order
        assert_eq!(first.abs_path().to_str().unwrap(), "/dir/b.rs");
        assert_eq!(second.abs_path().to_str().unwrap(), "/dir/c.rs");
        assert_eq!(third.abs_path().to_str().unwrap(), "/dir/a.rs");
    });

    // move the third worktree to before the first
    // [b, c, a] -> [a, b, c]
    project
        .update(cx, |project, cx| {
            let third = worktree_a.read(cx);
            let first = worktree_b.read(cx);
            project.move_worktree(third.id(), first.id(), cx)
        })
        .expect("moving third before first");

    // check the state after moving
    project.update(cx, |project, cx| {
        let worktrees = project.visible_worktrees(cx).collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 3);

        let first = worktrees[0].read(cx);
        let second = worktrees[1].read(cx);
        let third = worktrees[2].read(cx);

        // check they are now in the right order
        assert_eq!(first.abs_path().to_str().unwrap(), "/dir/a.rs");
        assert_eq!(second.abs_path().to_str().unwrap(), "/dir/b.rs");
        assert_eq!(third.abs_path().to_str().unwrap(), "/dir/c.rs");
    });
}

#[gpui::test]
async fn test_unstaged_diff_for_buffer(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let staged_contents = r#"
        fn main() {
            println!("hello world");
        }
    "#
    .unindent();
    let file_contents = r#"
        // print goodbye
        fn main() {
            println!("goodbye world");
        }
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
           "src": {
               "main.rs": file_contents,
           }
        }),
    )
    .await;

    fs.set_index_for_repo(Path::new("/dir/.git"), &[("src/main.rs", staged_contents)]);

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/src/main.rs", cx)
        })
        .await
        .unwrap();
    let unstaged_diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();
    unstaged_diff.update(cx, |unstaged_diff, cx| {
        let snapshot = buffer.read(cx).snapshot();
        assert_hunks(
            unstaged_diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &unstaged_diff.base_text_string(cx).unwrap(),
            &[
                (0..1, "", "// print goodbye\n", DiffHunkStatus::added_none()),
                (
                    2..3,
                    "    println!(\"hello world\");\n",
                    "    println!(\"goodbye world\");\n",
                    DiffHunkStatus::modified_none(),
                ),
            ],
        );
    });

    let staged_contents = r#"
        // print goodbye
        fn main() {
        }
    "#
    .unindent();

    fs.set_index_for_repo(Path::new("/dir/.git"), &[("src/main.rs", staged_contents)]);

    cx.run_until_parked();
    unstaged_diff.update(cx, |unstaged_diff, cx| {
        let snapshot = buffer.read(cx).snapshot();
        assert_hunks(
            unstaged_diff.snapshot(cx).hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(snapshot.remote_id()),
                &snapshot,
            ),
            &snapshot,
            &unstaged_diff.base_text(cx).text(),
            &[(
                2..3,
                "",
                "    println!(\"goodbye world\");\n",
                DiffHunkStatus::added_none(),
            )],
        );
    });
}

#[gpui::test]
async fn test_reopening_unstaged_diff_after_drop(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let staged_contents = r#"
        fn main() {
            println!("hello world");
        }
    "#
    .unindent();
    let file_contents = r#"
        // print goodbye
        fn main() {
            println!("goodbye world");
        }
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
           "src": {
               "main.rs": file_contents,
           }
        }),
    )
    .await;
    fs.set_index_for_repo(Path::new("/dir/.git"), &[("src/main.rs", staged_contents)]);

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/src/main.rs", cx)
        })
        .await
        .unwrap();
    let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());

    let unstaged_diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    // Drop the diff while the buffer (and its git state) stays alive.
    drop(unstaged_diff);
    cx.run_until_parked();
    project.read_with(cx, |project, cx| {
        assert!(
            project
                .git_store()
                .read(cx)
                .get_unstaged_diff(buffer_id, cx)
                .is_none(),
            "unstaged diff should have been released"
        );
    });

    // Reopen the diff. The new entity must be registered in the git store,
    // and its hunks must be recalculated.
    let unstaged_diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        let registered = project
            .git_store()
            .read(cx)
            .get_unstaged_diff(buffer_id, cx);
        assert_eq!(
            registered.as_ref(),
            Some(&unstaged_diff),
            "reopened unstaged diff should be registered in the git store"
        );
    });

    unstaged_diff.update(cx, |unstaged_diff, cx| {
        let snapshot = buffer.read(cx).snapshot();
        assert_hunks(
            unstaged_diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &unstaged_diff.base_text_string(cx).unwrap(),
            &[
                (0..1, "", "// print goodbye\n", DiffHunkStatus::added_none()),
                (
                    2..3,
                    "    println!(\"hello world\");\n",
                    "    println!(\"goodbye world\");\n",
                    DiffHunkStatus::modified_none(),
                ),
            ],
        );
    });
}

#[gpui::test]
async fn test_staged_diff_for_buffer(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let committed_contents = r#"
        fn main() {
            println!("hello world");
        }
    "#
    .unindent();
    let staged_contents = r#"
        // print goodbye
        fn main() {
            println!("goodbye world");
        }
    "#
    .unindent();
    let file_contents = r#"
        // print goodbye
        fn main() {
            println!("working copy only");
        }
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
           "src": {
               "main.rs": file_contents,
           }
        }),
    )
    .await;
    fs.set_head_for_repo(
        Path::new("/dir/.git"),
        &[("src/main.rs", committed_contents)],
        "deadbeef",
    );
    fs.set_index_for_repo(Path::new("/dir/.git"), &[("src/main.rs", staged_contents)]);

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    let language = rust_lang();
    language_registry.add(language.clone());

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/src/main.rs", cx)
        })
        .await
        .unwrap();
    let unstaged_diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    unstaged_diff.read_with(cx, |diff, cx| {
        assert_eq!(
            diff.base_text(cx).language().cloned(),
            Some(language.clone())
        );
    });

    let (staged_diff, index_text_buffer) = project
        .update(cx, |project, cx| {
            project.open_staged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();
    index_text_buffer.read_with(cx, |buffer, cx| {
        let file = buffer.file().unwrap();
        assert_eq!(file.file_name(cx), "main.rs");
        assert_eq!(
            file.disk_state(),
            DiskState::Historic { was_deleted: false }
        );
    });
    unstaged_diff.read_with(cx, |diff, cx| {
        assert_eq!(
            diff.base_text(cx).language().cloned(),
            Some(language.clone())
        );
    });
    staged_diff.update(cx, |staged_diff, cx| {
        let snapshot = staged_diff.snapshot(cx);
        let buffer_snapshot = snapshot.buffer_snapshot();
        assert_hunks(
            snapshot.hunks(buffer_snapshot),
            buffer_snapshot,
            &staged_diff.base_text_string(cx).unwrap(),
            &[
                (0..1, "", "// print goodbye\n", DiffHunkStatus::added_none()),
                (
                    2..3,
                    "    println!(\"hello world\");\n",
                    "    println!(\"goodbye world\");\n",
                    DiffHunkStatus::modified_none(),
                ),
            ],
        );
    });

    let staged_contents = r#"
        // print goodbye
        fn main() {
        }
    "#
    .unindent();
    fs.set_index_for_repo(Path::new("/dir/.git"), &[("src/main.rs", staged_contents)]);

    cx.run_until_parked();
    staged_diff.update(cx, |staged_diff, cx| {
        let snapshot = staged_diff.snapshot(cx);
        let buffer_snapshot = snapshot.buffer_snapshot();
        assert_hunks(
            snapshot.hunks(buffer_snapshot),
            buffer_snapshot,
            &staged_diff.base_text_string(cx).unwrap(),
            &[
                (0..1, "", "// print goodbye\n", DiffHunkStatus::added_none()),
                (
                    2..2,
                    "    println!(\"hello world\");\n",
                    "",
                    DiffHunkStatus::deleted_none(),
                ),
            ],
        );
    });
}

#[gpui::test]
async fn test_base_text_buffers_released_when_diffs_dropped(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let committed_contents = "one\ntwo\nthree\n";
    let staged_contents = "one\nTWO\nthree\n";
    let file_contents = "one\nTWO\nTHREE\n";

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "src": {
                "main.rs": file_contents,
            }
        }),
    )
    .await;
    fs.set_head_for_repo(
        Path::new("/dir/.git"),
        &[("src/main.rs", committed_contents.to_owned())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        Path::new("/dir/.git"),
        &[("src/main.rs", staged_contents.to_owned())],
    );

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/src/main.rs", cx)
        })
        .await
        .unwrap();

    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let unstaged_diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let weak_head_text_buffer =
        uncommitted_diff.read_with(cx, |diff, _| diff.base_text_buffer().downgrade());
    let weak_index_text_buffer =
        unstaged_diff.read_with(cx, |diff, _| diff.base_text_buffer().downgrade());

    drop(uncommitted_diff);
    cx.run_until_parked();
    cx.update(|_| {});
    weak_head_text_buffer.assert_released();
    assert!(
        weak_index_text_buffer.upgrade().is_some(),
        "index text buffer should stay alive while the unstaged diff is open"
    );

    drop(unstaged_diff);
    cx.run_until_parked();
    cx.update(|_| {});
    weak_index_text_buffer.assert_released();

    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    uncommitted_diff.update(cx, |uncommitted_diff, cx| {
        assert_eq!(
            uncommitted_diff.base_text_string(cx).as_deref(),
            Some(committed_contents),
        );
        let snapshot = buffer.read(cx).snapshot();
        assert_hunks(
            uncommitted_diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &uncommitted_diff.base_text_string(cx).unwrap(),
            &[(
                1..3,
                "two\nthree\n",
                "TWO\nTHREE\n",
                DiffHunkStatus::modified(DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk),
            )],
        );
    });
}

#[gpui::test]
async fn test_staged_diff_without_unstaged_diff(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let committed_contents = "one\ntwo\nthree\n";
    let staged_contents = "one\nTWO\nthree\n";
    let file_contents = "one\nTWO\nthree\n";

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "src": {
                "main.rs": file_contents,
            }
        }),
    )
    .await;
    fs.set_head_for_repo(
        Path::new("/dir/.git"),
        &[("src/main.rs", committed_contents.to_owned())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        Path::new("/dir/.git"),
        &[("src/main.rs", staged_contents.to_owned())],
    );

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/src/main.rs", cx)
        })
        .await
        .unwrap();

    let (staged_diff, _) = project
        .update(cx, |project, cx| {
            project.open_staged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    staged_diff.update(cx, |staged_diff, cx| {
        let snapshot = staged_diff.snapshot(cx);
        let buffer_snapshot = snapshot.buffer_snapshot();
        assert_hunks(
            snapshot.hunks(buffer_snapshot),
            buffer_snapshot,
            &staged_diff.base_text_string(cx).unwrap(),
            &[(1..2, "two\n", "TWO\n", DiffHunkStatus::modified_none())],
        );
    });

    fs.set_index_for_repo(
        Path::new("/dir/.git"),
        &[("src/main.rs", "one\nTWO\nTHREE\n".to_owned())],
    );
    cx.run_until_parked();

    staged_diff.update(cx, |staged_diff, cx| {
        let snapshot = staged_diff.snapshot(cx);
        let buffer_snapshot = snapshot.buffer_snapshot();
        assert_hunks(
            snapshot.hunks(buffer_snapshot),
            buffer_snapshot,
            &staged_diff.base_text_string(cx).unwrap(),
            &[(
                1..3,
                "two\nthree\n",
                "TWO\nTHREE\n",
                DiffHunkStatus::modified_none(),
            )],
        );
    });
}

#[gpui::test]
async fn test_diffs_opened_together(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".git": {},
            "same.txt": "same working\n",
            "staged.txt": "staged working\n",
            "untracked.txt": "untracked working\n",
            "unstaged.txt": "unstaged working\n",
        }),
    )
    .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[
            ("same.txt", "same head\n".into()),
            ("staged.txt", "staged head\n".into()),
            ("unstaged.txt", "unstaged head\n".into()),
        ],
        "deadbeef",
    );
    fs.set_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[
            ("same.txt", "same head\n".into()),
            ("staged.txt", "staged index\n".into()),
            ("unstaged.txt", "unstaged index\n".into()),
        ],
    );

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let mut buffers = Vec::new();
    for name in ["same.txt", "staged.txt", "untracked.txt", "unstaged.txt"] {
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(Path::new(path!("/dir")).join(name), cx)
            })
            .await
            .unwrap();
        buffers.push(buffer);
    }

    // Requested in one update, so all four loads share one job.
    let (uncommitted_diffs, unstaged_diff) = project.update(cx, |project, cx| {
        (
            buffers[..3]
                .iter()
                .map(|buffer| project.open_uncommitted_diff(buffer.clone(), cx))
                .collect::<Vec<_>>(),
            project.open_unstaged_diff(buffers[3].clone(), cx),
        )
    });
    let uncommitted_diffs = future::try_join_all(uncommitted_diffs).await.unwrap();
    let unstaged_diff = unstaged_diff.await.unwrap();
    cx.run_until_parked();

    let base_texts = uncommitted_diffs
        .iter()
        .map(|diff| {
            diff.read_with(cx, |diff, cx| {
                let index_text = diff
                    .secondary_diff()
                    .and_then(|unstaged_diff| unstaged_diff.read(cx).base_text_string(cx));
                (diff.base_text_string(cx), index_text)
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        base_texts,
        [
            (Some("same head\n".into()), Some("same head\n".into())),
            (Some("staged head\n".into()), Some("staged index\n".into())),
            (None, None),
        ]
    );
    unstaged_diff.read_with(cx, |diff, cx| {
        assert_eq!(
            diff.base_text_string(cx).as_deref(),
            Some("unstaged index\n")
        );
    });
}

#[gpui::test]
async fn test_uncommitted_diff_for_buffer(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let committed_contents = r#"
        fn main() {
            println!("hello world");
        }
    "#
    .unindent();
    let staged_contents = r#"
        fn main() {
            println!("goodbye world");
        }
    "#
    .unindent();
    let file_contents = r#"
        // print goodbye
        fn main() {
            println!("goodbye world");
        }
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
           "src": {
               "modification.rs": file_contents,
           }
        }),
    )
    .await;

    fs.set_head_for_repo(
        Path::new("/dir/.git"),
        &[
            ("src/modification.rs", committed_contents),
            ("src/deletion.rs", "// the-deleted-contents\n".into()),
        ],
        "deadbeef",
    );
    fs.set_index_for_repo(
        Path::new("/dir/.git"),
        &[
            ("src/modification.rs", staged_contents),
            ("src/deletion.rs", "// the-deleted-contents\n".into()),
        ],
    );

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    let language = rust_lang();
    language_registry.add(language.clone());

    let buffer_1 = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/src/modification.rs", cx)
        })
        .await
        .unwrap();
    let diff_1 = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer_1.clone(), cx)
        })
        .await
        .unwrap();
    diff_1.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text(cx).language().cloned(), Some(language))
    });
    cx.run_until_parked();
    diff_1.update(cx, |diff, cx| {
        let snapshot = buffer_1.read(cx).snapshot();
        assert_hunks(
            diff.snapshot(cx).hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(snapshot.remote_id()),
                &snapshot,
            ),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..1,
                    "",
                    "// print goodbye\n",
                    DiffHunkStatus::added(DiffHunkSecondaryStatus::HasSecondaryHunk),
                ),
                (
                    2..3,
                    "    println!(\"hello world\");\n",
                    "    println!(\"goodbye world\");\n",
                    DiffHunkStatus::modified_none(),
                ),
            ],
        );
    });

    // Reset HEAD to a version that differs from both the buffer and the index.
    let committed_contents = r#"
        // print goodbye
        fn main() {
        }
    "#
    .unindent();
    fs.set_head_for_repo(
        Path::new("/dir/.git"),
        &[
            ("src/modification.rs", committed_contents.clone()),
            ("src/deletion.rs", "// the-deleted-contents\n".into()),
        ],
        "deadbeef",
    );

    // Buffer now has an unstaged hunk.
    cx.run_until_parked();
    diff_1.update(cx, |diff, cx| {
        let snapshot = buffer_1.read(cx).snapshot();
        assert_hunks(
            diff.snapshot(cx).hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(snapshot.remote_id()),
                &snapshot,
            ),
            &snapshot,
            &diff.base_text(cx).text(),
            &[(
                2..3,
                "",
                "    println!(\"goodbye world\");\n",
                DiffHunkStatus::added_none(),
            )],
        );
    });

    // Open a buffer for a file that's been deleted.
    let buffer_2 = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/src/deletion.rs", cx)
        })
        .await
        .unwrap();
    let diff_2 = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer_2.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    diff_2.update(cx, |diff, cx| {
        let snapshot = buffer_2.read(cx).snapshot();
        assert_hunks(
            diff.snapshot(cx).hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(snapshot.remote_id()),
                &snapshot,
            ),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                0..0,
                "// the-deleted-contents\n",
                "",
                DiffHunkStatus::deleted(DiffHunkSecondaryStatus::HasSecondaryHunk),
            )],
        );
    });

    // Stage the deletion of this file
    fs.set_index_for_repo(
        Path::new("/dir/.git"),
        &[("src/modification.rs", committed_contents.clone())],
    );
    cx.run_until_parked();
    diff_2.update(cx, |diff, cx| {
        let snapshot = buffer_2.read(cx).snapshot();
        assert_hunks(
            diff.snapshot(cx).hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(snapshot.remote_id()),
                &snapshot,
            ),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                0..0,
                "// the-deleted-contents\n",
                "",
                DiffHunkStatus::deleted(DiffHunkSecondaryStatus::NoSecondaryHunk),
            )],
        );
    });
}

#[gpui::test]
async fn test_staging_hunks(cx: &mut gpui::TestAppContext) {
    use DiffHunkSecondaryStatus::*;
    init_test(cx);

    let committed_contents = r#"
        zero
        one
        two
        three
        four
        five
    "#
    .unindent();
    let file_contents = r#"
        one
        TWO
        three
        FOUR
        five
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents.clone()
        }),
    )
    .await;

    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.clone())],
    );

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    // The hunks are initially unstaged.
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(HasSecondaryHunk),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
            ],
        );
    });

    // Stage a hunk. It appears as optimistically staged.
    let range = snapshot.anchor_before(Point::new(1, 0))..snapshot.anchor_before(Point::new(2, 0));
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
        .detach();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(HasSecondaryHunk),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(SecondaryHunkRemovalPending),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
            ],
        );
    });

    // When the write to the index completes, it appears as staged.
    cx.run_until_parked();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(HasSecondaryHunk),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(NoSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
            ],
        );
    });

    // Simulate a problem writing to the git index.
    fs.set_error_message_for_index_write(
        "/dir/.git".as_ref(),
        Some("failed to write git index".into()),
    );

    // Stage another hunk.
    let range = snapshot.anchor_before(Point::new(3, 0))..snapshot.anchor_before(Point::new(4, 0));
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
        .detach();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(HasSecondaryHunk),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(NoSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(SecondaryHunkRemovalPending),
                ),
            ],
        );
    });

    // When the write fails, the hunk returns to being unstaged.
    cx.run_until_parked();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(HasSecondaryHunk),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(NoSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
            ],
        );
    });

    // Allow writing to the git index to succeed again.
    fs.set_error_message_for_index_write("/dir/.git".as_ref(), None);

    // Stage two hunks with separate operations.
    let (range0, range2) = uncommitted_diff.read_with(cx, |diff, cx| {
        let hunks = diff.snapshot(cx).hunks(&snapshot).collect::<Vec<_>>();
        (hunks[0].buffer_range.clone(), hunks[2].buffer_range.clone())
    });
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range0], cx)
        })
        .detach();
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range2], cx)
        })
        .detach();

    // Both staged hunks appear as pending.
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(SecondaryHunkRemovalPending),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(NoSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(SecondaryHunkRemovalPending),
                ),
            ],
        );
    });

    // Both staging operations take effect.
    cx.run_until_parked();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (0..0, "zero\n", "", DiffHunkStatus::deleted(NoSecondaryHunk)),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(NoSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(NoSecondaryHunk),
                ),
            ],
        );
    });
}

#[gpui::test(iterations = 10)]
async fn test_uncommitted_diff_opened_before_unstaged_diff(cx: &mut gpui::TestAppContext) {
    use DiffHunkSecondaryStatus::*;
    init_test(cx);

    let committed_contents = "one\ntwo\nthree\n";
    let file_contents = "one\nTWO\nthree\n";

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents,
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.into())],
    );

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();

    let uncommitted_diff_task = project.update(cx, |project, cx| {
        project.open_uncommitted_diff(buffer.clone(), cx)
    });
    let unstaged_diff_task = project.update(cx, |project, cx| {
        project.open_unstaged_diff(buffer.clone(), cx)
    });
    let (uncommitted_diff, unstaged_diff) =
        futures::future::join(uncommitted_diff_task, unstaged_diff_task).await;
    let uncommitted_diff = uncommitted_diff.unwrap();
    let unstaged_diff = unstaged_diff.unwrap();

    cx.run_until_parked();

    uncommitted_diff.read_with(cx, |diff, _| {
        assert_eq!(
            diff.secondary_diff(),
            Some(unstaged_diff.clone()),
            "the unstaged diff returned to callers should be the uncommitted diff's secondary"
        );
    });
    project.read_with(cx, |project, cx| {
        let buffer_id = buffer.read(cx).remote_id();
        assert_eq!(
            project
                .git_store()
                .read(cx)
                .get_unstaged_diff(buffer_id, cx),
            Some(unstaged_diff.clone()),
            "the unstaged diff returned to callers should be the registered one"
        );
    });

    uncommitted_diff.read_with(cx, |diff, cx| {
        let snapshot = buffer.read(cx).snapshot();
        assert_hunks(
            diff.snapshot(cx).hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(snapshot.remote_id()),
                &snapshot,
            ),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "two\n",
                "TWO\n",
                DiffHunkStatus::modified(HasSecondaryHunk),
            )],
        );
    });
}

#[gpui::test(seeds(340, 472))]
async fn test_staging_hunks_with_delayed_fs_event(cx: &mut gpui::TestAppContext) {
    use DiffHunkSecondaryStatus::*;
    init_test(cx);

    let committed_contents = r#"
        zero
        one
        two
        three
        four
        five
    "#
    .unindent();
    let file_contents = r#"
        one
        TWO
        three
        FOUR
        five
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents.clone()
        }),
    )
    .await;

    fs.set_head_for_repo(
        "/dir/.git".as_ref(),
        &[("file.txt", committed_contents.clone())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        "/dir/.git".as_ref(),
        &[("file.txt", committed_contents.clone())],
    );

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    // The hunks are initially unstaged.
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(HasSecondaryHunk),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
            ],
        );
    });

    // Pause IO events
    fs.pause_events();

    // Stage the first hunk.
    let range = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .next()
            .unwrap()
            .buffer_range
    });
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
        .detach();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(SecondaryHunkRemovalPending),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
            ],
        );
    });

    // Stage the second hunk *before* receiving the FS event for the first hunk.
    cx.run_until_parked();
    let range = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .nth(1)
            .unwrap()
            .buffer_range
    });
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
        .detach();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (
                    0..0,
                    "zero\n",
                    "",
                    DiffHunkStatus::deleted(SecondaryHunkRemovalPending),
                ),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(SecondaryHunkRemovalPending),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(HasSecondaryHunk),
                ),
            ],
        );
    });

    // Process the FS event for staging the first hunk (second event is still pending).
    fs.flush_events(1);
    cx.run_until_parked();

    // Stage the third hunk before receiving the second FS event.
    let range = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .nth(2)
            .unwrap()
            .buffer_range
    });
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
        .detach();

    // Wait for all remaining IO.
    cx.run_until_parked();
    fs.flush_events(fs.buffered_event_count());

    // Now all hunks are staged.
    cx.run_until_parked();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[
                (0..0, "zero\n", "", DiffHunkStatus::deleted(NoSecondaryHunk)),
                (
                    1..2,
                    "two\n",
                    "TWO\n",
                    DiffHunkStatus::modified(NoSecondaryHunk),
                ),
                (
                    3..4,
                    "four\n",
                    "FOUR\n",
                    DiffHunkStatus::modified(NoSecondaryHunk),
                ),
            ],
        );
    });
}

#[gpui::test]
async fn test_restaging_hunk_after_optimistic_unstage(cx: &mut gpui::TestAppContext) {
    use DiffHunkSecondaryStatus::*;
    init_test(cx);

    let committed_contents = r#"
        one
        two
        three
    "#
    .unindent();
    let file_contents = r#"
        one
        TWO
        three
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".git": {},
            "file.txt": file_contents.clone()
        }),
    )
    .await;

    // The hunk starts out staged: the index already matches the worktree.
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.clone())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", file_contents.clone())],
    );
    let repo = fs
        .open_repo(path!("/dir/.git").as_ref(), Some("git".as_ref()))
        .unwrap();

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/file.txt"), cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    let hunk_range = uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "two\n",
                "TWO\n",
                DiffHunkStatus::modified(NoSecondaryHunk),
            )],
        );
        diff.snapshot(cx)
            .hunks(&snapshot)
            .next()
            .unwrap()
            .buffer_range
    });

    // Hold back FS events so that the index writes below stay un-reconciled:
    // the second operation must run while the first one's optimistic state is
    // still pending.
    fs.pause_events();

    // Unstage the hunk. It appears as optimistically unstaged.
    project
        .update(cx, |project, cx| {
            project.unstage_uncommitted_hunks(
                buffer.clone(),
                uncommitted_diff.clone(),
                vec![hunk_range.clone()],
                cx,
            )
        })
        .detach();
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "two\n",
                "TWO\n",
                DiffHunkStatus::modified(SecondaryHunkAdditionPending),
            )],
        );
    });

    // Re-stage the same hunk before the unstage write has been reconciled.
    let restage = project.update(cx, |project, cx| {
        let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
        project.stage_hunks(buffer.clone(), unstaged_diff, vec![hunk_range.clone()], cx)
    });
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "two\n",
                "TWO\n",
                DiffHunkStatus::modified(SecondaryHunkRemovalPending),
            )],
        );
    });

    cx.run_until_parked();
    assert_eq!(
        repo.load_index_text(RepoPath::from_rel_path(rel_path("file.txt")))
            .await
            .unwrap(),
        file_contents.as_bytes(),
        "the re-stage should have overridden the in-flight unstage"
    );

    fs.unpause_events_and_flush();
    cx.run_until_parked();

    // Once everything settles, the hunk is staged again.
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "two\n",
                "TWO\n",
                DiffHunkStatus::modified(NoSecondaryHunk),
            )],
        );
    });
    assert_eq!(
        repo.load_index_text(RepoPath::from_rel_path(rel_path("file.txt")))
            .await
            .unwrap(),
        file_contents.as_bytes()
    );
    restage.await.expect("the re-stage succeeded");
}

/// Re-staging a hunk whose unstage is still being written asks the index to keep that hunk as it
/// is. When Git skips the re-stage's write for a later one, the re-stage succeeds only if the write
/// Git ran left the hunk alone: a later unstage of the same hunk fails it, a later stage of another
/// hunk does not.
#[gpui::test]
async fn test_skipped_restage_judged_by_the_write_that_ran(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    for later_unstages_the_same_hunk in [true, false] {
        let committed_contents = "one\ntwo\nthree\nfour\n";
        let staged_contents = "one\nTWO\nthree\nfour\n";
        let file_contents = "one\nTWO\nthree\nFOUR\n";
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/dir"),
            json!({
                ".git": {},
                "file.txt": file_contents,
            }),
        )
        .await;
        fs.set_head_for_repo(
            path!("/dir/.git").as_ref(),
            &[("file.txt", committed_contents.to_string())],
            "deadbeef",
        );
        fs.set_index_for_repo(
            path!("/dir/.git").as_ref(),
            &[("file.txt", staged_contents.to_string())],
        );
        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/dir/file.txt"), cx)
            })
            .await
            .unwrap();
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let uncommitted_diff = project
            .update(cx, |project, cx| {
                project.open_uncommitted_diff(buffer.clone(), cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let hunk_ranges = uncommitted_diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .hunks(&snapshot)
                .map(|hunk| hunk.buffer_range)
                .collect::<Vec<_>>()
        });
        assert_eq!(hunk_ranges.len(), 2);
        let (two_hunk, four_hunk) = (hunk_ranges[0].clone(), hunk_ranges[1].clone());
        let unstage = |range: Range<Anchor>, cx: &mut gpui::TestAppContext| {
            project.update(cx, |project, cx| {
                project.unstage_uncommitted_hunks(
                    buffer.clone(),
                    uncommitted_diff.clone(),
                    vec![range],
                    cx,
                )
            })
        };
        let stage = |range: Range<Anchor>, cx: &mut gpui::TestAppContext| {
            project.update(cx, |project, cx| {
                let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
                project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
            })
        };
        let (unstage_write_result, unstage_write_outcome) = oneshot::channel();
        let (later_write_result, later_write_outcome) = oneshot::channel();
        fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            let mut outcomes = state.scripted_index_write_outcomes.lock();
            outcomes.push_back(unstage_write_outcome);
            outcomes.push_back(later_write_outcome);
        })
        .unwrap();

        let first_unstage = unstage(two_hunk.clone(), cx);
        cx.run_until_parked();
        let restage = stage(two_hunk.clone(), cx);
        let later = if later_unstages_the_same_hunk {
            unstage(two_hunk, cx)
        } else {
            stage(four_hunk, cx)
        };
        cx.run_until_parked();
        unstage_write_result.send(Ok(())).unwrap();
        cx.run_until_parked();
        later_write_result.send(Ok(())).unwrap();
        cx.run_until_parked();

        first_unstage.await.expect("the first unstage's write ran");
        later.await.expect("the later write ran");
        let index_contents = fs
            .with_git_state(path!("/dir/.git").as_ref(), false, |state| {
                state
                    .index_contents
                    .get(&repo_path("file.txt"))
                    .map(|content| String::from_utf8_lossy(content).into_owned())
            })
            .unwrap();
        if later_unstages_the_same_hunk {
            assert_eq!(
                restage.await.map_err(|error| error.to_string()),
                Err("another change to the file replaced the index write".to_string()),
                "the write that ran unstaged TWO again"
            );
            assert_eq!(index_contents.as_deref(), Some(committed_contents));
        } else {
            restage
                .await
                .expect("the write that ran kept TWO staged and staged FOUR");
            assert_eq!(index_contents.as_deref(), Some(file_contents));
        }
    }
}

#[gpui::test]
async fn test_staging_non_utf8_hunk_preserves_index_encoding(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let committed_text = "строка один\nстрока два\n";
    let file_text = "строка один\nстрока три\n";
    let (committed_bytes, _, _) = encoding_rs::WINDOWS_1251.encode(committed_text);
    let (file_bytes, _, _) = encoding_rs::WINDOWS_1251.encode(file_text);
    let committed_bytes = committed_bytes.into_owned();
    let file_bytes = file_bytes.into_owned();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(path!("/dir"), json!({ ".git": {} })).await;
    fs.insert_file(path!("/dir/file.txt"), file_bytes.clone())
        .await;
    fs.with_git_state(path!("/dir/.git").as_ref(), true, |state| {
        state
            .head_contents
            .insert(repo_path("file.txt"), committed_bytes.clone());
        state
            .index_contents
            .insert(repo_path("file.txt"), committed_bytes.clone());
        state.refs.insert("HEAD".into(), "deadbeef".into());
    })
    .unwrap();
    let repo = fs
        .open_repo(path!("/dir/.git").as_ref(), Some("git".as_ref()))
        .unwrap();

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/file.txt"), cx)
        })
        .await
        .unwrap();
    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.encoding()),
        encoding_rs::WINDOWS_1251
    );

    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let range = snapshot.anchor_before(Point::new(1, 0))..snapshot.anchor_before(Point::new(2, 0));

    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
        .detach();
    cx.run_until_parked();

    assert_eq!(
        repo.load_index_text(RepoPath::from_rel_path(rel_path("file.txt")))
            .await
            .unwrap(),
        file_bytes
    );
}

#[gpui::test]
async fn test_blame_buffer_at_head(cx: &mut gpui::TestAppContext) {
    disable_git_global_config();
    init_test(cx);
    cx.executor().allow_parking();

    struct Case {
        file_name: &'static str,
        renamed_from: Option<&'static str>,
        first: Vec<u8>,
        second: Vec<u8>,
        working_copy: Option<Vec<u8>>,
        edited_row: u32,
        mapped_from_head: bool,
        row_commits: &'static [u8],
    }

    let encode = |text: &str, encoding, has_bom| {
        file_content::encode_text(text.to_owned(), encoding, has_bom)
    };
    let latin_first = "x = \"café\"\ny = \"crème brûlée\"\nz = \"déjà vu\"\n";
    let latin_second = "x = \"café\"\ny = \"crème brûlée\"\nz = \"déjà vu!\"\n";
    let utf_8 = |file_name, working_copy| Case {
        file_name,
        renamed_from: None,
        first: latin_first.as_bytes().to_vec(),
        second: latin_second.as_bytes().to_vec(),
        working_copy,
        edited_row: 1,
        mapped_from_head: true,
        row_commits: &[1, 0, 2],
    };
    let iso_2022_jp_first = b"head\n\\\n\x1b$BF|K\\8l\x1b(B\ntail\nanchor\n".to_vec();
    let iso_2022_jp_second = [b"\x1b(J".as_slice(), &iso_2022_jp_first].concat();
    let hungarian_first = "név = \"Béla\"\nár = \"drága\"\n";
    let hungarian_second = format!(
        "{hungarian_first}főnök = \"Győző\"\nszöveg = \"gyönyörű tűzőgép, őrült űrhajó\"\n"
    );
    let windows_1250_first = encode(hungarian_first, encoding_rs::WINDOWS_1250, false);
    let windows_1250_second = encode(&hungarian_second, encoding_rs::WINDOWS_1250, false);
    for (contents, encoding, second_row) in [
        (&iso_2022_jp_first, encoding_rs::ISO_2022_JP, "\\"),
        (&iso_2022_jp_second, encoding_rs::ISO_2022_JP, "¥"),
        (
            &windows_1250_first,
            encoding_rs::WINDOWS_1250,
            "ár = \"drága\"",
        ),
        (
            &windows_1250_second,
            encoding_rs::WINDOWS_1252,
            "ár = \"drága\"",
        ),
    ] {
        let decoded = file_content::decode_text(contents.clone()).unwrap();
        assert_eq!(decoded.encoding, encoding);
        assert_eq!(decoded.text.lines().nth(1), Some(second_row));
    }
    let cases = [
        Case {
            mapped_from_head: false,
            ..utf_8("plain_utf8.py", None)
        },
        Case {
            first: encode(latin_first, encoding_rs::WINDOWS_1252, false),
            second: encode(latin_second, encoding_rs::WINDOWS_1252, false),
            ..utf_8("latin.py", None)
        },
        utf_8(
            "reencoded.py",
            Some(encode(latin_second, encoding_rs::WINDOWS_1252, false)),
        ),
        utf_8(
            "bom_added.py",
            Some(encode(latin_second, encoding_rs::UTF_8, true)),
        ),
        Case {
            first: encode("a\nb\nc\nd\n", encoding_rs::UTF_8, true),
            second: encode("a\nb\nC\nd\n", encoding_rs::UTF_8, true),
            row_commits: &[1, 0, 2, 1],
            ..utf_8("bom_committed.py", None)
        },
        Case {
            first: encode("a\r\nb\r\nc\nd\r\n", encoding_rs::UTF_8, true),
            second: encode("a\r\nb\r\nc\nD\r\n", encoding_rs::UTF_8, true),
            row_commits: &[1, 0, 1, 2],
            ..utf_8("mixed_line_endings.txt", None)
        },
        Case {
            first: encode("keep\nP上Q\nnext\n", encoding_rs::UTF_16LE, true),
            second: encode("keep\nQ\nnext\n", encoding_rs::UTF_16LE, true),
            edited_row: 2,
            row_commits: &[1, 2],
            ..utf_8("working_tree_encoding.txt", None)
        },
        Case {
            first: encode("keep\nP上Q\nnext\n", encoding_rs::UTF_16BE, true),
            second: encode("keep\nQ\nnext\n", encoding_rs::UTF_16BE, true),
            edited_row: 2,
            mapped_from_head: false,
            row_commits: &[],
            ..utf_8("utf_16be.txt", None)
        },
        Case {
            first: encode("keep\nP上Q\nnext", encoding_rs::UTF_16LE, true),
            second: encode("keep\nP\nnext", encoding_rs::UTF_16LE, true),
            edited_row: 2,
            mapped_from_head: false,
            row_commits: &[],
            ..utf_8("utf_16le.txt", None)
        },
        Case {
            first: iso_2022_jp_first,
            second: iso_2022_jp_second,
            edited_row: 3,
            mapped_from_head: false,
            row_commits: &[0, 0, 0, 0, 1],
            ..utf_8("iso_2022_jp.txt", None)
        },
        Case {
            first: [
                b"\xfe\xff\x00\n".as_slice(),
                &encode("café?\ndéjà\n", encoding_rs::WINDOWS_1252, false),
            ]
            .concat(),
            second: encode("café?\ndéjà\n", encoding_rs::WINDOWS_1252, false),
            row_commits: &[1],
            ..utf_8("utf_16be_history.txt", None)
        },
        Case {
            first: windows_1250_first,
            second: windows_1250_second,
            edited_row: 2,
            row_commits: &[1, 1, 0, 2],
            ..utf_8("detected_encoding_changed.txt", None)
        },
        Case {
            first: encode("a\n上の行\nb\nc\nd\n", encoding_rs::UTF_16LE, true),
            second: encode("a\n上の行\nB\nc\nd\n", encoding_rs::UTF_16LE, true),
            edited_row: 3,
            row_commits: &[1, 1, 2, 0, 1],
            ..utf_8("utf_16le_textconv.txt", None)
        },
        Case {
            first: encode("keep\ncafé\nold\nlast\n", encoding_rs::UTF_16LE, true),
            second: encode("keep\ncafé\nold\nlast!\n", encoding_rs::UTF_16LE, true),
            edited_row: 2,
            row_commits: &[1, 1, 0, 2],
            ..utf_8("windows_1252_textconv.txt", None)
        },
        Case {
            first: encode("a\nb\nc\nd\n", encoding_rs::UTF_8, true),
            second: encode("a\nb\nc\nD\n", encoding_rs::UTF_8, true),
            row_commits: &[0, 0, 1, 2],
            ..utf_8("drop_first_line.txt", None)
        },
        Case {
            first: encode("a\nb\nc\nd\ne\n", encoding_rs::UTF_8, true),
            second: encode("a\nB\nc\nd\ne\n", encoding_rs::UTF_8, true),
            edited_row: 3,
            row_commits: &[0, 2, 1, 0, 1],
            ..utf_8("first_line_last.txt", None)
        },
        Case {
            first: encode(latin_first, encoding_rs::WINDOWS_1252, false),
            second: encode(latin_second, encoding_rs::WINDOWS_1252, false),
            ..utf_8("identity_textconv.py", None)
        },
        Case {
            first: encode(latin_first, encoding_rs::WINDOWS_1252, false),
            second: encode(latin_second, encoding_rs::WINDOWS_1252, false),
            ..utf_8("disabled_filter.py", None)
        },
        Case {
            renamed_from: Some("old.py"),
            working_copy: Some(encode(latin_second, encoding_rs::UTF_8, true)),
            mapped_from_head: false,
            ..utf_8("renamed.py", None)
        },
        Case {
            first: b"%PDF-1.4\nkeep\nold\nlast\n".to_vec(),
            second: b"%PDF-1.4\nkeep\nold\nlast!\n".to_vec(),
            working_copy: Some(encode("text\nkeep\nold\nlast!\n", encoding_rs::UTF_8, true)),
            edited_row: 2,
            mapped_from_head: false,
            row_commits: &[0, 1, 0, 2],
            ..utf_8("binary_header.txt", None)
        },
        Case {
            first: encode("", encoding_rs::UTF_8, true),
            second: encode("", encoding_rs::UTF_8, true),
            edited_row: 0,
            row_commits: &[],
            ..utf_8("empty.txt", None)
        },
    ];

    let root = TempTree::new(json!({
        "project": {
            ".gitattributes":
                "disabled_filter.py -filter\ndrop_first_line.txt diff=drop_first_line\nfirst_line_last.txt diff=first_line_last\nidentity_textconv.py diff=identity\nutf_16le_textconv.txt diff=utf_16\nwindows_1252_textconv.txt diff=windows_1252\nworking_tree_encoding.txt working-tree-encoding=UTF-16LE-BOM\n"
        }
    }));
    let work_dir = root.path().join("project");
    git_init(&work_dir);
    git_config("diff.drop_first_line.textconv", "sed 1d", &work_dir);
    git_config(
        "diff.first_line_last.textconv",
        "sed -n '1{h;d;};p;${x;p;}'",
        &work_dir,
    );
    git_config("diff.identity.textconv", "cat", &work_dir);
    git_config(
        "diff.utf_16.textconv",
        "iconv -f UTF-16 -t UTF-8",
        &work_dir,
    );
    git_config(
        "diff.windows_1252.textconv",
        "iconv -f UTF-16 -t CP1252",
        &work_dir,
    );
    git_add(".gitattributes", &work_dir);
    let mut commits = Vec::new();
    for is_first in [true, false] {
        for case in &cases {
            let committed_name = case.renamed_from.unwrap_or(case.file_name);
            let contents = if is_first { &case.first } else { &case.second };
            std::fs::write(work_dir.join(committed_name), contents).unwrap();
            git_add(committed_name, &work_dir);
        }
        git_commit("commit", &work_dir);
        commits.push(git_rev_parse("HEAD", &work_dir));
    }
    for case in &cases {
        if let Some(renamed_from) = case.renamed_from {
            git_mv(renamed_from, case.file_name, &work_dir);
        }
        if let Some(working_copy) = &case.working_copy {
            std::fs::write(work_dir.join(case.file_name), working_copy).unwrap();
        }
    }

    let project = Project::test(RealFs::new(None, cx.executor()), [root.path()], cx).await;
    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    for case in cases {
        let file_name = case.file_name;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(work_dir.join(file_name), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            let row = case.edited_row;
            let edited_line = Point::new(row, 0)..Point::new(row, buffer.line_len(row));
            buffer.edit([(edited_line, "changed")], None, cx);
        });

        let git_store = project.read_with(cx, |project, _| project.git_store().clone());
        let head_blame = git_store
            .update(cx, |git_store, cx| {
                git_store.blame_buffer_at_head(&buffer, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            head_blame.is_some(),
            case.mapped_from_head,
            "source of the blame of {file_name}"
        );
        let blame = project
            .update(cx, |project, cx| project.blame_buffer(&buffer, None, cx))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            blame_row_commits(&blame, &commits),
            case.row_commits,
            "blame of {file_name}"
        );
    }
}

#[gpui::test]
async fn test_blame_buffer_at_head_ignores_stale_diff_base(cx: &mut gpui::TestAppContext) {
    disable_git_global_config();
    init_test(cx);
    cx.executor().allow_parking();

    let old_text = "a\nb\nc\nd\ne\n";
    let new_text = "a\nX\nb\nc\ne\n";
    let root = TempTree::new(json!({ "project": { "file.txt": format!("\u{feff}{old_text}") } }));
    let work_dir = root.path().join("project");
    git_init(&work_dir);
    git_add("file.txt", &work_dir);
    git_commit("first", &work_dir);
    let old_sha = git_rev_parse("HEAD", &work_dir);

    let project = Project::test(RealFs::new(None, cx.executor()), [root.path()], cx).await;
    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(work_dir.join("file.txt"), cx)
        })
        .await
        .unwrap();
    let diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });
    let head_sha = |repository: &Entity<Repository>, cx: &App| {
        repository
            .read(cx)
            .head_commit
            .as_ref()
            .map(|commit| commit.sha.to_string())
    };
    cx.update(|cx| {
        assert_eq!(head_sha(&repository, cx), Some(old_sha.clone()));
        assert_eq!(
            diff.read(cx).base_text_string(cx).as_deref(),
            Some(old_text)
        );
    });

    let (head_changed_tx, head_changed_rx) = oneshot::channel::<()>();
    let mut head_changed_tx = Some(head_changed_tx);
    let _subscription = cx.update(|cx| {
        cx.subscribe(&repository, move |_, event, _| {
            if matches!(event, RepositoryEvent::HeadChanged)
                && let Some(tx) = head_changed_tx.take()
            {
                tx.send(()).ok();
            }
        })
    });

    std::fs::write(work_dir.join("file.txt"), format!("\u{feff}{new_text}")).unwrap();
    git_add("file.txt", &work_dir);
    git_commit("second", &work_dir);
    let new_sha = git_rev_parse("HEAD", &work_dir);

    head_changed_rx.await.unwrap();
    let (snapshot_head, diff_base, head_blame) = cx.update(|cx| {
        (
            head_sha(&repository, cx),
            diff.read(cx).base_text_string(cx),
            project
                .read(cx)
                .git_store()
                .clone()
                .update(cx, |git_store, cx| {
                    git_store.blame_buffer_at_head(&buffer, cx)
                }),
        )
    });
    assert_eq!(snapshot_head, Some(new_sha.clone()));
    assert_eq!(diff_base.as_deref(), Some(old_text));

    let head_blame = head_blame.await.unwrap().unwrap();
    assert_eq!(
        blame_row_commits(&head_blame, &[old_sha, new_sha]),
        [1, 2, 1, 1, 1]
    );
}

#[gpui::test]
async fn test_blame_buffer_at_head_with_filter_or_ident(cx: &mut gpui::TestAppContext) {
    disable_git_global_config();
    init_test(cx);
    cx.executor().allow_parking();

    struct Case {
        file_name: &'static str,
        first: &'static str,
        second: &'static str,
        edited_row: Option<u32>,
        row_commits: &'static [u8],
    }

    let ident = |edited_row, row_commits| Case {
        file_name: "ident.txt",
        first: "\u{feff}000\n$Id$\nkeep\nlast\n",
        second: "\u{feff}000\n$Id$\nkeep\nlast\n",
        edited_row,
        row_commits,
    };
    let rot13 = |file_name| Case {
        file_name,
        first: "\u{feff}000\nnycun\nbyq\n123\n",
        second: "\u{feff}000\nnycun\nalpha\n123\n",
        edited_row: Some(2),
        row_commits: &[0, 1, 0, 1],
    };
    let cases = [
        rot13("rot13.txt"),
        rot13("driver_named_unset.txt"),
        rot13("driver_named_unspecified.txt"),
        Case {
            file_name: "upper.txt",
            first: "\u{feff}000\nalpha\n123\n",
            second: "\u{feff}000\nalpha\n123\n",
            edited_row: None,
            row_commits: &[0, 0, 1],
        },
        Case {
            file_name: "bom_only.txt",
            first: "\u{feff}# original\n",
            second: "\u{feff}# original\n",
            edited_row: Some(0),
            row_commits: &[1],
        },
        ident(None, &[0, 1, 1, 1]),
        ident(Some(2), &[0, 1, 0, 1]),
    ];

    let root = TempTree::new(json!({
        "project": {
            ".gitattributes":
                "rot13.txt filter=rot13\ndriver_named_unset.txt filter=unset\ndriver_named_unspecified.txt filter=unspecified\nupper.txt filter=upper\nbom_only.txt filter=bom_only\nident.txt ident\n"
        }
    }));
    let work_dir = root.path().join("project");
    git_init(&work_dir);
    let rot13_command = "tr A-Za-z N-ZA-Mn-za-m";
    for driver in ["rot13", "unset", "unspecified"] {
        git_config(&format!("filter.{driver}.clean"), rot13_command, &work_dir);
        git_config(&format!("filter.{driver}.smudge"), rot13_command, &work_dir);
    }
    git_config(
        "filter.bom_only.clean",
        "printf '\\357\\273\\277'",
        &work_dir,
    );
    git_add(".gitattributes", &work_dir);
    let mut commits = Vec::new();
    for is_first in [true, false] {
        for case in &cases {
            let contents = if is_first { case.first } else { case.second };
            std::fs::write(work_dir.join(case.file_name), contents).unwrap();
            git_add(case.file_name, &work_dir);
        }
        git_commit("commit", &work_dir);
        commits.push(git_rev_parse("HEAD", &work_dir));
    }
    for case in &cases {
        if work_dir.join(case.file_name).exists() {
            std::fs::remove_file(work_dir.join(case.file_name)).unwrap();
        }
    }
    git_output(&["checkout", "--", "."], &work_dir);
    assert_eq!(git_output(&["status", "--porcelain"], &work_dir), "");
    git_config("filter.upper.clean", "tr a-z A-Z", &work_dir);
    assert_eq!(
        std::fs::read_to_string(work_dir.join("rot13.txt")).unwrap(),
        "\u{feff}000\nnycun\nalpha\n123\n"
    );
    assert_eq!(
        git_output(&["cat-file", "blob", "HEAD:rot13.txt"], &work_dir),
        "\u{feff}000\nalpha\nnycun\n123\n"
    );
    assert!(
        std::fs::read_to_string(work_dir.join("ident.txt"))
            .unwrap()
            .starts_with("\u{feff}000\n$Id: ")
    );

    let project = Project::test(RealFs::new(None, cx.executor()), [root.path()], cx).await;
    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    for case in cases {
        let file_name = case.file_name;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(work_dir.join(file_name), cx)
            })
            .await
            .unwrap();
        if let Some(row) = case.edited_row {
            buffer.update(cx, |buffer, cx| {
                let edited_line = Point::new(row, 0)..Point::new(row, buffer.line_len(row));
                buffer.edit([(edited_line, "changed")], None, cx);
            });
        }

        let git_store = project.read_with(cx, |project, _| project.git_store().clone());
        let head_blame = git_store
            .update(cx, |git_store, cx| {
                git_store.blame_buffer_at_head(&buffer, cx)
            })
            .await
            .unwrap();
        assert!(head_blame.is_none(), "source of the blame of {file_name}");
        let blame = project
            .update(cx, |project, cx| project.blame_buffer(&buffer, None, cx))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            blame_row_commits(&blame, &commits),
            case.row_commits,
            "blame of {file_name} edited at {:?}",
            case.edited_row
        );
    }

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(work_dir.join("rot13.txt"), cx)
        })
        .await
        .unwrap();
    let blame = project.update(cx, |project, cx| {
        let blame = project.blame_buffer(&buffer, None, cx);
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(Point::zero()..Point::zero(), "later\n")], None, cx);
        });
        blame
    });
    assert_eq!(
        blame_row_commits(&blame.await.unwrap().unwrap(), &commits),
        [0, 1, 2, 1]
    );

    buffer.update(cx, |buffer, cx| {
        buffer.set_text("000\nalpha\nnycun\n123\n", cx);
    });
    let blame = project
        .update(cx, |project, cx| project.blame_buffer(&buffer, None, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blame_row_commits(&blame, &commits), [0, 2, 0, 1]);
}

#[gpui::test]
async fn test_blame_buffer_falls_back_when_head_blame_fails(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    let file_bytes = b"\xef\xbb\xbfone\ntwo\n".to_vec();
    fs.insert_tree(path!("/project"), json!({ ".git": {} }))
        .await;
    fs.insert_file(path!("/project/file.txt"), file_bytes.clone())
        .await;
    let dot_git = Path::new(path!("/project/.git"));
    let head_sha = "a".repeat(40);
    let fallback_sha = "b".repeat(40).parse::<git::Oid>().unwrap();
    fs.with_git_state(dot_git, true, |state| {
        state
            .head_contents
            .insert(RepoPath::from_rel_path(rel_path("file.txt")), file_bytes);
        state.index_contents = state.head_contents.clone();
        state.refs.insert("HEAD".into(), head_sha.clone());
    })
    .unwrap();
    fs.set_blame_for_repo(
        dot_git,
        vec![(
            RepoPath::from_rel_path(rel_path("file.txt")),
            git::blame::Blame {
                entries: vec![git::blame::BlameEntry {
                    sha: fallback_sha,
                    range: 0..2,
                    original_line_number: 1,
                    author: None,
                    author_mail: None,
                    author_time: None,
                    author_tz: None,
                    committer_name: None,
                    committer_email: None,
                    committer_time: None,
                    committer_tz: None,
                    summary: None,
                    previous: None,
                    filename: String::from("file.txt"),
                    boundary: false,
                }],
                ..git::blame::Blame::default()
            },
        )],
    );

    let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();
    let loaded_head_sha = project.read_with(cx, |project, cx| {
        project
            .repositories(cx)
            .values()
            .next()
            .unwrap()
            .read(cx)
            .head_commit
            .as_ref()
            .map(|commit| commit.sha.to_string())
    });
    assert_eq!(loaded_head_sha.as_deref(), Some(head_sha.as_str()));

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/project/file.txt"), cx)
        })
        .await
        .unwrap();
    assert!(buffer.read_with(cx, |buffer, _| buffer.has_bom()));

    let git_store = project.read_with(cx, |project, _| project.git_store().clone());
    let head_blame = git_store
        .update(cx, |git_store, cx| {
            git_store.blame_buffer_at_head(&buffer, cx)
        })
        .await
        .unwrap();
    assert!(head_blame.is_none());

    let blame = project
        .update(cx, |project, cx| project.blame_buffer(&buffer, None, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        blame
            .entries
            .into_iter()
            .map(|entry| (entry.sha, entry.range))
            .collect::<Vec<_>>(),
        [(fallback_sha, 0..2)]
    );
}

fn blame_row_commits(blame: &git::blame::Blame, commits: &[String]) -> Vec<u8> {
    let mut row_commits = Vec::new();
    for entry in &blame.entries {
        let commit = commits
            .iter()
            .position(|commit| *commit == entry.sha.to_string())
            .unwrap();
        row_commits.resize(entry.range.end as usize, 0);
        row_commits[entry.range.start as usize..].fill(commit as u8 + 1);
    }
    row_commits
}

fn disable_git_global_config() {
    unsafe {
        env::set_var("GIT_CONFIG_GLOBAL", "");
        env::set_var("GIT_CONFIG_SYSTEM", "");
    }
}

#[gpui::test(iterations = 25)]
async fn test_staging_random_hunks(
    mut rng: StdRng,
    _executor: BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    let operations = env::var("OPERATIONS")
        .map(|i| i.parse().expect("invalid `OPERATIONS` variable"))
        .unwrap_or(20);

    use DiffHunkSecondaryStatus::*;
    init_test(cx);

    let committed_text = (0..40).map(|i| format!("line {i}\n")).collect::<String>();
    let index_text = committed_text.clone();
    let buffer_text = (0..40)
        .map(|i| match i {
            35 => format!("line {i}\ninserted after {i}\n"),
            _ if i < 30 && i % 5 == 0 => format!("line {i} (modified)\n"),
            _ => format!("line {i}\n"),
        })
        .collect::<String>();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".git": {},
            "file.txt": buffer_text.clone()
        }),
    )
    .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_text.clone())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", index_text.clone())],
    );
    let repo = fs
        .open_repo(path!("/dir/.git").as_ref(), Some("git".as_ref()))
        .unwrap();

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/file.txt"), cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    let mut hunks = uncommitted_diff.update(cx, |diff, cx| {
        diff.snapshot(cx).hunks(&snapshot).collect::<Vec<_>>()
    });
    assert_eq!(hunks.len(), 7);
    let insertion_hunk = hunks
        .iter()
        .find(|hunk| hunk.diff_base_byte_range.is_empty())
        .unwrap()
        .clone();
    fs.pause_events();
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(
                buffer.clone(),
                unstaged_diff,
                vec![insertion_hunk.buffer_range.clone()],
                cx,
            )
        })
        .detach();
    project
        .update(cx, |project, cx| {
            project.unstage_uncommitted_hunks(
                buffer.clone(),
                uncommitted_diff.clone(),
                vec![insertion_hunk.buffer_range],
                cx,
            )
        })
        .detach();
    cx.executor().run_until_parked();
    assert_eq!(
        repo.load_index_text(RepoPath::from_rel_path(rel_path("file.txt")))
            .await
            .unwrap(),
        index_text.as_bytes()
    );
    fs.unpause_events_and_flush();
    cx.run_until_parked();
    hunks = uncommitted_diff.update(cx, |diff, cx| {
        diff.snapshot(cx).hunks(&snapshot).collect::<Vec<_>>()
    });
    assert_eq!(hunks.len(), 7);

    for _i in 0..operations {
        let hunk_ix = rng.random_range(0..hunks.len());
        let hunk = &mut hunks[hunk_ix];
        let row = hunk.range.start.row;

        let range = hunk.buffer_range.clone();
        if hunk.status().has_secondary_hunk() {
            log::info!("staging hunk at {row}");
            project
                .update(cx, |project, cx| {
                    let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
                    project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
                })
                .detach();
            hunk.secondary_status = SecondaryHunkRemovalPending;
        } else {
            log::info!("unstaging hunk at {row}");
            project
                .update(cx, |project, cx| {
                    project.unstage_uncommitted_hunks(
                        buffer.clone(),
                        uncommitted_diff.clone(),
                        vec![range],
                        cx,
                    )
                })
                .detach();
            hunk.secondary_status = SecondaryHunkAdditionPending;
        }

        for _ in 0..rng.random_range(0..10) {
            log::info!("yielding");
            cx.executor().simulate_random_delay().await;
        }
    }

    cx.executor().run_until_parked();

    for hunk in &mut hunks {
        if hunk.secondary_status == SecondaryHunkRemovalPending {
            hunk.secondary_status = NoSecondaryHunk;
        } else if hunk.secondary_status == SecondaryHunkAdditionPending {
            hunk.secondary_status = HasSecondaryHunk;
        }
    }

    log::info!(
        "index text:\n{}",
        String::from_utf8_lossy(
            &repo
                .load_index_text(RepoPath::from_rel_path(rel_path("file.txt")))
                .await
                .unwrap()
        )
    );

    uncommitted_diff.update(cx, |diff, cx| {
        let expected_hunks = hunks
            .iter()
            .map(|hunk| (hunk.range.start.row, hunk.secondary_status))
            .collect::<Vec<_>>();
        let actual_hunks = diff
            .snapshot(cx)
            .hunks(&snapshot)
            .map(|hunk| (hunk.range.start.row, hunk.secondary_status))
            .collect::<Vec<_>>();
        assert_eq!(actual_hunks, expected_hunks);
    });
}

#[gpui::test(iterations = 25)]
async fn test_staging_random_hunks_with_edits(
    mut rng: StdRng,
    _executor: BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    let operations = env::var("OPERATIONS")
        .map(|i| i.parse().expect("invalid `OPERATIONS` variable"))
        .unwrap_or(30);

    init_test(cx);

    fn disk_index_text(fs: &FakeFs) -> String {
        let bytes = fs
            .with_git_state(path!("/dir/.git").as_ref(), false, |state| {
                state
                    .index_contents
                    .get(&repo_path("file.txt"))
                    .cloned()
                    .expect("file is always present in the index")
            })
            .unwrap();
        String::from_utf8(bytes).expect("test index contents are valid UTF-8")
    }

    fn random_row_range(
        snapshot: &text::BufferSnapshot,
        rng: &mut StdRng,
    ) -> (Range<Anchor>, Range<u32>) {
        let max_row = snapshot.max_point().row;
        let start_row = rng.random_range(0..=max_row);
        let end_row = rng.random_range(start_row..=max_row.min(start_row + 5));
        let start = Point::new(start_row, 0);
        let end = Point::new(end_row, snapshot.line_len(end_row));
        (
            snapshot.anchor_before(start)..snapshot.anchor_after(end),
            start_row..end_row,
        )
    }

    fn capture_diff_state(
        diff: &Entity<BufferDiff>,
        cx: &mut gpui::TestAppContext,
    ) -> (
        String,
        Option<String>,
        Vec<(Range<Point>, Range<usize>, DiffHunkSecondaryStatus)>,
    ) {
        diff.read_with(cx, |diff, cx| {
            let snapshot = diff.snapshot(cx);
            let buffer_snapshot = snapshot.buffer_snapshot().clone();
            let hunks = snapshot
                .hunks(&buffer_snapshot)
                .map(|hunk| {
                    (
                        hunk.range.clone(),
                        hunk.diff_base_byte_range.clone(),
                        hunk.secondary_status,
                    )
                })
                .collect();
            (buffer_snapshot.text(), snapshot.base_text_string(), hunks)
        })
    }

    fn assert_settled(diff: &Entity<BufferDiff>, name: &str, cx: &mut gpui::TestAppContext) {
        diff.read_with(cx, |diff, cx| {
            let snapshot = diff.snapshot(cx);
            let buffer_snapshot = snapshot.buffer_snapshot().clone();
            let cooked = snapshot
                .hunks(&buffer_snapshot)
                .map(|hunk| (hunk.range.clone(), hunk.secondary_status))
                .collect::<Vec<_>>();
            for (range, status) in &cooked {
                assert!(
                    !matches!(
                        status,
                        DiffHunkSecondaryStatus::SecondaryHunkAdditionPending
                            | DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
                    ),
                    "{name} hunk at {range:?} still has pending status {status:?} after settling"
                );
            }
            let full_range = Anchor::min_max_range_for_buffer(buffer_snapshot.remote_id());
            let raw_ranges = snapshot
                .raw_hunks_intersecting_range(full_range, &buffer_snapshot)
                .map(|hunk| hunk.range)
                .collect::<Vec<_>>();
            let cooked_ranges = cooked
                .into_iter()
                .map(|(range, _)| range)
                .collect::<Vec<_>>();
            assert_eq!(
                raw_ranges, cooked_ranges,
                "{name} still has suppressed hunks after settling"
            );
        })
    }

    let mut committed_text = (0..40)
        .map(|i| match i {
            _ if i % 5 == 0 => format!("line {i} αβ🍐\n"),
            _ => format!("line {i}\n"),
        })
        .collect::<String>();
    let index_text = (0..40)
        .map(|i| match i {
            10 => "line 10 (modified ✅)\n".to_string(),
            20 => "line 20 (staged-only ⭐)\n".to_string(),
            _ if i % 5 == 0 => format!("line {i} αβ🍐\n"),
            _ => format!("line {i}\n"),
        })
        .collect::<String>();
    let buffer_text = (0..40)
        .map(|i| match i {
            35 => format!("line {i} αβ🍐\ninserted after {i}\n"),
            _ if i < 30 && i % 5 == 0 => format!("line {i} (modified ✅)\n"),
            _ if i % 5 == 0 => format!("line {i} αβ🍐\n"),
            _ => format!("line {i}\n"),
        })
        .collect::<String>();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".git": {},
            "file.txt": buffer_text.clone()
        }),
    )
    .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_text.clone())],
        "deadbeef",
    );
    fs.set_index_for_repo(path!("/dir/.git").as_ref(), &[("file.txt", index_text)]);
    let repo = fs
        .open_repo(path!("/dir/.git").as_ref(), Some("git".as_ref()))
        .unwrap();

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/file.txt"), cx)
        })
        .await
        .unwrap();
    let unstaged_diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let (staged_diff, index_buffer) = project
        .update(cx, |project, cx| {
            project.open_staged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let mut events_paused = false;
    let mut commit_count = 0;
    for _ in 0..operations {
        match rng.random_range(0..100) {
            0..20 => {
                let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
                let (range, rows) = random_row_range(&snapshot, &mut rng);
                log::info!("staging rows {rows:?}");
                project
                    .update(cx, |project, cx| {
                        project.stage_hunks(buffer.clone(), unstaged_diff.clone(), vec![range], cx)
                    })
                    .detach();
            }
            20..35 => {
                let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
                let (range, rows) = random_row_range(&snapshot, &mut rng);
                log::info!("unstaging rows {rows:?} via the uncommitted diff");
                project
                    .update(cx, |project, cx| {
                        project.unstage_uncommitted_hunks(
                            buffer.clone(),
                            uncommitted_diff.clone(),
                            vec![range],
                            cx,
                        )
                    })
                    .detach();
            }
            35..50 => {
                let snapshot = index_buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
                let (range, rows) = random_row_range(&snapshot, &mut rng);
                log::info!("unstaging index rows {rows:?} via the staged diff");
                project
                    .update(cx, |project, cx| {
                        project.unstage_staged_hunks(staged_diff.clone(), vec![range], cx)
                    })
                    .detach();
            }
            // Line-oriented edits keep the file hunk-rich; uniform random
            // splices (`randomly_edit`) delete a quarter of the file on
            // average and quickly collapse it into a single hunk.
            50..75 => {
                let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
                let max_row = snapshot.max_point().row;
                let row = rng.random_range(0..=max_row);
                let row_start = snapshot.point_to_offset(Point::new(row, 0));
                let row_end = snapshot.point_to_offset(Point::new(row, snapshot.line_len(row)));
                let new_text_len = rng.random_range(0..8);
                let new_text = RandomCharIter::new(&mut rng)
                    .take(new_text_len)
                    .collect::<String>();
                let (range, new_text) = match rng.random_range(0..10) {
                    0..3 => (row_start..row_start, format!("{new_text}\n")),
                    3..5 if max_row > 0 => {
                        let end = if row < max_row {
                            snapshot.point_to_offset(Point::new(row + 1, 0))
                        } else {
                            snapshot.len()
                        };
                        (row_start..end, String::new())
                    }
                    5..8 => (row_start..row_end, new_text),
                    _ => {
                        let start = snapshot
                            .clip_offset(rng.random_range(0..=snapshot.len()), text::Bias::Left);
                        let end = snapshot.clip_offset(
                            (start + rng.random_range(0..10)).min(snapshot.len()),
                            text::Bias::Right,
                        );
                        (start..end, new_text)
                    }
                };
                log::info!("editing buffer: {range:?} -> {new_text:?}");
                buffer.update(cx, |buffer, cx| buffer.edit([(range, new_text)], None, cx));
            }
            // Commits and whole-file round-trip checkpoints. The round trips
            // settle first so the resulting index bytes are exactly
            // predictable, which catches wrong-content writes that the
            // settled-consistency checks can't see (a corrupted write becomes
            // the on-disk truth that everything else then agrees with).
            75..82 => {
                let buffer_full_range = Anchor::min_max_range_for_buffer(
                    buffer.read_with(cx, |buffer, _| buffer.remote_id()),
                );
                let index_full_range = Anchor::min_max_range_for_buffer(
                    index_buffer.read_with(cx, |buffer, _| buffer.remote_id()),
                );
                match rng.random_range(0..4) {
                    // Commit: HEAD becomes whatever the index currently
                    // contains on disk, which may lag in-flight optimistic
                    // writes, just like running `git commit` in a terminal.
                    0 => {
                        let new_head = disk_index_text(&fs);
                        commit_count += 1;
                        log::info!("committing (commit {commit_count})");
                        fs.set_head_for_repo(
                            path!("/dir/.git").as_ref(),
                            &[("file.txt", new_head.clone())],
                            format!("sha-{commit_count}"),
                        );
                        committed_text = new_head;
                    }
                    // Stage everything and commit it, like `git add -A &&
                    // git commit`.
                    1 => {
                        log::info!("checkpoint: stage-all, then commit");
                        if events_paused {
                            fs.unpause_events_and_flush();
                            events_paused = false;
                        }
                        cx.run_until_parked();
                        project
                            .update(cx, |project, cx| {
                                project.stage_hunks(
                                    buffer.clone(),
                                    unstaged_diff.clone(),
                                    vec![buffer_full_range],
                                    cx,
                                )
                            })
                            .detach();
                        cx.run_until_parked();
                        let disk = disk_index_text(&fs);
                        let buffer_text = buffer.read_with(cx, |buffer, _| buffer.text());
                        assert_eq!(
                            disk, buffer_text,
                            "after staging everything, the index must equal the worktree"
                        );
                        commit_count += 1;
                        log::info!("committing (commit {commit_count})");
                        fs.set_head_for_repo(
                            path!("/dir/.git").as_ref(),
                            &[("file.txt", disk.clone())],
                            format!("sha-{commit_count}"),
                        );
                        committed_text = disk;
                    }
                    // Unstage everything via the staged diff, which by
                    // definition covers every index-vs-HEAD difference.
                    2 => {
                        log::info!("checkpoint: unstage-all");
                        if events_paused {
                            fs.unpause_events_and_flush();
                            events_paused = false;
                        }
                        cx.run_until_parked();
                        project
                            .update(cx, |project, cx| {
                                project.unstage_staged_hunks(
                                    staged_diff.clone(),
                                    vec![index_full_range],
                                    cx,
                                )
                            })
                            .detach();
                        cx.run_until_parked();
                        let disk = disk_index_text(&fs);
                        assert_eq!(
                            disk, committed_text,
                            "after unstaging everything, the index must equal HEAD"
                        );
                    }
                    // Unstage everything and immediately re-stage everything
                    // with no settling in between: the re-stage must supersede
                    // the in-flight unstage (the footprint mechanism), leaving
                    // the index equal to the worktree.
                    _ => {
                        log::info!("checkpoint: unstage-all then stage-all");
                        if events_paused {
                            fs.unpause_events_and_flush();
                            events_paused = false;
                        }
                        cx.run_until_parked();
                        project
                            .update(cx, |project, cx| {
                                project.unstage_staged_hunks(
                                    staged_diff.clone(),
                                    vec![index_full_range],
                                    cx,
                                )
                            })
                            .detach();
                        project
                            .update(cx, |project, cx| {
                                project.stage_hunks(
                                    buffer.clone(),
                                    unstaged_diff.clone(),
                                    vec![buffer_full_range],
                                    cx,
                                )
                            })
                            .detach();
                        cx.run_until_parked();
                        let disk = disk_index_text(&fs);
                        let buffer_text = buffer.read_with(cx, |buffer, _| buffer.text());
                        assert_eq!(
                            disk, buffer_text,
                            "re-staging everything must supersede the in-flight unstage"
                        );
                    }
                }
            }
            82..90 => {
                if events_paused {
                    log::info!("unpausing fs events");
                    fs.unpause_events_and_flush();
                    events_paused = false;
                } else {
                    log::info!("pausing fs events");
                    fs.pause_events();
                    events_paused = true;
                }
            }
            _ => {
                log::info!("settling");
                if events_paused {
                    fs.unpause_events_and_flush();
                    events_paused = false;
                }
                cx.run_until_parked();
            }
        }

        for _ in 0..rng.random_range(0..5) {
            cx.executor().simulate_random_delay().await;
        }
    }

    if events_paused {
        fs.unpause_events_and_flush();
    }
    cx.run_until_parked();

    assert_settled(&unstaged_diff, "unstaged diff", cx);
    assert_settled(&staged_diff, "staged diff", cx);
    assert_settled(&uncommitted_diff, "uncommitted diff", cx);

    let old_unstaged_state = capture_diff_state(&unstaged_diff, cx);
    let old_staged_state = capture_diff_state(&staged_diff, cx);
    let old_uncommitted_state = capture_diff_state(&uncommitted_diff, cx);

    let disk_index_text = String::from_utf8(
        repo.load_index_text(RepoPath::from_rel_path(rel_path("file.txt")))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        old_unstaged_state.1.as_deref(),
        Some(disk_index_text.as_str()),
        "unstaged diff base text differs from the index on disk"
    );
    assert_eq!(
        old_staged_state.0, disk_index_text,
        "staged diff buffer differs from the index on disk"
    );
    assert_eq!(
        old_staged_state.1.as_deref(),
        Some(committed_text.as_str()),
        "staged diff base text differs from HEAD"
    );
    assert_eq!(
        old_uncommitted_state.1.as_deref(),
        Some(committed_text.as_str()),
        "uncommitted diff base text differs from HEAD"
    );

    // Differential check: a from-scratch computation over (HEAD, index,
    // worktree) must agree with the incrementally-maintained state that just
    // settled.
    let old_entity_ids = [
        unstaged_diff.entity_id(),
        staged_diff.entity_id(),
        uncommitted_diff.entity_id(),
    ];
    drop(unstaged_diff);
    drop(staged_diff);
    drop(uncommitted_diff);
    // An empty update flushes effects so that the dropped entities are
    // actually released before we reopen.
    cx.update(|_| {});
    cx.run_until_parked();

    let unstaged_diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let (staged_diff, _) = project
        .update(cx, |project, cx| {
            project.open_staged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_ne!(
        unstaged_diff.entity_id(),
        old_entity_ids[0],
        "the unstaged diff was not actually closed"
    );
    assert_ne!(
        staged_diff.entity_id(),
        old_entity_ids[1],
        "the staged diff was not actually closed"
    );
    assert_ne!(
        uncommitted_diff.entity_id(),
        old_entity_ids[2],
        "the uncommitted diff was not actually closed"
    );

    assert_eq!(
        capture_diff_state(&unstaged_diff, cx),
        old_unstaged_state,
        "reopened unstaged diff differs from the settled one"
    );
    assert_eq!(
        capture_diff_state(&staged_diff, cx),
        old_staged_state,
        "reopened staged diff differs from the settled one"
    );
    assert_eq!(
        capture_diff_state(&uncommitted_diff, cx),
        old_uncommitted_state,
        "reopened uncommitted diff differs from the settled one"
    );
}

#[gpui::test]
async fn test_single_file_diffs(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let committed_contents = r#"
        fn main() {
            println!("hello from HEAD");
        }
    "#
    .unindent();
    let file_contents = r#"
        fn main() {
            println!("hello from the working copy");
        }
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
           "src": {
               "main.rs": file_contents,
           }
        }),
    )
    .await;

    fs.set_head_for_repo(
        Path::new("/dir/.git"),
        &[("src/main.rs", committed_contents.clone())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        Path::new("/dir/.git"),
        &[("src/main.rs", committed_contents.clone())],
    );

    let project = Project::test(fs.clone(), ["/dir/src/main.rs".as_ref()], cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/src/main.rs", cx)
        })
        .await
        .unwrap();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();
    uncommitted_diff.update(cx, |uncommitted_diff, cx| {
        let snapshot = buffer.read(cx).snapshot();
        assert_hunks(
            uncommitted_diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &uncommitted_diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "    println!(\"hello from HEAD\");\n",
                "    println!(\"hello from the working copy\");\n",
                DiffHunkStatus {
                    kind: DiffHunkStatusKind::Modified,
                    secondary: DiffHunkSecondaryStatus::HasSecondaryHunk,
                },
            )],
        );
    });
}

// TODO: Should we test this on Windows also?
#[gpui::test]
#[cfg(not(windows))]
async fn test_staging_hunk_preserve_executable_permission(cx: &mut gpui::TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    init_test(cx);
    cx.executor().allow_parking();
    let committed_contents = "bar\n";
    let file_contents = "baz\n";
    let root = TempTree::new(json!({
        "project": {
            "foo": committed_contents
        },
    }));

    let work_dir = root.path().join("project");
    let file_path = work_dir.join("foo");
    let repo = git_init(work_dir.as_path());
    let mut perms = std::fs::metadata(&file_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&file_path, perms).unwrap();
    git_add("foo", &repo);
    git_commit("Initial commit", &repo);
    std::fs::write(&file_path, file_contents).unwrap();

    let project = Project::test(RealFs::new(None, cx.executor()), [root.path()], cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(file_path.as_path(), cx)
        })
        .await
        .unwrap();

    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());

    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    let ranges = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .map(|hunk| hunk.buffer_range)
            .collect::<Vec<_>>()
    });
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, ranges, cx)
        })
        .detach();

    cx.run_until_parked();

    let output = smol::process::Command::new("git")
        .current_dir(&work_dir)
        .args(["diff", "--staged"])
        .output()
        .await
        .unwrap();

    let staged_diff = String::from_utf8_lossy(&output.stdout);

    assert!(
        !staged_diff.contains("new mode 100644"),
        "Staging should not change file mode from 755 to 644.\ngit diff --staged:\n{}",
        staged_diff
    );

    let output = smol::process::Command::new("git")
        .current_dir(&work_dir)
        .args(["ls-files", "-s"])
        .output()
        .await
        .unwrap();
    let index_contents = String::from_utf8_lossy(&output.stdout);

    assert!(
        index_contents.contains("100755"),
        "Index should show file as executable (100755).\ngit ls-files -s:\n{}",
        index_contents
    );
}

#[gpui::test]
async fn test_repository_and_path_for_project_path(
    background_executor: BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(background_executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "c.txt": "",
            "dir1": {
                ".git": {},
                "deps": {
                    "dep1": {
                        ".git": {},
                        "src": {
                            "a.txt": ""
                        }
                    }
                },
                "src": {
                    "b.txt": ""
                }
            },
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let tree_id = tree.read_with(cx, |tree, _| tree.id());
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        let git_store = project.git_store().read(cx);
        let pairs = [
            ("c.txt", None),
            ("dir1/src/b.txt", Some((path!("/root/dir1"), "src/b.txt"))),
            (
                "dir1/deps/dep1/src/a.txt",
                Some((path!("/root/dir1/deps/dep1"), "src/a.txt")),
            ),
        ];
        let expected = pairs
            .iter()
            .map(|(path, result)| {
                (
                    path,
                    result.map(|(repo, repo_path)| {
                        (Path::new(repo).into(), RepoPath::new(repo_path).unwrap())
                    }),
                )
            })
            .collect::<Vec<_>>();
        let actual = pairs
            .iter()
            .map(|(path, _)| {
                let project_path = (tree_id, rel_path(path)).into();
                let result = maybe!({
                    let (repo, repo_path) =
                        git_store.repository_and_path_for_project_path(&project_path, cx)?;
                    Some((repo.read(cx).work_directory_abs_path.clone(), repo_path))
                });
                (path, result)
            })
            .collect::<Vec<_>>();
        pretty_assertions::assert_eq!(expected, actual);
    });

    fs.remove_dir(path!("/root/dir1/.git").as_ref(), RemoveOptions::default())
        .await
        .unwrap();
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        let git_store = project.git_store().read(cx);
        assert_eq!(
            git_store.repository_and_path_for_project_path(
                &(tree_id, rel_path("dir1/src/b.txt")).into(),
                cx
            ),
            None
        );
    });
}

#[gpui::test]
async fn test_home_dir_as_git_repository(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.background_executor.clone());
    let home = paths::home_dir();
    fs.insert_tree(
        home,
        json!({
            ".git": {},
            "project": {
                "a.txt": "A"
            },
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [home.join("project").as_ref()], cx).await;
    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let tree_id = tree.read_with(cx, |tree, _| tree.id());

    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    tree.flush_fs_events(cx).await;

    project.read_with(cx, |project, cx| {
        let containing = project
            .git_store()
            .read(cx)
            .repository_and_path_for_project_path(&(tree_id, rel_path("a.txt")).into(), cx);
        assert!(containing.is_none());
    });

    let project = Project::test(fs.clone(), [home.as_ref()], cx).await;
    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    let tree_id = tree.read_with(cx, |tree, _| tree.id());
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    tree.flush_fs_events(cx).await;

    project.read_with(cx, |project, cx| {
        let containing = project
            .git_store()
            .read(cx)
            .repository_and_path_for_project_path(&(tree_id, rel_path("project/a.txt")).into(), cx);
        assert_eq!(
            containing
                .unwrap()
                .0
                .read(cx)
                .work_directory_abs_path
                .as_ref(),
            home,
        );
    });
}

#[gpui::test]
async fn test_git_repository_status(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let root = TempTree::new(json!({
        "project": {
            "a.txt": "a",    // Modified
            "b.txt": "bb",   // Added
            "c.txt": "ccc",  // Unchanged
            "d.txt": "dddd", // Deleted
        },
    }));

    // Set up git repository before creating the project.
    let work_dir = root.path().join("project");
    let repo = git_init(work_dir.as_path());
    git_add("a.txt", &repo);
    git_add("c.txt", &repo);
    git_add("d.txt", &repo);
    git_commit("Initial commit", &repo);
    std::fs::remove_file(work_dir.join("d.txt")).unwrap();
    std::fs::write(work_dir.join("a.txt"), "aa").unwrap();

    let project = Project::test(RealFs::new(None, cx.executor()), [root.path()], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    // Check that the right git state is observed on startup
    repository.read_with(cx, |repository, _| {
        let entries = repository.cached_status().collect::<Vec<_>>();
        assert_eq!(
            entries,
            [
                StatusEntry {
                    repo_path: repo_path("a.txt"),
                    status: StatusCode::Modified.worktree(),
                    diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                    staged_diff_stat: None,
                    unstaged_diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                },
                StatusEntry {
                    repo_path: repo_path("b.txt"),
                    status: FileStatus::Untracked,
                    diff_stat: None,
                    staged_diff_stat: None,
                    unstaged_diff_stat: None,
                },
                StatusEntry {
                    repo_path: repo_path("d.txt"),
                    status: StatusCode::Deleted.worktree(),
                    diff_stat: Some(DiffStat {
                        added: 0,
                        deleted: 1,
                    }),
                    staged_diff_stat: None,
                    unstaged_diff_stat: Some(DiffStat {
                        added: 0,
                        deleted: 1,
                    }),
                },
            ]
        );
    });

    std::fs::write(work_dir.join("c.txt"), "some changes").unwrap();

    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    repository.read_with(cx, |repository, _| {
        let entries = repository.cached_status().collect::<Vec<_>>();
        assert_eq!(
            entries,
            [
                StatusEntry {
                    repo_path: repo_path("a.txt"),
                    status: StatusCode::Modified.worktree(),
                    diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                    staged_diff_stat: None,
                    unstaged_diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                },
                StatusEntry {
                    repo_path: repo_path("b.txt"),
                    status: FileStatus::Untracked,
                    diff_stat: None,
                    staged_diff_stat: None,
                    unstaged_diff_stat: None,
                },
                StatusEntry {
                    repo_path: repo_path("c.txt"),
                    status: StatusCode::Modified.worktree(),
                    diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                    staged_diff_stat: None,
                    unstaged_diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                },
                StatusEntry {
                    repo_path: repo_path("d.txt"),
                    status: StatusCode::Deleted.worktree(),
                    diff_stat: Some(DiffStat {
                        added: 0,
                        deleted: 1,
                    }),
                    staged_diff_stat: None,
                    unstaged_diff_stat: Some(DiffStat {
                        added: 0,
                        deleted: 1,
                    }),
                },
            ]
        );
    });

    git_add("a.txt", &repo);
    git_add("c.txt", &repo);
    git_remove_index(Path::new("d.txt"), &repo);
    git_commit("Another commit", &repo);
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    std::fs::remove_file(work_dir.join("a.txt")).unwrap();
    std::fs::remove_file(work_dir.join("b.txt")).unwrap();
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    repository.read_with(cx, |repository, _cx| {
        let entries = repository.cached_status().collect::<Vec<_>>();

        // Deleting an untracked entry, b.txt, should leave no status
        // a.txt was tracked, and so should have a status
        assert_eq!(
            entries,
            [StatusEntry {
                repo_path: repo_path("a.txt"),
                status: StatusCode::Deleted.worktree(),
                diff_stat: Some(DiffStat {
                    added: 0,
                    deleted: 1,
                }),
                staged_diff_stat: None,
                unstaged_diff_stat: Some(DiffStat {
                    added: 0,
                    deleted: 1,
                }),
            }]
        );
    });
}

#[gpui::test]
async fn test_git_repository_status_removes_directory_descendants(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "project": {
                ".git": {},
                "ci2": {
                    "Dockerfile.namespace": "untracked",
                },
            },
        }),
    )
    .await;
    fs.set_status_for_repo(
        path!("/root/project/.git").as_ref(),
        &[("ci2/Dockerfile.namespace", FileStatus::Untracked)],
    );

    let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    repository.read_with(cx, |repository, _| {
        assert_eq!(
            repository.cached_status().collect::<Vec<_>>(),
            [StatusEntry {
                repo_path: repo_path("ci2/Dockerfile.namespace"),
                status: FileStatus::Untracked,
                diff_stat: None,
                staged_diff_stat: None,
                unstaged_diff_stat: None,
            }]
        );
    });

    fs.pause_events();
    fs.create_dir(path!("/root/project/ci3").as_ref())
        .await
        .unwrap();
    fs.copy_file(
        path!("/root/project/ci2/Dockerfile.namespace").as_ref(),
        path!("/root/project/ci3/Dockerfile.namespace").as_ref(),
        Default::default(),
    )
    .await
    .unwrap();
    fs.remove_dir(
        path!("/root/project/ci2").as_ref(),
        RemoveOptions {
            recursive: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    fs.clear_buffered_events();
    fs.unpause_events_and_flush();
    fs.emit_fs_event(path!("/root/project/ci2"), Some(PathEventKind::Removed));
    fs.emit_fs_event(path!("/root/project/ci3"), Some(PathEventKind::Created));

    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    repository.read_with(cx, |repository, _| {
        assert_eq!(
            repository.cached_status().collect::<Vec<_>>(),
            [StatusEntry {
                repo_path: repo_path("ci3/Dockerfile.namespace"),
                status: FileStatus::Untracked,
                diff_stat: None,
                staged_diff_stat: None,
                unstaged_diff_stat: None,
            }]
        );
    });
}

#[cfg(target_os = "linux")]
#[gpui::test(retries = 5)]
async fn test_git_events_after_project_excludes_dot_git(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(vec!["foo".to_string()]));
            });
        });
    });

    let root = TempTree::new(json!({
        "project": {
            "a.txt": "a",
        },
    }));

    let work_dir = root.path().join("project");
    let repo = git_init(&work_dir);
    git_add("a.txt", &repo);
    git_commit("Initial commit", &repo);
    git_branch("other-branch", &repo);

    let project = Project::test(RealFs::new(None, cx.executor()), [work_dir.as_path()], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });
    let branch = repository.read_with(cx, |repository, _| {
        repository
            .snapshot()
            .branch
            .as_ref()
            .map(|branch| branch.ref_name.to_string())
    });
    assert_eq!(branch.as_deref(), Some("refs/heads/main"));

    let worktree_id = tree.read_with(cx, |tree, _| tree.id());
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store
            .set_local_settings(
                worktree_id,
                LocalSettingsPath::InWorktree(Arc::from(RelPath::empty())),
                LocalSettingsKind::Settings,
                Some(r#"{ "file_scan_exclusions": ["**/.git"] }"#),
                cx,
            )
            .unwrap();
    });
    cx.read(|cx| tree.read(cx).as_local().unwrap().scan_complete())
        .await;
    cx.executor().run_until_parked();

    cx.update(|cx| {
        assert!(tree.read(cx).entry_for_path(rel_path(".git")).is_none());
    });

    git_checkout("other-branch", &repo);

    let mut events = cx.events::<RepositoryEvent, _>(&repository);
    let timeout = futures::FutureExt::fuse(cx.background_executor.timer(Duration::from_secs(5)));
    futures::pin_mut!(timeout);
    loop {
        let branch = repository.read_with(cx, |repository, _| {
            repository
                .snapshot()
                .branch
                .as_ref()
                .map(|branch| branch.ref_name.to_string())
        });
        if branch.as_deref() == Some("refs/heads/other-branch") {
            break;
        }

        futures::select_biased! {
            _ = events.next() => {}
            _ = timeout => panic!("timed out waiting for repository HEAD update after .git was excluded"),
        }
    }
}

#[gpui::test]
#[ignore]
async fn test_git_status_postprocessing(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let root = TempTree::new(json!({
        "project": {
            "sub": {},
            "a.txt": "",
        },
    }));

    let work_dir = root.path().join("project");
    let repo = git_init(work_dir.as_path());
    // a.txt exists in HEAD and the working copy but is deleted in the index.
    git_add("a.txt", &repo);
    git_commit("Initial commit", &repo);
    git_remove_index("a.txt".as_ref(), &repo);
    // `sub` is a nested git repository.
    let _sub = git_init(&work_dir.join("sub"));

    let project = Project::test(RealFs::new(None, cx.executor()), [root.path()], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .repositories(cx)
            .values()
            .find(|repo| repo.read(cx).work_directory_abs_path.ends_with("project"))
            .unwrap()
            .clone()
    });

    repository.read_with(cx, |repository, _cx| {
        let entries = repository.cached_status().collect::<Vec<_>>();

        // `sub` doesn't appear in our computed statuses.
        // a.txt appears with a combined `DA` status.
        assert_eq!(
            entries,
            [StatusEntry {
                repo_path: repo_path("a.txt"),
                status: TrackedStatus {
                    index_status: StatusCode::Deleted,
                    worktree_status: StatusCode::Added
                }
                .into(),
                diff_stat: None,
                staged_diff_stat: Some(DiffStat {
                    added: 0,
                    deleted: 0,
                }),
                unstaged_diff_stat: None,
            }]
        )
    });
}

#[track_caller]
/// We merge lhs into rhs.
fn merge_pending_ops_snapshots(
    source: Vec<pending_op::PendingOps>,
    mut target: Vec<pending_op::PendingOps>,
) -> Vec<pending_op::PendingOps> {
    for s_ops in source {
        if let Some(idx) = target.iter().zip(0..).find_map(|(ops, idx)| {
            if ops.repo_path == s_ops.repo_path {
                Some(idx)
            } else {
                None
            }
        }) {
            let t_ops = &mut target[idx];
            for s_op in s_ops.ops {
                if let Some(op_idx) = t_ops
                    .ops
                    .iter()
                    .zip(0..)
                    .find_map(|(op, idx)| if op.id == s_op.id { Some(idx) } else { None })
                {
                    let t_op = &mut t_ops.ops[op_idx];
                    match (s_op.job_status, t_op.job_status) {
                        (pending_op::JobStatus::Running, _) => {}
                        (s_st, pending_op::JobStatus::Running) => t_op.job_status = s_st,
                        (s_st, t_st) if s_st == t_st => {}
                        _ => unreachable!(),
                    }
                } else {
                    t_ops.ops.push(s_op);
                }
            }
            t_ops.ops.sort_by_key(|op| op.id);
        } else {
            target.push(s_ops);
        }
    }
    target
}

#[gpui::test]
async fn test_repository_pending_ops_staging(
    executor: gpui::BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "my-repo": {
                ".git": {},
                "a.txt": "a",
            }

        }),
    )
    .await;

    fs.set_status_for_repo(
        path!("/root/my-repo/.git").as_ref(),
        &[("a.txt", FileStatus::Untracked)],
    );

    let project = Project::test(fs.clone(), [path!("/root/my-repo").as_ref()], cx).await;
    let pending_ops_all = Arc::new(Mutex::new(SumTree::default()));
    project.update(cx, |project, cx| {
        let pending_ops_all = pending_ops_all.clone();
        cx.subscribe(project.git_store(), move |_, _, e, _| {
            if let GitStoreEvent::RepositoryUpdated(
                _,
                RepositoryEvent::PendingOpsChanged { pending_ops },
                _,
            ) = e
            {
                let merged = merge_pending_ops_snapshots(
                    pending_ops.items(()),
                    pending_ops_all.lock().items(()),
                );
                *pending_ops_all.lock() = SumTree::from_iter(merged.into_iter(), ());
            }
        })
        .detach();
    });
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let repo = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    // Ensure we have no pending ops for any of the untracked files
    repo.read_with(cx, |repo, _cx| {
        assert!(repo.pending_ops().next().is_none());
    });

    let mut id = 1u16;

    let mut assert_stage = async |path: RepoPath, stage| {
        let git_status = if stage {
            pending_op::GitStatus::Staged
        } else {
            pending_op::GitStatus::Unstaged
        };
        repo.update(cx, |repo, cx| {
            let task = if stage {
                repo.stage_entries(vec![path.clone()], cx)
            } else {
                repo.unstage_entries(vec![path.clone()], cx)
            };
            let ops = repo.pending_ops_for_path(&path).unwrap();
            assert_eq!(
                ops.ops.last(),
                Some(&pending_op::PendingOp {
                    id: id.into(),
                    git_status,
                    job_status: pending_op::JobStatus::Running
                })
            );
            task
        })
        .await
        .unwrap();

        repo.read_with(cx, |repo, _cx| {
            let ops = repo.pending_ops_for_path(&path).unwrap();
            assert_eq!(
                ops.ops.last(),
                Some(&pending_op::PendingOp {
                    id: id.into(),
                    git_status,
                    job_status: pending_op::JobStatus::Finished
                })
            );
        });

        id += 1;
    };

    assert_stage(repo_path("a.txt"), true).await;
    assert_stage(repo_path("a.txt"), false).await;
    assert_stage(repo_path("a.txt"), true).await;
    assert_stage(repo_path("a.txt"), false).await;
    assert_stage(repo_path("a.txt"), true).await;

    cx.run_until_parked();

    assert_eq!(
        pending_ops_all
            .lock()
            .get(&worktree::PathKey(repo_path("a.txt").as_ref().clone()), ())
            .unwrap()
            .ops,
        vec![
            pending_op::PendingOp {
                id: 1u16.into(),
                git_status: pending_op::GitStatus::Staged,
                job_status: pending_op::JobStatus::Finished
            },
            pending_op::PendingOp {
                id: 2u16.into(),
                git_status: pending_op::GitStatus::Unstaged,
                job_status: pending_op::JobStatus::Finished
            },
            pending_op::PendingOp {
                id: 3u16.into(),
                git_status: pending_op::GitStatus::Staged,
                job_status: pending_op::JobStatus::Finished
            },
            pending_op::PendingOp {
                id: 4u16.into(),
                git_status: pending_op::GitStatus::Unstaged,
                job_status: pending_op::JobStatus::Finished
            },
            pending_op::PendingOp {
                id: 5u16.into(),
                git_status: pending_op::GitStatus::Staged,
                job_status: pending_op::JobStatus::Finished
            }
        ],
    );

    repo.update(cx, |repo, _cx| {
        let git_statuses = repo.cached_status().collect::<Vec<_>>();

        assert_eq!(
            git_statuses,
            [StatusEntry {
                repo_path: repo_path("a.txt"),
                status: TrackedStatus {
                    index_status: StatusCode::Added,
                    worktree_status: StatusCode::Unmodified
                }
                .into(),
                diff_stat: Some(DiffStat {
                    added: 1,
                    deleted: 0,
                }),
                staged_diff_stat: Some(DiffStat {
                    added: 1,
                    deleted: 0,
                }),
                unstaged_diff_stat: None,
            }]
        );
    });
}

#[gpui::test]
async fn test_repository_pending_ops_long_running_staging(
    executor: gpui::BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "my-repo": {
                ".git": {},
                "a.txt": "a",
            }

        }),
    )
    .await;

    fs.set_status_for_repo(
        path!("/root/my-repo/.git").as_ref(),
        &[("a.txt", FileStatus::Untracked)],
    );

    let project = Project::test(fs.clone(), [path!("/root/my-repo").as_ref()], cx).await;
    let pending_ops_all = Arc::new(Mutex::new(SumTree::default()));
    project.update(cx, |project, cx| {
        let pending_ops_all = pending_ops_all.clone();
        cx.subscribe(project.git_store(), move |_, _, e, _| {
            if let GitStoreEvent::RepositoryUpdated(
                _,
                RepositoryEvent::PendingOpsChanged { pending_ops },
                _,
            ) = e
            {
                let merged = merge_pending_ops_snapshots(
                    pending_ops.items(()),
                    pending_ops_all.lock().items(()),
                );
                *pending_ops_all.lock() = SumTree::from_iter(merged.into_iter(), ());
            }
        })
        .detach();
    });

    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let repo = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    repo.update(cx, |repo, cx| {
        repo.stage_entries(vec![repo_path("a.txt")], cx)
    })
    .detach();

    repo.update(cx, |repo, cx| {
        repo.stage_entries(vec![repo_path("a.txt")], cx)
    })
    .unwrap()
    .with_timeout(Duration::from_secs(1), &cx.executor())
    .await
    .unwrap();

    cx.run_until_parked();

    assert_eq!(
        pending_ops_all
            .lock()
            .get(&worktree::PathKey(repo_path("a.txt").as_ref().clone()), ())
            .unwrap()
            .ops,
        vec![
            pending_op::PendingOp {
                id: 1u16.into(),
                git_status: pending_op::GitStatus::Staged,
                job_status: pending_op::JobStatus::Skipped
            },
            pending_op::PendingOp {
                id: 2u16.into(),
                git_status: pending_op::GitStatus::Staged,
                job_status: pending_op::JobStatus::Finished
            }
        ],
    );

    repo.update(cx, |repo, _cx| {
        let git_statuses = repo.cached_status().collect::<Vec<_>>();

        assert_eq!(
            git_statuses,
            [StatusEntry {
                repo_path: repo_path("a.txt"),
                status: TrackedStatus {
                    index_status: StatusCode::Added,
                    worktree_status: StatusCode::Unmodified
                }
                .into(),
                diff_stat: Some(DiffStat {
                    added: 1,
                    deleted: 0,
                }),
                staged_diff_stat: Some(DiffStat {
                    added: 1,
                    deleted: 0,
                }),
                unstaged_diff_stat: None,
            }]
        );
    });
}

#[gpui::test]
async fn test_repository_pending_ops_stage_all(
    executor: gpui::BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "my-repo": {
                ".git": {},
                "a.txt": "a",
                "b.txt": "b"
            }

        }),
    )
    .await;

    fs.set_status_for_repo(
        path!("/root/my-repo/.git").as_ref(),
        &[
            ("a.txt", FileStatus::Untracked),
            ("b.txt", FileStatus::Untracked),
        ],
    );

    let project = Project::test(fs.clone(), [path!("/root/my-repo").as_ref()], cx).await;
    let pending_ops_all = Arc::new(Mutex::new(SumTree::default()));
    project.update(cx, |project, cx| {
        let pending_ops_all = pending_ops_all.clone();
        cx.subscribe(project.git_store(), move |_, _, e, _| {
            if let GitStoreEvent::RepositoryUpdated(
                _,
                RepositoryEvent::PendingOpsChanged { pending_ops },
                _,
            ) = e
            {
                let merged = merge_pending_ops_snapshots(
                    pending_ops.items(()),
                    pending_ops_all.lock().items(()),
                );
                *pending_ops_all.lock() = SumTree::from_iter(merged.into_iter(), ());
            }
        })
        .detach();
    });
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let repo = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    repo.update(cx, |repo, cx| {
        repo.stage_entries(vec![repo_path("a.txt")], cx)
    })
    .await
    .unwrap();
    repo.update(cx, |repo, cx| repo.stage_all(cx))
        .await
        .unwrap();
    repo.update(cx, |repo, cx| repo.unstage_all(cx))
        .await
        .unwrap();

    cx.run_until_parked();

    assert_eq!(
        pending_ops_all
            .lock()
            .get(&worktree::PathKey(repo_path("a.txt").as_ref().clone()), ())
            .unwrap()
            .ops,
        vec![
            pending_op::PendingOp {
                id: 1u16.into(),
                git_status: pending_op::GitStatus::Staged,
                job_status: pending_op::JobStatus::Finished
            },
            pending_op::PendingOp {
                id: 2u16.into(),
                git_status: pending_op::GitStatus::Unstaged,
                job_status: pending_op::JobStatus::Finished
            },
        ],
    );
    assert_eq!(
        pending_ops_all
            .lock()
            .get(&worktree::PathKey(repo_path("b.txt").as_ref().clone()), ())
            .unwrap()
            .ops,
        vec![
            pending_op::PendingOp {
                id: 1u16.into(),
                git_status: pending_op::GitStatus::Staged,
                job_status: pending_op::JobStatus::Finished
            },
            pending_op::PendingOp {
                id: 2u16.into(),
                git_status: pending_op::GitStatus::Unstaged,
                job_status: pending_op::JobStatus::Finished
            },
        ],
    );

    repo.update(cx, |repo, _cx| {
        let git_statuses = repo.cached_status().collect::<Vec<_>>();

        assert_eq!(
            git_statuses,
            [
                StatusEntry {
                    repo_path: repo_path("a.txt"),
                    status: FileStatus::Untracked,
                    diff_stat: None,
                    staged_diff_stat: None,
                    unstaged_diff_stat: None,
                },
                StatusEntry {
                    repo_path: repo_path("b.txt"),
                    status: FileStatus::Untracked,
                    diff_stat: None,
                    staged_diff_stat: None,
                    unstaged_diff_stat: None,
                },
            ]
        );
    });
}

#[gpui::test]
async fn test_project_group_keys_remain_distinct_for_sibling_repo_subdirectories(
    executor: gpui::BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "my-repo": {
                ".git": {},
                "packages": {
                    "a": { "file.txt": "a" },
                    "b": { "file.txt": "b" },
                },
            },
        }),
    )
    .await;

    let project_a =
        Project::test(fs.clone(), [path!("/root/my-repo/packages/a").as_ref()], cx).await;
    let project_b = Project::test(fs, [path!("/root/my-repo/packages/b").as_ref()], cx).await;

    project_a
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    project_b
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    let key_a = project_a.read_with(cx, |project, cx| ProjectGroupKey::from_project(project, cx));
    let key_b = project_b.read_with(cx, |project, cx| ProjectGroupKey::from_project(project, cx));

    assert_ne!(key_a, key_b);
    assert_eq!(
        key_a
            .path_list()
            .ordered_paths()
            .map(|path| path.as_path())
            .collect::<Vec<_>>(),
        vec![Path::new(path!("/root/my-repo/packages/a"))]
    );
    assert_eq!(
        key_b
            .path_list()
            .ordered_paths()
            .map(|path| path.as_path())
            .collect::<Vec<_>>(),
        vec![Path::new(path!("/root/my-repo/packages/b"))]
    );
}

fn project_group_key_paths(project: &Entity<Project>, cx: &TestAppContext) -> Vec<PathBuf> {
    project.read_with(cx, |project, cx| {
        ProjectGroupKey::from_project(project, cx)
            .path_list()
            .ordered_paths()
            .cloned()
            .collect()
    })
}

fn project_worktree_paths(
    project: &Entity<Project>,
    cx: &TestAppContext,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    project.read_with(cx, |project, cx| {
        let paths = project.worktree_paths(cx);
        (
            paths.folder_path_list().ordered_paths().cloned().collect(),
            paths
                .main_worktree_path_list()
                .ordered_paths()
                .cloned()
                .collect(),
        )
    })
}

#[gpui::test]
async fn test_project_group_keys_match_for_bare_repo_linked_worktrees(
    executor: gpui::BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "monty": {
                ".git": "gitdir: ./.bare\n",
                ".bare": {
                    "HEAD": "ref: refs/heads/main\n",
                    "worktrees": {
                        "main": {
                            "commondir": "../..",
                            "gitdir": "/root/monty/main/.git",
                        },
                        "feature-a": {
                            "commondir": "../..",
                            "gitdir": "/root/monty/feature-a/.git",
                        },
                        "feature-b": {
                            "commondir": "../..",
                            "gitdir": "/root/monty/feature-b/.git",
                        },
                    },
                },
                "main": {
                    ".git": "gitdir: /root/monty/.bare/worktrees/main\n",
                    "file.txt": "main",
                },
                "feature-a": {
                    ".git": "gitdir: /root/monty/.bare/worktrees/feature-a\n",
                    "file.txt": "a",
                },
                "feature-b": {
                    ".git": "gitdir: /root/monty/.bare/worktrees/feature-b\n",
                    "file.txt": "b",
                },
            },
        }),
    )
    .await;

    let project_root = Project::test(fs.clone(), [path!("/root/monty").as_ref()], cx).await;
    let project_main = Project::test(fs.clone(), [path!("/root/monty/main").as_ref()], cx).await;
    let project_a = Project::test(fs.clone(), [path!("/root/monty/feature-a").as_ref()], cx).await;
    let project_b = Project::test(fs, [path!("/root/monty/feature-b").as_ref()], cx).await;

    project_root
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    project_main
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    project_a
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    project_b
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    for project in [&project_root, &project_main, &project_a, &project_b] {
        assert_eq!(
            project_group_key_paths(project, cx),
            vec![PathBuf::from(path!("/root/monty"))]
        );
    }

    assert_eq!(
        project_worktree_paths(&project_root, cx),
        (
            vec![PathBuf::from(path!("/root/monty"))],
            vec![PathBuf::from(path!("/root/monty"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_main, cx),
        (
            vec![PathBuf::from(path!("/root/monty/main"))],
            vec![PathBuf::from(path!("/root/monty"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_a, cx),
        (
            vec![PathBuf::from(path!("/root/monty/feature-a"))],
            vec![PathBuf::from(path!("/root/monty"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_b, cx),
        (
            vec![PathBuf::from(path!("/root/monty/feature-b"))],
            vec![PathBuf::from(path!("/root/monty"))],
        )
    );
}

#[gpui::test]
async fn test_project_group_keys_for_delta_checkouts(
    executor: gpui::BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor);
    let source_objects = format!("{}\n", path!("/root/my-repo/.git/objects"));
    fs.insert_tree(
        path!("/root"),
        json!({
            "my-repo": {
                ".git": {
                    "HEAD": "ref: refs/heads/main\n",
                    "objects": {},
                },
                ".delta": {
                    "clones": {
                        "aliased": {
                            "my-repo.git": {
                                "HEAD": "ref: refs/heads/aliased\n",
                                "delta": { "copy-baseline": "" },
                                "objects": alternates(path!("/root/alias/.git/objects")),
                            },
                        },
                        "submodule-source": {
                            "my-repo.git": {
                                "HEAD": "ref: refs/heads/submodule\n",
                                "delta": { "copy-baseline": "" },
                                "objects": alternates(path!("/root/super/.git/modules/sub/objects")),
                            },
                        },
                        "managed": {
                            "my-repo.git": {
                                "HEAD": "ref: refs/heads/managed\n",
                                "delta": { "copy-baseline": "" },
                                "objects": alternates(path!("/root/managed/zed.git/objects")),
                            },
                        },
                        "nested": {
                            "my-repo.git": {
                                "HEAD": "ref: refs/heads/nested\n",
                                "config": "[core]\n\tbare = false\n",
                                "delta": { "copy-baseline": "" },
                                "objects": alternates(path!(
                                    "/root/my-repo/.delta/clones/abc/my-repo.git/objects"
                                )),
                            },
                        },
                        "orphan": {
                            "my-repo.git": {
                                "HEAD": "ref: refs/heads/orphan\n",
                                "config": "[core]\n\tbare = false\n",
                                "delta": { "copy-baseline": "" },
                                "objects": alternates(path!("/root/my-repo/.git/objects")),
                            },
                        },
                        "relinked": {
                            "my-repo.git": {
                                "HEAD": "ref: refs/heads/feature\n",
                                "config": "[core]\n\tbare = false\n",
                                "delta": { "copy-baseline": "" },
                                "objects": alternates(path!("/root/my-repo/.git/objects")),
                            },
                        },
                        "abc": {
                            "my-repo.git": {
                                "HEAD": "ref: refs/heads/feature\n",
                                "config": "[core]\n\tbare = false\n",
                                "worktrees": {
                                    "linked": {
                                        "HEAD": "ref: refs/heads/linked\n",
                                        "commondir": "../..",
                                        "gitdir": path!("/root/my-repo-linked/my-repo/.git"),
                                    },
                                },
                                "delta": { "copy-baseline": "" },
                                "objects": { "info": { "alternates": source_objects.clone() } },
                            },
                        },
                    },
                    "worktrees": {
                        "aliased": {
                            "my-repo": {
                                ".git": format!(
                                    "gitdir: {}\n",
                                    path!("/root/my-repo/.delta/clones/aliased/my-repo.git")
                                ),
                            },
                        },
                        "submodule-source": {
                            "my-repo": {
                                ".git": format!(
                                    "gitdir: {}\n",
                                    path!("/root/my-repo/.delta/clones/submodule-source/my-repo.git")
                                ),
                            },
                        },
                        "nested": {
                            "my-repo": {
                                ".git": format!(
                                    "gitdir: {}\n",
                                    path!("/root/my-repo/.delta/clones/nested/my-repo.git")
                                ),
                            },
                        },
                        "managed": {
                            "my-repo": {
                                ".git": format!(
                                    "gitdir: {}\n",
                                    path!("/root/my-repo/.delta/clones/managed/my-repo.git")
                                ),
                                "file.txt": "managed",
                            },
                        },
                        "relinked": {
                            "my-repo": {
                                ".git": format!(
                                    "gitdir: {}\n",
                                    path!("/root/my-repo/.delta/clones/relinked/my-repo.git")
                                ),
                                "file.txt": "relinked",
                            },
                        },
                        "abc": {
                            "my-repo": {
                                ".git": format!(
                                    "gitdir: {}\n",
                                    path!("/root/my-repo/.delta/clones/abc/my-repo.git")
                                ),
                                "file.txt": "checkout",
                                "src": { "main.rs": "" },
                            },
                        },
                    },
                },
                "file.txt": "main",
            },
            "my-repo-linked": {
                "my-repo": {
                    ".git": format!(
                        "gitdir: {}\n",
                        path!("/root/my-repo/.delta/clones/abc/my-repo.git/worktrees/linked")
                    ),
                    "file.txt": "linked",
                },
            },
            "managed": {
                "zed.git": { "HEAD": "ref: refs/heads/main\n" },
            },
            "other": {
                ".git": { "HEAD": "ref: refs/heads/main\n" },
            },
            "super": {
                ".git": {
                    "HEAD": "ref: refs/heads/main\n",
                    "modules": { "sub": { "HEAD": "ref: refs/heads/main\n" } },
                },
            },
            "independent-project.git": {
                "HEAD": "ref: refs/heads/main\n",
                "config": "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = https://example.com/independent-project.git\n",
                "objects": { "info": { "alternates": source_objects } },
            },
            "independent-project": {
                ".git": format!("gitdir: {}\n", path!("/root/independent-project.git")),
                "file.txt": "independent",
            },
            "symlinked": {
                ".git": {
                    "HEAD": "ref: refs/heads/main\n",
                    "objects": {},
                },
            },
            "storage": {
                "clones": {
                    "abc": {
                        "symlinked.git": {
                            "HEAD": "ref: refs/heads/feature\n",
                            "delta": { "copy-baseline": "" },
                            "objects": alternates(path!("/root/symlinked/.git/objects")),
                        },
                    },
                },
                "worktrees": {
                    "abc": {
                        "symlinked": {
                            ".git": format!(
                                "gitdir: {}\n",
                                path!("/root/symlinked/.delta/clones/abc/symlinked.git")
                            ),
                            "file.txt": "symlinked",
                        },
                    },
                },
            },
        }),
    )
    .await;
    fs.insert_symlink(
        path!("/root/symlinked/.delta"),
        PathBuf::from(path!("/root/storage")),
    )
    .await;
    fs.insert_symlink(path!("/root/alias"), PathBuf::from(path!("/root/my-repo")))
        .await;

    let project_main = Project::test(fs.clone(), [path!("/root/my-repo").as_ref()], cx).await;
    let project_checkout = Project::test(
        fs.clone(),
        [path!("/root/my-repo/.delta/worktrees/abc/my-repo").as_ref()],
        cx,
    )
    .await;
    let subfolder_path = Path::new(path!("/root/my-repo/.delta/worktrees/abc/my-repo/src"));
    let project_subfolder = Project::test(fs.clone(), [subfolder_path], cx).await;
    let project_linked = Project::test(
        fs.clone(),
        [path!("/root/my-repo-linked/my-repo").as_ref()],
        cx,
    )
    .await;
    let project_aliased = Project::test(
        fs.clone(),
        [path!("/root/my-repo/.delta/worktrees/aliased/my-repo").as_ref()],
        cx,
    )
    .await;
    let project_submodule_source = Project::test(
        fs.clone(),
        [path!("/root/my-repo/.delta/worktrees/submodule-source/my-repo").as_ref()],
        cx,
    )
    .await;
    let project_nested = Project::test(
        fs.clone(),
        [path!("/root/my-repo/.delta/worktrees/nested/my-repo").as_ref()],
        cx,
    )
    .await;
    let project_managed = Project::test(
        fs.clone(),
        [path!("/root/my-repo/.delta/worktrees/managed/my-repo").as_ref()],
        cx,
    )
    .await;
    let project_relinked = Project::test(
        fs.clone(),
        [path!("/root/my-repo/.delta/worktrees/relinked/my-repo").as_ref()],
        cx,
    )
    .await;
    let project_independent = Project::test(
        fs.clone(),
        [path!("/root/independent-project").as_ref()],
        cx,
    )
    .await;
    let project_symlinked = Project::test(
        fs.clone(),
        [path!("/root/storage/worktrees/abc/symlinked").as_ref()],
        cx,
    )
    .await;

    let projects = [
        &project_main,
        &project_checkout,
        &project_subfolder,
        &project_aliased,
        &project_submodule_source,
        &project_nested,
        &project_linked,
        &project_managed,
        &project_relinked,
        &project_independent,
        &project_symlinked,
    ];
    for project in projects {
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
    }
    cx.run_until_parked();

    let mut discovered_group_paths = Vec::new();
    let mut live_group_paths = Vec::new();
    for project in projects {
        let (folder_paths, main_paths) = project_worktree_paths(project, cx);
        for (folder_path, main_path) in folder_paths.into_iter().zip(main_paths) {
            let has_dot_git = fs
                .metadata(&folder_path.join(".git"))
                .await
                .unwrap()
                .is_some();
            discovered_group_paths.push(
                project::git_store::discover_root_repository_group_path(&folder_path, fs.as_ref())
                    .await,
            );
            live_group_paths.push(has_dot_git.then_some(main_path));
        }
    }
    assert_eq!(discovered_group_paths, live_group_paths);

    assert_eq!(
        project_worktree_paths(&project_main, cx),
        (
            vec![PathBuf::from(path!("/root/my-repo"))],
            vec![PathBuf::from(path!("/root/my-repo"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_checkout, cx),
        (
            vec![PathBuf::from(path!(
                "/root/my-repo/.delta/worktrees/abc/my-repo"
            ))],
            vec![PathBuf::from(path!("/root/my-repo"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_subfolder, cx),
        (
            vec![subfolder_path.to_path_buf()],
            vec![PathBuf::from(path!("/root/my-repo"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_linked, cx),
        (
            vec![PathBuf::from(path!("/root/my-repo-linked/my-repo"))],
            vec![PathBuf::from(path!("/root/my-repo"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_managed, cx).1,
        vec![PathBuf::from(path!("/root/managed/zed.git"))]
    );
    assert_eq!(
        project_worktree_paths(&project_relinked, cx),
        (
            vec![PathBuf::from(path!(
                "/root/my-repo/.delta/worktrees/relinked/my-repo"
            ))],
            vec![PathBuf::from(path!("/root/my-repo"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_independent, cx),
        (
            vec![PathBuf::from(path!("/root/independent-project"))],
            vec![PathBuf::from(path!("/root/independent-project.git"))],
        )
    );
    assert_eq!(
        project_worktree_paths(&project_symlinked, cx).1,
        vec![PathBuf::from(path!("/root/symlinked"))]
    );

    assert_eq!(
        (
            project_worktree_paths(&project_aliased, cx).1,
            project_worktree_paths(&project_submodule_source, cx).1,
            project_worktree_paths(&project_nested, cx).1,
        ),
        (
            vec![PathBuf::from(path!("/root/my-repo"))],
            vec![PathBuf::from(path!(
                "/root/my-repo/.delta/clones/submodule-source/my-repo.git"
            ))],
            vec![PathBuf::from(path!(
                "/root/my-repo/.delta/clones/nested/my-repo.git"
            ))],
        )
    );

    fs.insert_file(
        path!("/root/my-repo/.delta/clones/orphan/my-repo.git/objects/info/alternates"),
        format!("{}\n", path!("/root/my-repo/.git/objects")).into_bytes(),
    )
    .await;
    cx.run_until_parked();
    let mut main_project_repository_paths = project_main.read_with(cx, |project, cx| {
        project
            .repositories(cx)
            .values()
            .map(|repository| repository.read(cx).work_directory_abs_path.to_path_buf())
            .collect::<Vec<_>>()
    });
    main_project_repository_paths.sort();
    assert_eq!(
        main_project_repository_paths,
        [
            path!("/root/my-repo"),
            path!("/root/my-repo/.delta/worktrees/abc/my-repo"),
            path!("/root/my-repo/.delta/worktrees/aliased/my-repo"),
            path!("/root/my-repo/.delta/worktrees/managed/my-repo"),
            path!("/root/my-repo/.delta/worktrees/nested/my-repo"),
            path!("/root/my-repo/.delta/worktrees/relinked/my-repo"),
            path!("/root/my-repo/.delta/worktrees/submodule-source/my-repo"),
        ]
        .map(PathBuf::from)
    );

    let clone_path = Path::new(path!("/root/my-repo/.delta/clones/abc/my-repo.git"));
    let mut main_paths_without_input = Vec::new();
    for (input_path, contents) in [
        (
            "objects/info/alternates",
            format!("{}\n", path!("/root/my-repo/.git/objects")),
        ),
        ("delta/copy-baseline", String::new()),
    ] {
        let input_path = clone_path.join(input_path);
        fs.remove_file(&input_path, RemoveOptions::default())
            .await
            .unwrap();
        cx.run_until_parked();
        main_paths_without_input.push(project_worktree_paths(&project_checkout, cx).1);
        fs.insert_file(&input_path, contents.into_bytes()).await;
        cx.run_until_parked();
    }
    let objects_path = clone_path.join("objects");
    let info_path = objects_path.join("info");
    let old_info_path = objects_path.join("info.old");
    let next_info_path = objects_path.join("info.next");
    fs.insert_tree(
        &next_info_path,
        json!({ "alternates": format!("{}\n", path!("/root/other/.git/objects")) }),
    )
    .await;
    cx.run_until_parked();
    fs.pause_events();
    fs.rename(&info_path, &old_info_path, RenameOptions::default())
        .await
        .unwrap();
    fs.rename(&next_info_path, &info_path, RenameOptions::default())
        .await
        .unwrap();
    fs.clear_buffered_events();
    fs.emit_fs_event(info_path.clone(), Some(PathEventKind::Changed));
    fs.unpause_events_and_flush();
    cx.run_until_parked();
    let main_paths_after_rename = project_worktree_paths(&project_checkout, cx).1;
    fs.remove_dir(
        &info_path,
        RemoveOptions {
            recursive: true,
            ignore_if_not_exists: false,
        },
    )
    .await
    .unwrap();
    fs.rename(&old_info_path, &info_path, RenameOptions::default())
        .await
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        (
            main_paths_after_rename,
            project_worktree_paths(&project_checkout, cx).1
        ),
        (
            vec![PathBuf::from(path!("/root/other"))],
            vec![PathBuf::from(path!("/root/my-repo"))]
        )
    );
    assert_eq!(
        main_paths_without_input,
        vec![vec![clone_path.to_path_buf()]; 2]
    );

    fs.insert_tree(
        path!("/root/independent-project.git/delta"),
        json!({ "copy-baseline": "" }),
    )
    .await;
    cx.run_until_parked();
    assert_eq!(
        project_worktree_paths(&project_independent, cx).1,
        vec![PathBuf::from(path!("/root/my-repo"))]
    );

    let relinked_clone_path = Path::new(path!("/root/my-repo/.delta/clones/relinked/my-repo.git"));
    fs.remove_file(
        &relinked_clone_path.join("delta/copy-baseline"),
        RemoveOptions::default(),
    )
    .await
    .unwrap();
    cx.run_until_parked();
    let main_paths_without_marker = project_worktree_paths(&project_relinked, cx).1;
    fs.emit_fs_event(
        path!("/root/my-repo/.delta/worktrees/relinked/my-repo"),
        Some(PathEventKind::Rescan),
    );
    cx.run_until_parked();
    assert_eq!(
        (
            main_paths_without_marker,
            project_worktree_paths(&project_relinked, cx).1
        ),
        (
            vec![relinked_clone_path.to_path_buf()],
            vec![relinked_clone_path.to_path_buf()]
        )
    );
}

#[gpui::test]
async fn test_project_group_key_groups_nested_linked_worktree_under_main_repo(
    executor: gpui::BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "my-repo": {
                ".git": {},
                "file.txt": "content",
            },
        }),
    )
    .await;

    let linked_worktree_path = PathBuf::from(path!("/root/my-repo/.zed/worktrees/feature"));
    fs.add_linked_worktree_for_repo(
        Path::new(path!("/root/my-repo/.git")),
        false,
        git::repository::Worktree {
            path: linked_worktree_path.clone(),
            ref_name: Some("refs/heads/feature".into()),
            sha: "abc123".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    let project = Project::test(fs, [linked_worktree_path.as_path()], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    assert_eq!(
        project_group_key_paths(&project, cx),
        vec![PathBuf::from(path!("/root/my-repo"))]
    );
    assert_eq!(
        project_worktree_paths(&project, cx),
        (
            vec![PathBuf::from(path!("/root/my-repo/.zed/worktrees/feature"))],
            vec![PathBuf::from(path!("/root/my-repo"))],
        )
    );
}

#[gpui::test]
async fn test_repository_subfolder_git_status(
    executor: gpui::BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "my-repo": {
                ".git": {},
                "a.txt": "a",
                "sub-folder-1": {
                    "sub-folder-2": {
                        "c.txt": "cc",
                        "d": {
                            "e.txt": "eee"
                        }
                    },
                }
            },
        }),
    )
    .await;

    const C_TXT: &str = "sub-folder-1/sub-folder-2/c.txt";
    const E_TXT: &str = "sub-folder-1/sub-folder-2/d/e.txt";

    fs.set_status_for_repo(
        path!("/root/my-repo/.git").as_ref(),
        &[(E_TXT, FileStatus::Untracked)],
    );

    let project = Project::test(
        fs.clone(),
        [path!("/root/my-repo/sub-folder-1/sub-folder-2").as_ref()],
        cx,
    )
    .await;

    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    let worktree_paths = project.read_with(cx, |project, cx| project.worktree_paths(cx));
    assert_eq!(
        worktree_paths
            .main_worktree_path_list()
            .ordered_paths()
            .map(|path| path.as_path())
            .collect::<Vec<_>>(),
        vec![Path::new(path!("/root/my-repo/sub-folder-1/sub-folder-2"))]
    );

    // Ensure that the git status is loaded correctly
    repository.read_with(cx, |repository, _cx| {
        assert_eq!(
            repository.work_directory_abs_path,
            Path::new(path!("/root/my-repo")).into()
        );

        assert_eq!(repository.status_for_path(&repo_path(C_TXT)), None);
        assert_eq!(
            repository
                .status_for_path(&repo_path(E_TXT))
                .unwrap()
                .status,
            FileStatus::Untracked
        );
    });

    fs.set_status_for_repo(path!("/root/my-repo/.git").as_ref(), &[]);
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    repository.read_with(cx, |repository, _cx| {
        assert_eq!(repository.status_for_path(&repo_path(C_TXT)), None);
        assert_eq!(repository.status_for_path(&repo_path(E_TXT)), None);
    });
}

// TODO: this test is flaky (especially on Windows but at least sometimes on all platforms).
#[cfg(any())]
#[gpui::test]
async fn test_conflicted_cherry_pick(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let root = TempTree::new(json!({
        "project": {
            "a.txt": "a",
        },
    }));
    let root_path = root.path();

    let work_dir = &root_path.join("project");
    let repo = git_init(work_dir);
    git_add("a.txt", &repo);
    git_commit("init", &repo);

    let project = Project::test(RealFs::new(None, cx.executor()), [root_path], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    git_branch("other-branch", &repo);
    git_checkout("other-branch", &repo);
    std::fs::write(root_path.join("project/a.txt"), "A").unwrap();
    git_add("a.txt", &repo);
    git_commit("capitalize", &repo);
    let commit = git_rev_parse("HEAD", &repo);
    git_checkout("main", &repo);
    std::fs::write(root_path.join("project/a.txt"), "b").unwrap();
    git_add("a.txt", &repo);
    git_commit("improve letter", &repo);
    git_cherry_pick_expect_conflict(&commit, &repo);
    std::fs::read_to_string(root_path.join("project/.git/CHERRY_PICK_HEAD"))
        .expect("No CHERRY_PICK_HEAD");
    pretty_assertions::assert_eq!(
        git_status(&repo),
        collections::HashMap::from_iter([("a.txt".to_owned(), GIT_STATUS_CONFLICTED.to_owned())])
    );
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();
    let conflicts = repository.update(cx, |repository, _| {
        repository
            .merge_conflicts
            .iter()
            .cloned()
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(conflicts, [RepoPath::from("a.txt")]);

    git_add("a.txt", &repo);
    // Attempt to manually simulate what `git cherry-pick --continue` would do.
    git_commit("whatevs", &repo);
    std::fs::remove_file(root.path().join("project/.git/CHERRY_PICK_HEAD"))
        .expect("Failed to remove CHERRY_PICK_HEAD");
    pretty_assertions::assert_eq!(git_status(&repo), collections::HashMap::default());
    tree.flush_fs_events(cx).await;
    let conflicts = repository.update(cx, |repository, _| {
        repository
            .merge_conflicts
            .iter()
            .cloned()
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(conflicts, []);
}

#[gpui::test]
async fn test_update_gitignore(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            ".git": {},
            ".gitignore": "*.txt\n",
            "a.xml": "<a></a>",
            "b.txt": "Some text"
        }),
    )
    .await;

    fs.set_head_and_index_for_repo(
        path!("/root/.git").as_ref(),
        &[
            (".gitignore", "*.txt\n".into()),
            ("a.xml", "<a></a>".into()),
        ],
    );

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    // One file is unmodified, the other is ignored.
    cx.read(|cx| {
        assert_entry_git_state(tree.read(cx), repository.read(cx), "a.xml", None, false);
        assert_entry_git_state(tree.read(cx), repository.read(cx), "b.txt", None, true);
    });

    // Change the gitignore, and stage the newly non-ignored file.
    fs.atomic_write(path!("/root/.gitignore").into(), "*.xml\n".into())
        .await
        .unwrap();
    fs.set_index_for_repo(
        Path::new(path!("/root/.git")),
        &[
            (".gitignore", "*.txt\n".into()),
            ("a.xml", "<a></a>".into()),
            ("b.txt", "Some text".into()),
        ],
    );

    cx.executor().run_until_parked();
    cx.read(|cx| {
        assert_entry_git_state(tree.read(cx), repository.read(cx), "a.xml", None, true);
        assert_entry_git_state(
            tree.read(cx),
            repository.read(cx),
            "b.txt",
            Some(StatusCode::Added),
            false,
        );
    });
}

// NOTE:
// This test always fails on Windows, because on Windows, unlike on Unix, you can't rename
// a directory which some program has already open.
// This is a limitation of the Windows.
// See: https://stackoverflow.com/questions/41365318/access-is-denied-when-renaming-folder
// See: https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information
#[gpui::test]
#[cfg_attr(target_os = "windows", ignore)]
async fn test_rename_work_directory(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    let root = TempTree::new(json!({
        "projects": {
            "project1": {
                "a": "",
                "b": "",
            }
        },

    }));
    let root_path = root.path();

    let repo = git_init(&root_path.join("projects/project1"));
    git_add("a", &repo);
    git_commit("init", &repo);
    std::fs::write(root_path.join("projects/project1/a"), "aa").unwrap();

    let project = Project::test(RealFs::new(None, cx.executor()), [root_path], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();
    let _buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(root_path.join("projects/project1/a"), cx)
        })
        .await
        .unwrap();
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    repository.read_with(cx, |repository, _| {
        assert_eq!(
            repository.work_directory_abs_path.as_ref(),
            root_path.join("projects/project1").as_path()
        );
        assert_eq!(
            repository
                .status_for_path(&repo_path("a"))
                .map(|entry| entry.status),
            Some(StatusCode::Modified.worktree()),
        );
        assert_eq!(
            repository
                .status_for_path(&repo_path("b"))
                .map(|entry| entry.status),
            Some(FileStatus::Untracked),
        );
    });

    std::fs::rename(
        root_path.join("projects/project1"),
        root_path.join("projects/project2"),
    )
    .unwrap();
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    repository.read_with(cx, |repository, _| {
        assert_eq!(
            repository.work_directory_abs_path.as_ref(),
            root_path.join("projects/project2").as_path()
        );
        assert_eq!(
            repository.status_for_path(&repo_path("a")).unwrap().status,
            StatusCode::Modified.worktree(),
        );
        assert_eq!(
            repository.status_for_path(&repo_path("b")).unwrap().status,
            FileStatus::Untracked,
        );
    });
}

// NOTE: This test always fails on Windows, because on Windows, unlike on Unix,
// you can't rename a directory which some program has already open. This is a
// limitation of the Windows. See:
// See: https://stackoverflow.com/questions/41365318/access-is-denied-when-renaming-folder
// See: https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information
#[gpui::test]
#[cfg_attr(target_os = "windows", ignore)]
async fn test_file_status(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();
    const IGNORE_RULE: &str = "**/target";

    let root = TempTree::new(json!({
        "project": {
            "a.txt": "a",
            "b.txt": "bb",
            "c": {
                "d": {
                    "e.txt": "eee"
                }
            },
            "f.txt": "ffff",
            "target": {
                "build_file": "???"
            },
            ".gitignore": IGNORE_RULE
        },

    }));
    let root_path = root.path();

    const A_TXT: &str = "a.txt";
    const B_TXT: &str = "b.txt";
    const E_TXT: &str = "c/d/e.txt";
    const F_TXT: &str = "f.txt";
    const DOTGITIGNORE: &str = ".gitignore";
    const BUILD_FILE: &str = "target/build_file";

    // Set up git repository before creating the worktree.
    let work_dir = root.path().join("project");
    let repo = git_init(work_dir.as_path());
    git_add(A_TXT, &repo);
    git_add(E_TXT, &repo);
    git_add(DOTGITIGNORE, &repo);
    git_commit("Initial commit", &repo);

    let project = Project::test(RealFs::new(None, cx.executor()), [root_path], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    // Check that the right git state is observed on startup
    repository.read_with(cx, |repository, _cx| {
        assert_eq!(
            repository.work_directory_abs_path.as_ref(),
            root_path.join("project").as_path()
        );

        assert_eq!(
            repository
                .status_for_path(&repo_path(B_TXT))
                .unwrap()
                .status,
            FileStatus::Untracked,
        );
        assert_eq!(
            repository
                .status_for_path(&repo_path(F_TXT))
                .unwrap()
                .status,
            FileStatus::Untracked,
        );
    });

    // Modify a file in the working copy.
    std::fs::write(work_dir.join(A_TXT), "aa").unwrap();
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    // The worktree detects that the file's git status has changed.
    repository.read_with(cx, |repository, _| {
        assert_eq!(
            repository
                .status_for_path(&repo_path(A_TXT))
                .unwrap()
                .status,
            StatusCode::Modified.worktree(),
        );
    });

    // Create a commit in the git repository.
    git_add(A_TXT, &repo);
    git_add(B_TXT, &repo);
    git_commit("Committing modified and added", &repo);
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    // The worktree detects that the files' git status have changed.
    repository.read_with(cx, |repository, _cx| {
        assert_eq!(
            repository
                .status_for_path(&repo_path(F_TXT))
                .unwrap()
                .status,
            FileStatus::Untracked,
        );
        assert_eq!(repository.status_for_path(&repo_path(B_TXT)), None);
        assert_eq!(repository.status_for_path(&repo_path(A_TXT)), None);
    });

    // Modify files in the working copy and perform git operations on other files.
    git_reset(0, &repo);
    git_remove_index(Path::new(B_TXT), &repo);
    git_stash(&repo);
    std::fs::write(work_dir.join(E_TXT), "eeee").unwrap();
    std::fs::write(work_dir.join(BUILD_FILE), "this should be ignored").unwrap();
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    // Check that more complex repo changes are tracked
    repository.read_with(cx, |repository, _cx| {
        assert_eq!(repository.status_for_path(&repo_path(A_TXT)), None);
        assert_eq!(
            repository
                .status_for_path(&repo_path(B_TXT))
                .unwrap()
                .status,
            FileStatus::Untracked,
        );
        assert_eq!(
            repository
                .status_for_path(&repo_path(E_TXT))
                .unwrap()
                .status,
            StatusCode::Modified.worktree(),
        );
    });

    std::fs::remove_file(work_dir.join(B_TXT)).unwrap();
    std::fs::remove_dir_all(work_dir.join("c")).unwrap();
    std::fs::write(
        work_dir.join(DOTGITIGNORE),
        [IGNORE_RULE, "f.txt"].join("\n"),
    )
    .unwrap();

    git_add(Path::new(DOTGITIGNORE), &repo);
    git_commit("Committing modified git ignore", &repo);

    tree.flush_fs_events(cx).await;
    cx.executor().run_until_parked();

    let mut renamed_dir_name = "first_directory/second_directory";
    const RENAMED_FILE: &str = "rf.txt";

    std::fs::create_dir_all(work_dir.join(renamed_dir_name)).unwrap();
    std::fs::write(
        work_dir.join(renamed_dir_name).join(RENAMED_FILE),
        "new-contents",
    )
    .unwrap();

    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    repository.read_with(cx, |repository, _cx| {
        assert_eq!(
            repository
                .status_for_path(&RepoPath::from_rel_path(
                    &rel_path(renamed_dir_name).join(rel_path(RENAMED_FILE))
                ))
                .unwrap()
                .status,
            FileStatus::Untracked,
        );
    });

    renamed_dir_name = "new_first_directory/second_directory";

    std::fs::rename(
        work_dir.join("first_directory"),
        work_dir.join("new_first_directory"),
    )
    .unwrap();

    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    repository.read_with(cx, |repository, _cx| {
        assert_eq!(
            repository
                .status_for_path(&RepoPath::from_rel_path(
                    &rel_path(renamed_dir_name).join(rel_path(RENAMED_FILE))
                ))
                .unwrap()
                .status,
            FileStatus::Untracked,
        );
    });
}

#[gpui::test]
async fn test_bare_dot_git_changed_event_refreshes_git_state(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/repo"),
        json!({
            ".git": {},
            "file.txt": "new contents",
        }),
    )
    .await;

    let dot_git = Path::new(path!("/repo/.git"));
    fs.set_head_for_repo(dot_git, &[("file.txt", "old contents".into())], "old-sha");
    fs.set_index_for_repo(dot_git, &[("file.txt", "old contents".into())]);

    let project = Project::test(fs.clone(), [path!("/repo").as_ref()], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    repository.read_with(cx, |repository, _| {
        assert_eq!(
            repository
                .head_commit
                .as_ref()
                .map(|commit| commit.sha.as_ref()),
            Some("old-sha")
        );
        assert_eq!(
            repository
                .status_for_path(&repo_path("file.txt"))
                .map(|entry| entry.status),
            Some(StatusCode::Modified.worktree())
        );
    });

    fs.with_git_state(dot_git, false, |state| {
        state
            .head_contents
            .insert(repo_path("file.txt"), "new contents".into());
        state
            .index_contents
            .insert(repo_path("file.txt"), "new contents".into());
        state.refs.insert("HEAD".into(), "new-sha".into());
    })
    .unwrap();
    fs.emit_fs_event(dot_git, Some(PathEventKind::Changed));

    cx.run_until_parked();
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    repository.read_with(cx, |repository, _| {
        assert_eq!(
            repository
                .head_commit
                .as_ref()
                .map(|commit| commit.sha.as_ref()),
            Some("new-sha")
        );
        assert_eq!(repository.status_for_path(&repo_path("file.txt")), None);
    });
}

#[gpui::test]
#[ignore]
async fn test_ignored_dirs_events(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    const IGNORE_RULE: &str = "**/target";

    let root = TempTree::new(json!({
        "project": {
            "src": {
                "main.rs": "fn main() {}"
            },
            "target": {
                "debug": {
                    "important_text.txt": "important text",
                },
            },
            ".gitignore": IGNORE_RULE
        },

    }));
    let root_path = root.path();

    // Set up git repository before creating the worktree.
    let work_dir = root.path().join("project");
    let repo = git_init(work_dir.as_path());
    git_add("src/main.rs", &repo);
    git_add(".gitignore", &repo);
    git_commit("Initial commit", &repo);

    let project = Project::test(RealFs::new(None, cx.executor()), [root_path], cx).await;
    let repository_updates = Arc::new(Mutex::new(Vec::new()));
    let project_events = Arc::new(Mutex::new(Vec::new()));
    project.update(cx, |project, cx| {
        let repo_events = repository_updates.clone();
        cx.subscribe(project.git_store(), move |_, _, e, _| {
            if let GitStoreEvent::RepositoryUpdated(_, e, _) = e {
                repo_events.lock().push(e.clone());
            }
        })
        .detach();
        let project_events = project_events.clone();
        cx.subscribe_self(move |_, e, _| {
            if let Event::WorktreeUpdatedEntries(_, updates) = e {
                project_events.lock().extend(
                    updates
                        .iter()
                        .map(|(path, _, change)| (path.as_unix_str().to_string(), *change))
                        .filter(|(path, _)| path != "fs-event-sentinel"),
                );
            }
        })
        .detach();
    });

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    tree.update(cx, |tree, cx| {
        tree.load_file(rel_path("project/target/debug/important_text.txt"), cx)
    })
    .await
    .unwrap();
    tree.update(cx, |tree, _| {
        assert_eq!(
            tree.entries(true, 0)
                .map(|entry| (entry.path.as_ref(), entry.is_ignored))
                .collect::<Vec<_>>(),
            vec![
                (rel_path(""), false),
                (rel_path("project/"), false),
                (rel_path("project/.gitignore"), false),
                (rel_path("project/src"), false),
                (rel_path("project/src/main.rs"), false),
                (rel_path("project/target"), true),
                (rel_path("project/target/debug"), true),
                (rel_path("project/target/debug/important_text.txt"), true),
            ]
        );
    });

    assert_eq!(
        repository_updates.lock().drain(..).collect::<Vec<_>>(),
        vec![RepositoryEvent::StatusesChanged,],
        "Initial worktree scan should produce a repo update event"
    );
    assert_eq!(
        project_events.lock().drain(..).collect::<Vec<_>>(),
        vec![
            ("project/target".to_string(), PathChange::Loaded),
            ("project/target/debug".to_string(), PathChange::Loaded),
            (
                "project/target/debug/important_text.txt".to_string(),
                PathChange::Loaded
            ),
        ],
        "Initial project changes should show that all not-ignored and all opened files are loaded"
    );

    let deps_dir = work_dir.join("target").join("debug").join("deps");
    std::fs::create_dir_all(&deps_dir).unwrap();
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();
    std::fs::write(deps_dir.join("aa.tmp"), "something tmp").unwrap();
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();
    std::fs::remove_dir_all(&deps_dir).unwrap();
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    tree.update(cx, |tree, _| {
        assert_eq!(
            tree.entries(true, 0)
                .map(|entry| (entry.path.as_ref(), entry.is_ignored))
                .collect::<Vec<_>>(),
            vec![
                (rel_path(""), false),
                (rel_path("project/"), false),
                (rel_path("project/.gitignore"), false),
                (rel_path("project/src"), false),
                (rel_path("project/src/main.rs"), false),
                (rel_path("project/target"), true),
                (rel_path("project/target/debug"), true),
                (rel_path("project/target/debug/important_text.txt"), true),
            ],
            "No stray temp files should be left after the flycheck changes"
        );
    });

    assert_eq!(
        repository_updates
            .lock()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        Vec::new(),
        "No further RepositoryUpdated events should happen, as only ignored dirs' contents was changed",
    );
    assert_eq!(
        project_events.lock().as_slice(),
        vec![
            ("project/target/debug/deps".to_string(), PathChange::Added),
            ("project/target/debug/deps".to_string(), PathChange::Removed),
        ],
        "Due to `debug` directory being tracked, it should get updates for entries inside it.
        No updates for more nested directories should happen as those are ignored",
    );
}

// todo(jk): turning this test off until we rework it in such a way so that it is not so susceptible
// to different timings/ordering of events.
#[ignore]
#[gpui::test]
async fn test_odd_events_for_ignored_dirs(
    executor: BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            ".git": {},
            ".gitignore": "**/target/",
            "src": {
                "main.rs": "fn main() {}",
            },
            "target": {
                "debug": {
                    "foo.txt": "foo",
                    "deps": {}
                }
            }
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/root/.git").as_ref(),
        &[
            (".gitignore", "**/target/".into()),
            ("src/main.rs", "fn main() {}".into()),
        ],
    );

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let repository_updates = Arc::new(Mutex::new(Vec::new()));
    let project_events = Arc::new(Mutex::new(Vec::new()));
    project.update(cx, |project, cx| {
        let repository_updates = repository_updates.clone();
        cx.subscribe(project.git_store(), move |_, _, e, _| {
            if let GitStoreEvent::RepositoryUpdated(_, e, _) = e {
                repository_updates.lock().push(e.clone());
            }
        })
        .detach();
        let project_events = project_events.clone();
        cx.subscribe_self(move |_, e, _| {
            if let Event::WorktreeUpdatedEntries(_, updates) = e {
                project_events.lock().extend(
                    updates
                        .iter()
                        .map(|(path, _, change)| (path.as_unix_str().to_string(), *change))
                        .filter(|(path, _)| path != "fs-event-sentinel"),
                );
            }
        })
        .detach();
    });

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.update(cx, |tree, cx| {
        tree.load_file(rel_path("target/debug/foo.txt"), cx)
    })
    .await
    .unwrap();
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();
    tree.update(cx, |tree, _| {
        assert_eq!(
            tree.entries(true, 0)
                .map(|entry| (entry.path.as_ref(), entry.is_ignored))
                .collect::<Vec<_>>(),
            vec![
                (rel_path(""), false),
                (rel_path(".gitignore"), false),
                (rel_path("src"), false),
                (rel_path("src/main.rs"), false),
                (rel_path("target"), true),
                (rel_path("target/debug"), true),
                (rel_path("target/debug/deps"), true),
                (rel_path("target/debug/foo.txt"), true),
            ]
        );
    });

    assert_eq!(
        repository_updates.lock().drain(..).collect::<Vec<_>>(),
        vec![
            RepositoryEvent::HeadChanged,
            RepositoryEvent::StatusesChanged,
            RepositoryEvent::StatusesChanged,
        ],
        "Initial worktree scan should produce a repo update event"
    );
    assert_eq!(
        project_events.lock().drain(..).collect::<Vec<_>>(),
        vec![
            ("target".to_string(), PathChange::Loaded),
            ("target/debug".to_string(), PathChange::Loaded),
            ("target/debug/deps".to_string(), PathChange::Loaded),
            ("target/debug/foo.txt".to_string(), PathChange::Loaded),
        ],
        "All non-ignored entries and all opened firs should be getting a project event",
    );

    // Emulate a flycheck spawn: it emits a `INODE_META_MOD`-flagged FS event on target/debug/deps, then creates and removes temp files inside.
    // This may happen multiple times during a single flycheck, but once is enough for testing.
    fs.emit_fs_event("/root/target/debug/deps", None);
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    assert_eq!(
        repository_updates
            .lock()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        Vec::new(),
        "No further RepositoryUpdated events should happen, as only ignored dirs received FS events",
    );
    assert_eq!(
        project_events.lock().as_slice(),
        Vec::new(),
        "No further project events should happen, as only ignored dirs received FS events",
    );
}

#[gpui::test]
async fn test_repos_in_invisible_worktrees(
    executor: BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "dir1": {
                ".git": {},
                "dep1": {
                    ".git": {},
                    "src": {
                        "a.txt": "",
                    },
                },
                "b.txt": "",
            },
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root/dir1/dep1").as_ref()], cx).await;
    let _visible_worktree =
        project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let repos = project.read_with(cx, |project, cx| {
        project
            .repositories(cx)
            .values()
            .map(|repo| repo.read(cx).work_directory_abs_path.clone())
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(repos, [Path::new(path!("/root/dir1/dep1")).into()]);

    let (_invisible_worktree, _) = project
        .update(cx, |project, cx| {
            project.worktree_store().update(cx, |worktree_store, cx| {
                worktree_store.find_or_create_worktree(path!("/root/dir1/b.txt"), false, cx)
            })
        })
        .await
        .expect("failed to create worktree");
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let repos = project.read_with(cx, |project, cx| {
        project
            .repositories(cx)
            .values()
            .map(|repo| repo.read(cx).work_directory_abs_path.clone())
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(repos, [Path::new(path!("/root/dir1/dep1")).into()]);
}

#[gpui::test(iterations = 10)]
async fn test_rescan_with_gitignore(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(Vec::new()));
            });
        });
    });
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            ".gitignore": "ancestor-ignored-file1\nancestor-ignored-file2\n",
            "tree": {
                ".git": {},
                ".gitignore": "ignored-dir\n",
                "tracked-dir": {
                    "tracked-file1": "",
                    "ancestor-ignored-file1": "",
                },
                "ignored-dir": {
                    "ignored-file1": ""
                }
            }
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/root/tree/.git").as_ref(),
        &[
            (".gitignore", "ignored-dir\n".into()),
            ("tracked-dir/tracked-file1", "".into()),
        ],
    );

    let project = Project::test(fs.clone(), [path!("/root/tree").as_ref()], cx).await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    tree.read_with(cx, |tree, _| {
        tree.as_local()
            .unwrap()
            .manually_refresh_entries_for_paths(vec![rel_path("ignored-dir").into()])
    })
    .recv()
    .await;

    cx.read(|cx| {
        assert_entry_git_state(
            tree.read(cx),
            repository.read(cx),
            "tracked-dir/tracked-file1",
            None,
            false,
        );
        assert_entry_git_state(
            tree.read(cx),
            repository.read(cx),
            "tracked-dir/ancestor-ignored-file1",
            None,
            false,
        );
        assert_entry_git_state(
            tree.read(cx),
            repository.read(cx),
            "ignored-dir/ignored-file1",
            None,
            true,
        );
    });

    fs.create_file(
        path!("/root/tree/tracked-dir/tracked-file2").as_ref(),
        Default::default(),
    )
    .await
    .unwrap();
    fs.set_index_for_repo(
        path!("/root/tree/.git").as_ref(),
        &[
            (".gitignore", "ignored-dir\n".into()),
            ("tracked-dir/tracked-file1", "".into()),
            ("tracked-dir/tracked-file2", "".into()),
        ],
    );
    fs.create_file(
        path!("/root/tree/tracked-dir/ancestor-ignored-file2").as_ref(),
        Default::default(),
    )
    .await
    .unwrap();
    fs.create_file(
        path!("/root/tree/ignored-dir/ignored-file2").as_ref(),
        Default::default(),
    )
    .await
    .unwrap();

    cx.executor().run_until_parked();
    cx.read(|cx| {
        assert_entry_git_state(
            tree.read(cx),
            repository.read(cx),
            "tracked-dir/tracked-file2",
            Some(StatusCode::Added),
            false,
        );
        assert_entry_git_state(
            tree.read(cx),
            repository.read(cx),
            "tracked-dir/ancestor-ignored-file2",
            None,
            false,
        );
        assert_entry_git_state(
            tree.read(cx),
            repository.read(cx),
            "ignored-dir/ignored-file2",
            None,
            true,
        );
        assert!(
            tree.read(cx)
                .entry_for_path(&rel_path(".git"))
                .unwrap()
                .is_ignored
        );
    });
}

#[gpui::test]
async fn test_git_worktrees_and_submodules(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({
            ".git": {
                "worktrees": {
                    "some-worktree": {
                        "commondir": "../..\n",
                        // For is_git_dir
                        "HEAD": "",
                        "config": ""
                    }
                },
                "modules": {
                    "subdir": {
                        "some-submodule": {
                            // For is_git_dir
                            "HEAD": "",
                            "config": "",
                        }
                    }
                }
            },
            "src": {
                "a.txt": "A",
            },
            "some-worktree": {
                ".git": "gitdir: ../.git/worktrees/some-worktree\n",
                "src": {
                    "b.txt": "B",
                }
            },
            "subdir": {
                "some-submodule": {
                    ".git": "gitdir: ../../.git/modules/subdir/some-submodule\n",
                    "c.txt": "C",
                }
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
    let scan_complete = project.update(cx, |project, cx| project.git_scans_complete(cx));
    scan_complete.await;

    let mut repositories = project.update(cx, |project, cx| {
        project
            .repositories(cx)
            .values()
            .map(|repo| repo.read(cx).work_directory_abs_path.clone())
            .collect::<Vec<_>>()
    });
    repositories.sort();
    pretty_assertions::assert_eq!(
        repositories,
        [
            Path::new(path!("/project")).into(),
            Path::new(path!("/project/some-worktree")).into(),
            Path::new(path!("/project/subdir/some-submodule")).into(),
        ]
    );

    // Generate a git-related event for the worktree and check that it's refreshed.
    fs.with_git_state(
        path!("/project/some-worktree/.git").as_ref(),
        true,
        |state| {
            state
                .head_contents
                .insert(repo_path("src/b.txt"), b"b".to_vec());
            state
                .index_contents
                .insert(repo_path("src/b.txt"), b"b".to_vec());
        },
    )
    .unwrap();
    cx.run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/project/some-worktree/src/b.txt"), cx)
        })
        .await
        .unwrap();
    let (worktree_repo, barrier) = project.update(cx, |project, cx| {
        let (repo, _) = project
            .git_store()
            .read(cx)
            .repository_and_path_for_buffer_id(buffer.read(cx).remote_id(), cx)
            .unwrap();
        pretty_assertions::assert_eq!(
            repo.read(cx).work_directory_abs_path,
            Path::new(path!("/project/some-worktree")).into(),
        );
        pretty_assertions::assert_eq!(
            repo.read(cx).main_worktree_abs_path(),
            Some(Path::new(path!("/project"))),
        );
        assert!(
            repo.read(cx).linked_worktree_path().is_some(),
            "linked worktree should be detected as a linked worktree"
        );
        let barrier = repo.update(cx, |repo, _| repo.barrier());
        (repo.clone(), barrier)
    });
    barrier.await.unwrap();
    worktree_repo.update(cx, |repo, _| {
        pretty_assertions::assert_eq!(
            repo.status_for_path(&repo_path("src/b.txt"))
                .unwrap()
                .status,
            StatusCode::Modified.worktree(),
        );
    });

    // The same for the submodule.
    fs.with_git_state(
        path!("/project/subdir/some-submodule/.git").as_ref(),
        true,
        |state| {
            state
                .head_contents
                .insert(repo_path("c.txt"), b"c".to_vec());
            state
                .index_contents
                .insert(repo_path("c.txt"), b"c".to_vec());
        },
    )
    .unwrap();
    cx.run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/project/subdir/some-submodule/c.txt"), cx)
        })
        .await
        .unwrap();
    let (submodule_repo, barrier) = project.update(cx, |project, cx| {
        let (repo, _) = project
            .git_store()
            .read(cx)
            .repository_and_path_for_buffer_id(buffer.read(cx).remote_id(), cx)
            .unwrap();
        pretty_assertions::assert_eq!(
            repo.read(cx).work_directory_abs_path,
            Path::new(path!("/project/subdir/some-submodule")).into(),
        );
        pretty_assertions::assert_eq!(
            repo.read(cx).main_worktree_abs_path(),
            Some(Path::new(path!("/project/subdir/some-submodule"))),
        );
        assert!(
            repo.read(cx).linked_worktree_path().is_none(),
            "submodule should not be detected as a linked worktree"
        );
        let barrier = repo.update(cx, |repo, _| repo.barrier());
        (repo.clone(), barrier)
    });
    barrier.await.unwrap();
    submodule_repo.update(cx, |repo, _| {
        pretty_assertions::assert_eq!(
            repo.status_for_path(&repo_path("c.txt")).unwrap().status,
            StatusCode::Modified.worktree(),
        );
    });
}

#[gpui::test]
async fn test_repository_deduplication(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "project": {
                ".git": {},
                "child1": {
                    "a.txt": "A",
                },
                "child2": {
                    "b.txt": "B",
                }
            }
        }),
    )
    .await;

    let project = Project::test(
        fs.clone(),
        [
            path!("/root/project/child1").as_ref(),
            path!("/root/project/child2").as_ref(),
        ],
        cx,
    )
    .await;

    let tree = project.read_with(cx, |project, cx| project.worktrees(cx).next().unwrap());
    tree.flush_fs_events(cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().run_until_parked();

    let repos = project.read_with(cx, |project, cx| {
        project
            .repositories(cx)
            .values()
            .map(|repo| repo.read(cx).work_directory_abs_path.clone())
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(repos, [Path::new(path!("/root/project")).into()]);
}

#[gpui::test]
async fn test_buffer_changed_file_path_updates_git_diff(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let file_1_committed = String::from(r#"file_1_committed"#);
    let file_1_staged = String::from(r#"file_1_staged"#);
    let file_2_committed = String::from(r#"file_2_committed"#);
    let file_2_staged = String::from(r#"file_2_staged"#);
    let buffer_contents = String::from(r#"buffer"#);

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".git": {},
           "src": {
               "file_1.rs": file_1_committed.clone(),
               "file_2.rs": file_2_committed.clone(),
           }
        }),
    )
    .await;

    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[
            ("src/file_1.rs", file_1_committed.clone()),
            ("src/file_2.rs", file_2_committed.clone()),
        ],
        "deadbeef",
    );
    fs.set_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[
            ("src/file_1.rs", file_1_staged.clone()),
            ("src/file_2.rs", file_2_staged.clone()),
        ],
    );

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/src/file_1.rs"), cx)
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..buffer.len(), buffer_contents.as_str())], None, cx);
    });

    let unstaged_diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    unstaged_diff.update(cx, |unstaged_diff, cx| {
        let base_text = unstaged_diff.base_text_string(cx).unwrap();
        assert_eq!(base_text, file_1_staged, "Should start with file_1 staged");
    });

    // Save the buffer as `file_2.rs`, which should trigger the
    // `BufferChangedFilePath` event.
    project
        .update(cx, |project, cx| {
            let worktree_id = project.worktrees(cx).next().unwrap().read(cx).id();
            let path = ProjectPath {
                worktree_id,
                path: rel_path("src/file_2.rs").into(),
            };
            project.save_buffer_as(buffer.clone(), path, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    // Verify that the diff bases have been updated to file_2's contents due to
    // the `BufferChangedFilePath` event being handled.
    unstaged_diff.update(cx, |unstaged_diff, cx| {
        let snapshot = buffer.read(cx).snapshot();
        let base_text = unstaged_diff.base_text_string(cx).unwrap();
        assert_eq!(
            base_text, file_2_staged,
            "Diff bases should be automatically updated to file_2 staged content"
        );

        let hunks: Vec<_> = unstaged_diff.snapshot(cx).hunks(&snapshot).collect();
        assert!(!hunks.is_empty(), "Should have diff hunks for file_2");
    });

    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    uncommitted_diff.update(cx, |uncommitted_diff, cx| {
        let base_text = uncommitted_diff.base_text_string(cx).unwrap();
        assert_eq!(
            base_text, file_2_committed,
            "Uncommitted diff should compare against file_2 committed content"
        );
    });
}

async fn search(
    project: &Entity<Project>,
    query: SearchQuery,
    cx: &mut gpui::TestAppContext,
) -> Result<HashMap<String, Vec<Range<usize>>>> {
    let search_rx = project.update(cx, |project, cx| project.search(query, cx));
    let mut results = HashMap::default();
    while let Ok(search_result) = search_rx.rx.recv().await {
        match search_result {
            SearchResult::Buffer { buffer, ranges } => {
                results.entry(buffer).or_insert(ranges);
            }
            SearchResult::LimitReached | SearchResult::WaitingForScan | SearchResult::Searching => {
            }
        }
    }
    Ok(results
        .into_iter()
        .map(|(buffer, ranges)| {
            buffer.update(cx, |buffer, cx| {
                let path = buffer
                    .file()
                    .unwrap()
                    .full_path(cx)
                    .to_string_lossy()
                    .to_string();
                let ranges = ranges
                    .into_iter()
                    .map(|range| range.to_offset(buffer))
                    .collect::<Vec<_>>();
                (path, ranges)
            })
        })
        .collect())
}

#[gpui::test]
async fn test_undo_encoding_change(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());

    // Create a file with ASCII content "Hi" - this will be detected as UTF-8
    // When reinterpreted as UTF-16LE, the bytes 0x48 0x69 become a single character
    let ascii_bytes: Vec<u8> = vec![0x48, 0x69];
    fs.insert_tree(path!("/dir"), json!({})).await;
    fs.insert_file(path!("/dir/test.txt"), ascii_bytes).await;

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    let buffer = project
        .update(cx, |p, cx| p.open_local_buffer(path!("/dir/test.txt"), cx))
        .await
        .unwrap();

    let (initial_encoding, initial_text, initial_dirty) = buffer.read_with(cx, |buffer, _| {
        (buffer.encoding(), buffer.text(), buffer.is_dirty())
    });
    assert_eq!(initial_encoding, encoding_rs::UTF_8);
    assert_eq!(initial_text, "Hi");
    assert!(!initial_dirty);

    let reload_receiver = buffer.update(cx, |buffer, cx| {
        buffer.reload_with_encoding(encoding_rs::UTF_16LE, cx)
    });
    cx.executor().run_until_parked();

    // Wait for reload to complete
    let _ = reload_receiver.await;

    // Verify the encoding changed, text is different, and still not dirty (we reloaded from disk)
    let (reloaded_encoding, reloaded_text, reloaded_dirty) = buffer.read_with(cx, |buffer, _| {
        (buffer.encoding(), buffer.text(), buffer.is_dirty())
    });
    assert_eq!(reloaded_encoding, encoding_rs::UTF_16LE);
    assert_eq!(reloaded_text, "楈");
    assert!(!reloaded_dirty);

    // Undo the reload
    buffer.update(cx, |buffer, cx| {
        buffer.undo(cx);
    });

    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.encoding(), encoding_rs::UTF_8);
        assert_eq!(buffer.text(), "Hi");
        assert!(!buffer.is_dirty());
    });

    buffer.update(cx, |buffer, cx| {
        buffer.redo(cx);
    });

    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.encoding(), encoding_rs::UTF_16LE);
        assert_ne!(buffer.text(), "Hi");
        assert!(!buffer.is_dirty());
    });

    let thai = "สวัสดีชาวโลกนี่คือข้อความทดสอบภาษาไทย";
    fs.insert_file(
        path!("/dir/test.txt"),
        thai.encode_utf16().flat_map(u16::to_le_bytes).collect(),
    )
    .await;
    cx.run_until_parked();
    assert_eq!(buffer.read_with(cx, |buffer, _| buffer.text()), thai);
    buffer
        .update(cx, |buffer, cx| {
            buffer.reload_with_encoding(encoding_rs::UTF_16LE, cx)
        })
        .await
        .unwrap();
    assert_eq!(buffer.read_with(cx, |buffer, _| buffer.text()), thai);
}

#[gpui::test]
async fn test_initial_scan_complete(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "a": {
                ".git": {},
                ".zed": {
                    "tasks.json": r#"[{"label": "task-a", "command": "echo a"}]"#
                },
                "src": { "main.rs": "" }
            },
            "b": {
                ".git": {},
                ".zed": {
                    "tasks.json": r#"[{"label": "task-b", "command": "echo b"}]"#
                },
                "src": { "lib.rs": "" }
            },
        }),
    )
    .await;

    let repos_created = Rc::new(RefCell::new(Vec::new()));
    let _observe = {
        let repos_created = repos_created.clone();
        cx.update(|cx| {
            cx.observe_new::<Repository>(move |repo, _, cx| {
                repos_created.borrow_mut().push(cx.entity().downgrade());
                let _ = repo;
            })
        })
    };

    let project = Project::test(
        fs.clone(),
        [path!("/root/a").as_ref(), path!("/root/b").as_ref()],
        cx,
    )
    .await;

    let scan_complete = project.read_with(cx, |project, cx| project.wait_for_initial_scan(cx));
    scan_complete.await;

    project.read_with(cx, |project, cx| {
        assert!(
            project.worktree_store().read(cx).initial_scan_completed(),
            "Expected initial scan to be completed after awaiting wait_for_initial_scan"
        );
    });

    let created_repos_len = repos_created.borrow().len();
    assert_eq!(
        created_repos_len, 2,
        "Expected 2 repositories to be created during scan, got {}",
        created_repos_len
    );

    project.read_with(cx, |project, cx| {
        let git_store = project.git_store().read(cx);
        assert_eq!(
            git_store.repositories().len(),
            2,
            "Expected 2 repositories in GitStore"
        );
    });
}

struct DiagnosticsPullServer {
    identifier: &'static str,
    inter_file_dependencies: bool,
    workspace_diagnostics: bool,
    initializer: Option<Box<dyn 'static + Send + Sync + Fn(&mut lsp::FakeLanguageServer)>>,
}

async fn diagnostics_pull_project(
    cx: &mut gpui::TestAppContext,
    files: serde_json::Value,
    server: DiagnosticsPullServer,
) -> (
    Entity<Project>,
    futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer>,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/dir"), files).await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                diagnostic_provider: Some(lsp::DiagnosticServerCapabilities::Options(
                    lsp::DiagnosticOptions {
                        identifier: Some(server.identifier.to_string()),
                        inter_file_dependencies: server.inter_file_dependencies,
                        workspace_diagnostics: server.workspace_diagnostics,
                        work_done_progress_options: Default::default(),
                    },
                )),
                ..lsp::ServerCapabilities::default()
            },
            initializer: server.initializer,
            ..FakeLspAdapter::default()
        },
    );
    (project, fake_servers)
}

#[ctor::ctor(unsafe)]
fn init_logger() {
    zlog::init_test();
}

pub fn init_test(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
}

fn json_lang() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "JSON".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["json".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        },
        None,
    ))
}

fn js_lang() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "JavaScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["js".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        },
        None,
    ))
}

fn python_lang(fs: Arc<FakeFs>) -> Arc<Language> {
    struct PythonMootToolchainLister(Arc<FakeFs>);
    #[async_trait]
    impl ToolchainLister for PythonMootToolchainLister {
        async fn list(
            &self,
            worktree_root: PathBuf,
            subroot_relative_path: Arc<RelPath>,
            _: Option<HashMap<String, String>>,
        ) -> ToolchainList {
            // This lister will always return a path .venv directories within ancestors
            let ancestors = subroot_relative_path.ancestors().collect::<Vec<_>>();
            let mut toolchains = vec![];
            for ancestor in ancestors {
                let venv_path = worktree_root.join(ancestor.as_std_path()).join(".venv");
                if self.0.is_dir(&venv_path).await {
                    toolchains.push(Toolchain {
                        name: SharedString::new_static("Python Venv"),
                        path: venv_path.to_string_lossy().into_owned().into(),
                        language_name: LanguageName(SharedString::new_static("Python")),
                        as_json: serde_json::Value::Null,
                    })
                }
            }
            ToolchainList {
                toolchains,
                ..Default::default()
            }
        }
        async fn resolve(
            &self,
            _: PathBuf,
            _: Option<HashMap<String, String>>,
        ) -> anyhow::Result<Toolchain> {
            Err(anyhow::anyhow!("Not implemented"))
        }
        fn meta(&self) -> ToolchainMetadata {
            ToolchainMetadata {
                term: SharedString::new_static("Virtual Environment"),
                manifest_name: ManifestName::from(SharedString::new_static("pyproject.toml")),
            }
        }
        fn activation_script(
            &self,
            _: &Toolchain,
            _: ShellKind,
            _: &gpui::App,
        ) -> futures::future::BoxFuture<'static, Vec<String>> {
            Box::pin(async { vec![] })
        }
    }
    Arc::new(
        Language::new(
            LanguageConfig {
                name: "Python".into(),
                matcher: (LanguageMatcher {
                    path_suffixes: vec!["py".into()],
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            },
            None, // We're not testing Python parsing with this language.
        )
        .with_manifest(Some(ManifestName::from(SharedString::new_static(
            "pyproject.toml",
        ))))
        .with_toolchain_lister(Some(Arc::new(PythonMootToolchainLister(fs)))),
    )
}

fn typescript_lang() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "TypeScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["ts".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        },
        Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
    ))
}

fn tsx_lang() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "tsx".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["tsx".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        },
        Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
    ))
}

fn get_all_tasks(
    project: &Entity<Project>,
    task_contexts: Arc<TaskContexts>,
    cx: &mut App,
) -> Task<Vec<(TaskSourceKind, ResolvedTask)>> {
    let new_tasks = project.update(cx, |project, cx| {
        project.task_store().update(cx, |task_store, cx| {
            task_store.task_inventory().unwrap().update(cx, |this, cx| {
                this.used_and_current_resolved_tasks(task_contexts, cx)
            })
        })
    });

    cx.background_spawn(async move {
        let (mut old, new) = new_tasks.await;
        old.extend(new);
        old
    })
}

#[track_caller]
fn assert_entry_git_state(
    tree: &Worktree,
    repository: &Repository,
    path: &str,
    index_status: Option<StatusCode>,
    is_ignored: bool,
) {
    assert_eq!(tree.abs_path(), repository.work_directory_abs_path);
    let entry = tree
        .entry_for_path(&rel_path(path))
        .unwrap_or_else(|| panic!("entry {path} not found"));
    let status = repository
        .status_for_path(&repo_path(path))
        .map(|entry| entry.status);
    let expected = index_status.map(|index_status| {
        TrackedStatus {
            index_status,
            worktree_status: StatusCode::Unmodified,
        }
        .into()
    });
    assert_eq!(
        status, expected,
        "expected {path} to have git status: {expected:?}"
    );
    assert_eq!(
        entry.is_ignored, is_ignored,
        "expected {path} to have is_ignored: {is_ignored}"
    );
}

#[cfg(any())]
const GIT_STATUS_CONFLICTED: &str = "UU";

fn git_cmd(work_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(work_dir)
        .env("GIT_CONFIG_GLOBAL", "")
        .env("GIT_CONFIG_SYSTEM", "")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@zed.dev")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@zed.dev");
    cmd
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_init(path: &Path) -> PathBuf {
    let output = git_cmd(path)
        .args(["init", "-b", "main"])
        .output()
        .expect("Failed to run git init");
    assert!(
        output.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    path.to_path_buf()
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_config(key: &str, value: &str, work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["config", key, value])
        .output()
        .expect("Failed to run git config");
    assert!(
        output.status.success(),
        "git config failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_mv(from: &str, to: &str, work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["mv", from, to])
        .output()
        .expect("Failed to run git mv");
    assert!(
        output.status.success(),
        "git mv failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_add<P: AsRef<Path>>(path: P, work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["add"])
        .arg(path.as_ref())
        .output()
        .expect("Failed to run git add");
    assert!(
        output.status.success(),
        "git add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_remove_index(path: &Path, work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["rm", "--cached"])
        .arg(path)
        .output()
        .expect("Failed to run git rm");
    assert!(
        output.status.success(),
        "git rm --cached failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_commit(msg: &str, work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["commit", "-m", msg])
        .output()
        .expect("Failed to run git commit");
    assert!(
        output.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_stash(work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["stash"])
        .output()
        .expect("Failed to run git stash");
    assert!(
        output.status.success(),
        "git stash failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_reset(offset: usize, work_dir: &Path) {
    let target = format!("HEAD~{}", offset + 1);
    let output = git_cmd(work_dir)
        .args(["reset", "--soft", &target])
        .output()
        .expect("Failed to run git reset");
    assert!(
        output.status.success(),
        "git reset failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_branch(name: &str, work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["branch", name])
        .output()
        .expect("Failed to run git branch");
    assert!(
        output.status.success(),
        "git branch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_checkout(name: &str, work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["checkout", name])
        .output()
        .expect("Failed to run git checkout");
    assert!(
        output.status.success(),
        "git checkout failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_output(args: &[&str], work_dir: &Path) -> String {
    let output = git_cmd(work_dir)
        .args(args)
        .output()
        .expect("Failed to run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_rev_parse(rev: &str, work_dir: &Path) -> String {
    let output = git_cmd(work_dir)
        .args(["rev-parse", rev])
        .output()
        .expect("Failed to run git rev-parse");
    assert!(
        output.status.success(),
        "git rev-parse failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[cfg(any())]
#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_cherry_pick_expect_conflict(commit: &str, work_dir: &Path) {
    let output = git_cmd(work_dir)
        .args(["cherry-pick", "--no-commit", commit])
        .output()
        .expect("Failed to run git cherry-pick");
    assert!(
        !output.status.success(),
        "git cherry-pick unexpectedly succeeded"
    );
}

#[cfg(any())]
#[allow(clippy::disallowed_methods)]
#[track_caller]
fn git_status(work_dir: &Path) -> collections::HashMap<String, String> {
    let output = git_cmd(work_dir)
        .args(["status", "--porcelain=v1"])
        .output()
        .expect("Failed to run git status");
    assert!(
        output.status.success(),
        "git status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let status = line[..2].to_string();
            let path = line[3..].to_string();
            (path, status)
        })
        .collect()
}

#[gpui::test]
async fn test_find_project_path_abs(
    background_executor: BackgroundExecutor,
    cx: &mut gpui::TestAppContext,
) {
    // find_project_path should work with absolute paths
    init_test(cx);

    let fs = FakeFs::new(background_executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "project1": {
                "file1.txt": "content1",
                "subdir": {
                    "file2.txt": "content2"
                }
            },
            "project2": {
                "file3.txt": "content3"
            }
        }),
    )
    .await;

    let project = Project::test(
        fs.clone(),
        [
            path!("/root/project1").as_ref(),
            path!("/root/project2").as_ref(),
        ],
        cx,
    )
    .await;

    // Make sure the worktrees are fully initialized
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    let (project1_abs_path, project1_id, project2_abs_path, project2_id) =
        project.read_with(cx, |project, cx| {
            let worktrees: Vec<_> = project.worktrees(cx).collect();
            let abs_path1 = worktrees[0].read(cx).abs_path().to_path_buf();
            let id1 = worktrees[0].read(cx).id();
            let abs_path2 = worktrees[1].read(cx).abs_path().to_path_buf();
            let id2 = worktrees[1].read(cx).id();
            (abs_path1, id1, abs_path2, id2)
        });

    project.update(cx, |project, cx| {
        let abs_path = project1_abs_path.join("file1.txt");
        let found_path = project.find_project_path(abs_path, cx).unwrap();
        assert_eq!(found_path.worktree_id, project1_id);
        assert_eq!(&*found_path.path, rel_path("file1.txt"));

        let abs_path = project1_abs_path.join("subdir").join("file2.txt");
        let found_path = project.find_project_path(abs_path, cx).unwrap();
        assert_eq!(found_path.worktree_id, project1_id);
        assert_eq!(&*found_path.path, rel_path("subdir/file2.txt"));

        let abs_path = project2_abs_path.join("file3.txt");
        let found_path = project.find_project_path(abs_path, cx).unwrap();
        assert_eq!(found_path.worktree_id, project2_id);
        assert_eq!(&*found_path.path, rel_path("file3.txt"));

        let abs_path = project1_abs_path.join("nonexistent.txt");
        let found_path = project.find_project_path(abs_path, cx);
        assert!(
            found_path.is_some(),
            "Should find project path for nonexistent file in worktree"
        );

        // Test with an absolute path outside any worktree
        let abs_path = Path::new("/some/other/path");
        let found_path = project.find_project_path(abs_path, cx);
        assert!(
            found_path.is_none(),
            "Should not find project path for path outside any worktree"
        );
    });
}

#[gpui::test]
async fn test_git_worktree_remove(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/root"),
        json!({
            "a": {
                ".git": {},
                "src": {
                    "main.rs": "fn main() {}",
                }
            },
            "b": {
                ".git": {},
                "src": {
                    "main.rs": "fn main() {}",
                },
                "script": {
                    "run.sh": "#!/bin/bash"
                }
            }
        }),
    )
    .await;

    let project = Project::test(
        fs.clone(),
        [
            path!("/root/a").as_ref(),
            path!("/root/b/script").as_ref(),
            path!("/root/b").as_ref(),
        ],
        cx,
    )
    .await;
    let scan_complete = project.update(cx, |project, cx| project.git_scans_complete(cx));
    scan_complete.await;

    let worktrees = project.update(cx, |project, cx| project.worktrees(cx).collect::<Vec<_>>());
    assert_eq!(worktrees.len(), 3);

    let worktree_id_by_abs_path = worktrees
        .into_iter()
        .map(|worktree| worktree.read_with(cx, |w, _| (w.abs_path(), w.id())))
        .collect::<HashMap<_, _>>();
    let worktree_id = worktree_id_by_abs_path
        .get(Path::new(path!("/root/b/script")))
        .unwrap();

    let repos = project.update(cx, |p, cx| p.git_store().read(cx).repositories().clone());
    assert_eq!(repos.len(), 2);

    project.update(cx, |project, cx| {
        project.remove_worktree(*worktree_id, cx);
    });
    cx.run_until_parked();

    let mut repo_paths = project
        .update(cx, |p, cx| p.git_store().read(cx).repositories().clone())
        .values()
        .map(|repo| repo.read_with(cx, |r, _| r.work_directory_abs_path.clone()))
        .collect::<Vec<_>>();
    repo_paths.sort();

    pretty_assertions::assert_eq!(
        repo_paths,
        [
            Path::new(path!("/root/a")).into(),
            Path::new(path!("/root/b")).into(),
        ]
    );

    let active_repo_path = project
        .read_with(cx, |p, cx| {
            p.active_repository(cx)
                .map(|r| r.read(cx).work_directory_abs_path.clone())
        })
        .unwrap();
    assert_eq!(active_repo_path.as_ref(), Path::new(path!("/root/a")));

    let worktree_id = worktree_id_by_abs_path
        .get(Path::new(path!("/root/a")))
        .unwrap();
    project.update(cx, |project, cx| {
        project.remove_worktree(*worktree_id, cx);
    });
    cx.run_until_parked();

    let active_repo_path = project
        .read_with(cx, |p, cx| {
            p.active_repository(cx)
                .map(|r| r.read(cx).work_directory_abs_path.clone())
        })
        .unwrap();
    assert_eq!(active_repo_path.as_ref(), Path::new(path!("/root/b")));

    let worktree_id = worktree_id_by_abs_path
        .get(Path::new(path!("/root/b")))
        .unwrap();
    project.update(cx, |project, cx| {
        project.remove_worktree(*worktree_id, cx);
    });
    cx.run_until_parked();

    let active_repo_path = project.read_with(cx, |p, cx| {
        p.active_repository(cx)
            .map(|r| r.read(cx).work_directory_abs_path.clone())
    });
    assert!(active_repo_path.is_none());
}

#[gpui::test]
async fn test_optimistic_hunks_in_staged_files(cx: &mut gpui::TestAppContext) {
    use DiffHunkSecondaryStatus::*;
    init_test(cx);

    let committed_contents = r#"
        one
        two
        three
    "#
    .unindent();
    let file_contents = r#"
        one
        TWO
        three
    "#
    .unindent();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/dir"),
        json!({
            ".git": {},
            "file.txt": file_contents.clone()
        }),
    )
    .await;

    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.clone())],
    );

    let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/dir/file.txt"), cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    // The hunk is initially unstaged.
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "two\n",
                "TWO\n",
                DiffHunkStatus::modified(HasSecondaryHunk),
            )],
        );
    });

    // Get the repository handle.
    let repo = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });

    // Stage the file.
    let stage_task = repo.update(cx, |repo, cx| {
        repo.stage_entries(vec![repo_path("file.txt")], cx)
    });

    // Run a few ticks to let the job start and mark hunks as pending,
    // but don't run_until_parked which would complete the entire operation.
    for _ in 0..10 {
        cx.executor().tick();
        let [hunk]: [_; 1] = uncommitted_diff
            .read_with(cx, |diff, cx| {
                diff.snapshot(cx).hunks(&snapshot).collect::<Vec<_>>()
            })
            .try_into()
            .unwrap();
        match hunk.secondary_status {
            HasSecondaryHunk => {}
            SecondaryHunkRemovalPending => break,
            NoSecondaryHunk => panic!("hunk was not optimistically staged"),
            _ => panic!("unexpected hunk state"),
        }
    }
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "two\n",
                "TWO\n",
                DiffHunkStatus::modified(SecondaryHunkRemovalPending),
            )],
        );
    });

    // Let the staging complete.
    stage_task.await.unwrap();
    cx.run_until_parked();

    // The hunk is now fully staged.
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[(
                1..2,
                "two\n",
                "TWO\n",
                DiffHunkStatus::modified(NoSecondaryHunk),
            )],
        );
    });

    // Simulate a commit by updating HEAD to match the current file contents.
    // The FakeGitRepository's commit method is a no-op, so we need to manually
    // update HEAD to simulate the commit completing.
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", file_contents.clone())],
        "newhead",
    );
    cx.run_until_parked();

    // After committing, there are no more hunks.
    uncommitted_diff.read_with(cx, |diff, cx| {
        assert_hunks(
            diff.snapshot(cx).hunks(&snapshot),
            &snapshot,
            &diff.base_text_string(cx).unwrap(),
            &[] as &[(Range<u32>, &str, &str, DiffHunkStatus)],
        );
    });
}

#[gpui::test]
async fn test_read_only_files_setting(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    // Configure read_only_files setting
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.read_only_files = Some(SplicingVec::from(vec![
                    "**/*.gen.rs".to_string(),
                    "**/generated/**".to_string(),
                ]));
            });
        });
    });

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "src": {
                "main.rs": "fn main() {}",
                "types.gen.rs": "// Generated file",
            },
            "generated": {
                "schema.rs": "// Auto-generated schema",
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

    // Open a regular file - should be read-write
    let regular_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/src/main.rs"), cx)
        })
        .await
        .unwrap();

    regular_buffer.read_with(cx, |buffer, _| {
        assert!(!buffer.read_only(), "Regular file should not be read-only");
    });

    // Open a file matching *.gen.rs pattern - should be read-only
    let gen_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/src/types.gen.rs"), cx)
        })
        .await
        .unwrap();

    gen_buffer.read_with(cx, |buffer, _| {
        assert!(
            buffer.read_only(),
            "File matching *.gen.rs pattern should be read-only"
        );
    });

    // Open a file in generated directory - should be read-only
    let generated_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/generated/schema.rs"), cx)
        })
        .await
        .unwrap();

    generated_buffer.read_with(cx, |buffer, _| {
        assert!(
            buffer.read_only(),
            "File in generated directory should be read-only"
        );
    });
}

#[gpui::test]
async fn test_read_only_files_splice_project_settings(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.read_only_files = Some(SplicingVec::from(vec![
                    SplicingVec::REST.to_string(),
                    "**/*.lock".to_string(),
                ]));
            });
        });
    });

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            ".zed": {
                "settings.json": r#"{"read_only_files": ["**/generated/**", "..."]}"#,
            },
            "generated": {"schema.rs": ""},
            "src": {"main.rs": ""},
            "yarn.lock": "",
        }),
    )
    .await;
    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    cx.executor().run_until_parked();

    for (relative_path, expected_read_only) in [
        ("generated/schema.rs", true),
        ("src/main.rs", false),
        ("yarn.lock", true),
    ] {
        let full_path = Path::new(path!("/root")).join(relative_path);
        let result = project
            .update(cx, |project, cx| project.open_local_buffer(&full_path, cx))
            .await;
        match result {
            Ok(buffer) => assert_eq!(
                buffer.read_with(cx, |buffer, _| buffer.read_only()),
                expected_read_only,
                "{relative_path}"
            ),
            Err(error) => panic!("could not open {relative_path}: {error}"),
        }
    }
}

#[gpui::test]
async fn test_read_only_files_empty_setting(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    // Explicitly set read_only_files to empty (default behavior)
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.read_only_files = Some(SplicingVec::from(vec![]));
            });
        });
    });

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "src": {
                "main.rs": "fn main() {}",
            },
            "generated": {
                "schema.rs": "// Auto-generated schema",
            }
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

    // All files should be read-write when read_only_files is empty
    let main_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/src/main.rs"), cx)
        })
        .await
        .unwrap();

    main_buffer.read_with(cx, |buffer, _| {
        assert!(
            !buffer.read_only(),
            "Files should not be read-only when read_only_files is empty"
        );
    });

    let generated_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/generated/schema.rs"), cx)
        })
        .await
        .unwrap();

    generated_buffer.read_with(cx, |buffer, _| {
        assert!(
            !buffer.read_only(),
            "Generated files should not be read-only when read_only_files is empty"
        );
    });
}

#[gpui::test]
#[cfg(not(windows))]
async fn test_os_read_only_files_open_as_read_only(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let root = TempTree::new(json!({
        "project": {
            "test.txt": "hello",
        },
    }));
    let file_path = root.path().join("project/test.txt");
    let mut permissions = std::fs::metadata(&file_path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file_path, permissions).unwrap();

    let project = Project::test(RealFs::new(None, cx.executor()), [root.path()], cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(file_path.as_path(), cx)
        })
        .await
        .unwrap();

    buffer.read_with(cx, |buffer, _| {
        assert!(
            buffer.read_only(),
            "OS read-only files should open as read-only"
        );
    });
}

#[gpui::test]
async fn test_read_only_files_with_lock_files(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    // Configure to make lock files read-only
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.read_only_files = Some(SplicingVec::from(vec![
                    "**/*.lock".to_string(),
                    "**/package-lock.json".to_string(),
                ]));
            });
        });
    });

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "Cargo.lock": "# Lock file",
            "Cargo.toml": "[package]",
            "package-lock.json": "{}",
            "package.json": "{}",
        }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

    // Cargo.lock should be read-only
    let cargo_lock = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/Cargo.lock"), cx)
        })
        .await
        .unwrap();

    cargo_lock.read_with(cx, |buffer, _| {
        assert!(buffer.read_only(), "Cargo.lock should be read-only");
    });

    // Cargo.toml should be read-write
    let cargo_toml = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/Cargo.toml"), cx)
        })
        .await
        .unwrap();

    cargo_toml.read_with(cx, |buffer, _| {
        assert!(!buffer.read_only(), "Cargo.toml should not be read-only");
    });

    // package-lock.json should be read-only
    let package_lock = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/package-lock.json"), cx)
        })
        .await
        .unwrap();

    package_lock.read_with(cx, |buffer, _| {
        assert!(buffer.read_only(), "package-lock.json should be read-only");
    });

    // package.json should be read-write
    let package_json = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/package.json"), cx)
        })
        .await
        .unwrap();

    package_json.read_with(cx, |buffer, _| {
        assert!(!buffer.read_only(), "package.json should not be read-only");
    });
}

mod disable_ai_settings_tests {
    use gpui::TestAppContext;
    use project::*;
    use settings::{Settings, SettingsStore};

    #[gpui::test]
    async fn test_disable_ai_settings_security(cx: &mut TestAppContext) {
        cx.update(|cx| {
            settings::init(cx);

            // Test 1: Default is false (AI enabled)
            assert!(
                !DisableAiSettings::get_global(cx).disable_ai,
                "Default should allow AI"
            );
        });

        let disable_true = serde_json::json!({
            "disable_ai": true
        })
        .to_string();
        let disable_false = serde_json::json!({
            "disable_ai": false
        })
        .to_string();

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&disable_false, cx).unwrap();
            store.set_global_settings(&disable_true, cx).unwrap();
        });
        cx.update(|cx| {
            assert!(
                DisableAiSettings::get_global(cx).disable_ai,
                "Local false cannot override global true"
            );
        });

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_global_settings(&disable_false, cx).unwrap();
            store.set_user_settings(&disable_true, cx).unwrap();
        });

        cx.update(|cx| {
            assert!(
                DisableAiSettings::get_global(cx).disable_ai,
                "Local false cannot override global true"
            );
        });
    }

    #[gpui::test]
    async fn test_disable_ai_project_level_settings(cx: &mut TestAppContext) {
        use settings::{LocalSettingsKind, LocalSettingsPath, SettingsLocation, SettingsStore};
        use worktree::WorktreeId;

        cx.update(|cx| {
            settings::init(cx);

            // Default should allow AI
            assert!(
                !DisableAiSettings::get_global(cx).disable_ai,
                "Default should allow AI"
            );
        });

        let worktree_id = WorktreeId::from_usize(1);
        let rel_path = |path: &str| -> std::sync::Arc<util::rel_path::RelPath> {
            std::sync::Arc::from(util::rel_path::RelPath::from_unix_str(path).unwrap())
        };
        let project_path = rel_path("project");
        let settings_location = SettingsLocation {
            worktree_id,
            path: project_path.as_ref(),
        };

        // Test: Project-level disable_ai=true should disable AI for files in that project
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_local_settings(
                    worktree_id,
                    LocalSettingsPath::InWorktree(project_path.clone()),
                    LocalSettingsKind::Settings,
                    Some(r#"{ "disable_ai": true }"#),
                    cx,
                )
                .unwrap();
        });

        cx.update(|cx| {
            let settings = DisableAiSettings::get(Some(settings_location), cx);
            assert!(
                settings.disable_ai,
                "Project-level disable_ai=true should disable AI for files in that project"
            );
            // Global should now also be true since project-level disable_ai is merged into global
            assert!(
                DisableAiSettings::get_global(cx).disable_ai,
                "Global setting should be affected by project-level disable_ai=true"
            );
        });

        // Test: Setting project-level to false should allow AI for that project
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_local_settings(
                    worktree_id,
                    LocalSettingsPath::InWorktree(project_path.clone()),
                    LocalSettingsKind::Settings,
                    Some(r#"{ "disable_ai": false }"#),
                    cx,
                )
                .unwrap();
        });

        cx.update(|cx| {
            let settings = DisableAiSettings::get(Some(settings_location), cx);
            assert!(
                !settings.disable_ai,
                "Project-level disable_ai=false should allow AI"
            );
            // Global should also be false now
            assert!(
                !DisableAiSettings::get_global(cx).disable_ai,
                "Global setting should be false when project-level is false"
            );
        });

        // Test: User-level true + project-level false = AI disabled (saturation)
        let disable_true = serde_json::json!({ "disable_ai": true }).to_string();
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&disable_true, cx).unwrap();
            store
                .set_local_settings(
                    worktree_id,
                    LocalSettingsPath::InWorktree(project_path.clone()),
                    LocalSettingsKind::Settings,
                    Some(r#"{ "disable_ai": false }"#),
                    cx,
                )
                .unwrap();
        });

        cx.update(|cx| {
            let settings = DisableAiSettings::get(Some(settings_location), cx);
            assert!(
                settings.disable_ai,
                "Project-level false cannot override user-level true (SaturatingBool)"
            );
        });
    }
}

#[gpui::test]
async fn test_worktree_released_when_creation_caller_is_cancelled(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), serde_json::json!({ "a.rs": "" }))
        .await;
    fs.insert_tree(path!("/other"), serde_json::json!({ "b.rs": "" }))
        .await;
    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    cx.run_until_parked();

    // Drop the returned task immediately, as a cancelled caller would; creation
    // still completes through the clone held by `loading_worktrees`.
    let task = project.update(cx, |project, cx| {
        project.find_or_create_worktree(path!("/other"), true, cx)
    });
    drop(task);
    cx.run_until_parked();

    let created = project.read_with(cx, |project, cx| {
        project
            .worktrees(cx)
            .find(|worktree| worktree.read(cx).abs_path().ends_with("other"))
            .map(|worktree| (worktree.read(cx).id(), worktree.downgrade()))
    });

    let Some((worktree_id, weak_worktree)) = created else {
        panic!("worktree creation should complete even when the caller is cancelled");
    };

    project.update(cx, |project, cx| project.remove_worktree(worktree_id, cx));
    cx.run_until_parked();

    assert!(
        weak_worktree.upgrade().is_none(),
        "removed worktree should be released even when its creation task's caller was cancelled"
    );
}

#[gpui::test]
async fn test_initial_scan_completes_when_creation_caller_is_cancelled(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), serde_json::json!({ "a.rs": "" }))
        .await;
    fs.insert_tree(path!("/other"), serde_json::json!({ "b.rs": "" }))
        .await;
    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    cx.run_until_parked();

    let task = project.update(cx, |project, cx| {
        project.find_or_create_worktree(path!("/other"), true, cx)
    });
    drop(task);
    cx.run_until_parked();

    let (initial_scan_completed, loading_worktrees) = project.read_with(cx, |project, cx| {
        let worktree_store = project.worktree_store().read(cx);
        (
            worktree_store.initial_scan_completed(),
            worktree_store.diagnostics(cx).loading_worktrees,
        )
    });
    assert_eq!(
        loading_worktrees, 0,
        "no loading entry should remain after creation resolves"
    );
    assert!(
        initial_scan_completed,
        "initial scan should complete even when the creation task's caller was cancelled"
    );
}

/// Regression test for https://github.com/zed-industries/zed/issues/60424.
///
/// The committed text contains repeated `end\n\n` line runs, so the deletion
/// hunks have ambiguous placements. Before hunk placement was canonicalized,
/// the uncommitted diff (HEAD vs worktree) and the recomputed unstaged diff
/// (index vs worktree) could anchor the same logical deletion at different
/// rows after a partial stage. The mismatched hunk then rendered as staged
/// while git still had it unstaged, and unstaging it inserted a duplicate
/// copy of its contents into the index on every click.
#[gpui::test]
async fn test_staging_hunks_with_ambiguous_placement(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let committed_contents = concat!(
        "function is_empty(str)\n",
        "    assert(type(str) == string)\n",
        "    return str == nil or str == \"\"\n",
        "end\n",
        "\n",
        "function string:starts_with(str)\n",
        "    return self:sub(1, #str) == str\n",
        "end\n",
        "\n",
        "function string:ends_with(str)\n",
        "    return self:sub(-#str) == str\n",
        "end\n",
        "\n",
        "function table:append(other)\n",
        "    for _, val in ipairs(other) do table.insert(self, val) end\n",
        "end\n",
        "\n",
        "function table:contains(elem)\n",
        "    assert(type(self) == \"table\")\n",
        "\n",
        "    for _, val in ipairs(self) do\n",
        "        if val == elem then return true end\n",
        "    end\n",
        "    return false\n",
        "end\n",
        "\n",
        "function table:keys()\n",
        "    local keys = {}\n",
        "    for key, _ in pairs(self) do\n",
        "        table.insert(keys, key)\n",
        "    end\n",
        "    return keys\n",
        "end\n",
        "\n",
        "function has_class(el, class) return el.classes[0] == class end\n",
    )
    .to_string();
    let file_contents = concat!(
        "function table:append(other)\n",
        "    for _, val in ipairs(other) do table.insert(self, val) end\n",
        "end\n",
        "\n",
        "function table:keys()\n",
        "    local keys = {}\n",
        "    for key, _ in pairs(self) do\n",
        "        table.insert(keys, key)\n",
        "    end\n",
        "    return keys\n",
        "end\n",
        "\n",
        "function has_class(el, class) return el.classes:includes(class) end\n",
    )
    .to_string();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "test.txt": file_contents.clone()
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("test.txt", committed_contents.clone())],
    );

    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/test.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    fn hunk_states(
        uncommitted_diff: &Entity<BufferDiff>,
        snapshot: &language::BufferSnapshot,
        cx: &mut gpui::TestAppContext,
    ) -> Vec<(Range<Point>, DiffHunkSecondaryStatus)> {
        uncommitted_diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .hunks(&snapshot.text)
                .map(|hunk| (hunk.range.clone(), hunk.secondary_status))
                .collect()
        })
    }

    fn index_text(fs: &FakeFs) -> String {
        let bytes = fs
            .with_git_state(path!("/dir/.git").as_ref(), false, |state| {
                state
                    .index_contents
                    .get(&repo_path("test.txt"))
                    .cloned()
                    .expect("file is present in the index")
            })
            .unwrap();
        String::from_utf8(bytes).expect("test index contents are valid UTF-8")
    }

    use DiffHunkSecondaryStatus::*;
    let row = |start: u32, end: u32| Point::new(start, 0)..Point::new(end, 0);

    // Two deletions and one modification, all unstaged.
    assert_eq!(
        hunk_states(&uncommitted_diff, &snapshot, cx),
        vec![
            (row(0, 0), HasSecondaryHunk),
            (row(4, 4), HasSecondaryHunk),
            (row(12, 13), HasSecondaryHunk),
        ]
    );

    // Stage the first deletion (the three string functions).
    let hunks = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx).hunks(&snapshot.text).collect::<Vec<_>>()
    });
    project
        .update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(
                buffer.clone(),
                unstaged_diff,
                vec![hunks[0].buffer_range.clone()],
                cx,
            )
        })
        .detach();
    cx.run_until_parked();

    // Only the first hunk is staged; the other hunks must not be affected,
    // even though the unstaged diff was recomputed against a new index text
    // in which the remaining deletion has an ambiguous placement.
    assert_eq!(
        hunk_states(&uncommitted_diff, &snapshot, cx),
        vec![
            (row(0, 0), NoSecondaryHunk),
            (row(4, 4), HasSecondaryHunk),
            (row(12, 13), HasSecondaryHunk),
        ]
    );
    let table_contains_offset = committed_contents
        .find("function table:append")
        .expect("committed text contains table:append");
    let expected_index = &committed_contents[table_contains_offset..];
    assert_eq!(index_text(&fs), expected_index);

    // Unstaging the second deletion is a no-op, since it isn't staged. Before
    // the fix, each such request inserted another copy of the deleted content
    // into the index.
    for _ in 0..3 {
        let hunks = uncommitted_diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx).hunks(&snapshot.text).collect::<Vec<_>>()
        });
        project
            .update(cx, |project, cx| {
                project.unstage_uncommitted_hunks(
                    buffer.clone(),
                    uncommitted_diff.clone(),
                    vec![hunks[1].buffer_range.clone()],
                    cx,
                )
            })
            .detach();
        cx.run_until_parked();
    }
    assert_eq!(index_text(&fs), expected_index);
    assert_eq!(
        hunk_states(&uncommitted_diff, &snapshot, cx),
        vec![
            (row(0, 0), NoSecondaryHunk),
            (row(4, 4), HasSecondaryHunk),
            (row(12, 13), HasSecondaryHunk),
        ]
    );
}

fn expected_related_information(
    infos: &[lsp::DiagnosticRelatedInformation],
) -> Option<Arc<[language::RelatedInformation<Point>]>> {
    Some(
        infos
            .iter()
            .map(|info| language::RelatedInformation {
                location: language::RelatedLocation::InBuffer(
                    Point::new(
                        info.location.range.start.line,
                        info.location.range.start.character,
                    )
                        ..Point::new(
                            info.location.range.end.line,
                            info.location.range.end.character,
                        ),
                ),
                message: info.message.clone(),
            })
            .collect(),
    )
}

async fn code_action_project_with(
    adapter: FakeLspAdapter,
    cx: &mut gpui::TestAppContext,
) -> (
    Entity<Project>,
    Entity<Buffer>,
    project::lsp_store::OpenLspBufferHandle,
    lsp::FakeLanguageServer,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "aaa\nbbb\nccc\nddd\neee\nfff\nggg\nhhh\n",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = language_registry.register_fake_lsp("TypeScript", adapter);

    let (buffer, handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_language_servers.next().await.unwrap();
    cx.executor().run_until_parked();

    (project, buffer, handle, fake_server)
}

async fn code_action_project(
    server_names: &[&'static str],
    cx: &mut gpui::TestAppContext,
) -> (
    Entity<Project>,
    Entity<Buffer>,
    project::lsp_store::OpenLspBufferHandle,
    Vec<lsp::FakeLanguageServer>,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/dir"),
        json!({
            "a.ts": "abcd",
            "b.ts": "efgh",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;

    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(typescript_lang());
    let mut fake_language_servers = server_names
        .iter()
        .map(|name| {
            language_registry.register_fake_lsp(
                "TypeScript",
                FakeLspAdapter {
                    name,
                    capabilities: lsp::ServerCapabilities {
                        code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                        ..lsp::ServerCapabilities::default()
                    },
                    ..FakeLspAdapter::default()
                },
            )
        })
        .collect::<Vec<_>>();

    let (buffer, handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/dir/a.ts"), cx)
        })
        .await
        .unwrap();

    let mut fake_servers = Vec::with_capacity(server_names.len());
    for fake_language_servers in &mut fake_language_servers {
        fake_servers.push(fake_language_servers.next().await.unwrap());
    }
    cx.executor().run_until_parked();

    (project, buffer, handle, fake_servers)
}

fn alternates(object_dir: &str) -> serde_json::Value {
    json!({ "info": { "alternates": format!("{object_dir}\n") } })
}

fn completion_edit_texts(
    responses: Vec<CompletionResponse>,
    buffer: &Entity<Buffer>,
    cx: &TestAppContext,
) -> Vec<(String, Option<String>)> {
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let text_for_range = |range: Range<Anchor>| snapshot.text_for_range(range).collect::<String>();
    responses
        .into_iter()
        .flat_map(|response| response.completions)
        .map(|completion| {
            let insert_range = match completion.source {
                CompletionSource::Lsp { insert_range, .. } => insert_range,
                _ => None,
            };
            (
                text_for_range(completion.replace_range),
                insert_range.map(text_for_range),
            )
        })
        .collect()
}

fn lsp_edit(start: (u32, u32), end: (u32, u32), new_text: &str) -> lsp::TextEdit {
    lsp::TextEdit {
        range: lsp::Range::new(
            lsp::Position::new(start.0, start.1),
            lsp::Position::new(end.0, end.1),
        ),
        new_text: String::from(new_text),
    }
}

/// The unstaged diff's index text buffer has no language, so it resolves a per-language whitespace
/// setting from the file's own language. Unstaging a staged hunk from a diff view that follows
/// settings must restore HEAD's text in the index, never drop the file from the index.
#[gpui::test]
async fn test_unstage_with_language_scoped_whitespace_setting_keeps_index_entry(
    cx: &mut gpui::TestAppContext,
) {
    use buffer_diff::{DiffHunkSelection, WhitespaceDiffFilter};
    init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"languages": {"JSON": {"whitespace_diff_mode": "ignore_whitespace"}}}"#,
                    cx,
                )
                .unwrap();
        });
    });
    let head = "{\n\"a\": 1,\n\"b\": 2\n}\n";
    let index = "{\n\"a\": 9,\n\"b\": 2\n}\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree("/dir", json!({".git": {}, "data.json": index}))
        .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("data.json", head.to_string())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("data.json", index.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    project.read_with(cx, |project, _| project.languages().add(json_lang()));
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/data.json", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::FollowSettings,
            cx,
        );
    });
    cx.run_until_parked();

    let filter = WhitespaceDiffFilter::FollowSettings;
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
    let (modes, hunks) = uncommitted_diff.read_with(cx, |diff, cx| {
        let diff_snapshot = diff.snapshot(cx);
        let modes = (
            diff_snapshot.whitespace_diff_mode(),
            diff_snapshot
                .secondary_diff()
                .map(|secondary| secondary.whitespace_diff_mode()),
        );
        let hunks = diff_snapshot
            .view(filter)
            .hunks(&snapshot)
            .collect::<Vec<_>>();
        (modes, hunks)
    });
    let index_before = fs
        .with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            state
                .index_contents
                .get(&repo_path("data.json"))
                .map(|content| String::from_utf8_lossy(content).into_owned())
        })
        .unwrap();
    assert_eq!(modes.0, buffer_diff::WhitespaceDiffMode::IgnoreWhitespace);
    assert_eq!(
        modes.1,
        Some(modes.0),
        "the unstaged diff must resolve the same whitespace mode as the uncommitted diff"
    );
    assert!(index_before.is_some_and(|index| index.contains("\"a\": 9")));
    let selections = hunks
        .iter()
        .map(|hunk| DiffHunkSelection {
            buffer_range: hunk.buffer_range.clone(),
            diff_base_byte_range: hunk.diff_base_byte_range.clone(),
            whitespace_diff_filter: filter,
        })
        .collect::<Vec<_>>();
    project
        .update(cx, |project, cx| {
            project.unstage_uncommitted_hunk_selections(
                buffer.clone(),
                uncommitted_diff.clone(),
                selections,
                cx,
            )
        })
        .detach();
    cx.run_until_parked();
    let index_after = fs
        .with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            state
                .index_contents
                .get(&repo_path("data.json"))
                .map(|content| String::from_utf8_lossy(content).into_owned())
        })
        .unwrap();
    assert_eq!(
        index_after.as_deref(),
        Some(head),
        "unstaging must restore HEAD's text, not remove data.json from the index"
    );
}

fn index_text_of(fs: &FakeFs, path: &str) -> Option<String> {
    fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
        state
            .index_contents
            .get(&repo_path(path))
            .map(|content| String::from_utf8_lossy(content).into_owned())
    })
    .unwrap()
}

fn hunk_selections_for(
    diff: &Entity<buffer_diff::BufferDiff>,
    buffer: &Entity<Buffer>,
    filter: buffer_diff::WhitespaceDiffFilter,
    cx: &mut gpui::TestAppContext,
) -> (
    Vec<buffer_diff::DiffHunkSecondaryStatus>,
    Vec<buffer_diff::DiffHunkSelection>,
) {
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
    diff.read_with(cx, |diff, cx| {
        let hunks = diff
            .snapshot(cx)
            .view(filter)
            .hunks(&snapshot)
            .collect::<Vec<_>>();
        (
            hunks.iter().map(|hunk| hunk.secondary_status).collect(),
            hunks
                .iter()
                .map(|hunk| buffer_diff::DiffHunkSelection {
                    buffer_range: hunk.buffer_range.clone(),
                    diff_base_byte_range: hunk.diff_base_byte_range.clone(),
                    whitespace_diff_filter: filter,
                })
                .collect(),
        )
    })
}

/// Production stage path, end to end: staging from a view that just picked ignore-whitespace,
/// before the override recalculation lands, must report that it did nothing and not write the
/// trailing whitespace the view hides into the index.
#[gpui::test]
async fn test_stage_before_override_reaches_unstaged_diff_keeps_index(
    cx: &mut gpui::TestAppContext,
) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let head = "foo(1);\nbar();\n";
    let index = "foo(2);\nbar();\n";
    let worktree = "foo(2);  \nbar();\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree("/dir", json!({".git": {}, "a.txt": worktree}))
        .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("a.txt", head.to_string())],
        "deadbeef",
    );
    fs.set_index_for_repo(path!("/dir/.git").as_ref(), &[("a.txt", index.to_string())]);
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/a.txt", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let unstaged_diff = uncommitted_diff
        .read_with(cx, |diff, _| diff.secondary_diff())
        .unwrap();
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    let (window_statuses, selections) = hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
    let window_result = project
        .update(cx, |project, cx| {
            project.stage_hunk_selections(buffer.clone(), unstaged_diff.clone(), selections, cx)
        })
        .await;
    assert!(
        window_result.is_err(),
        "a stage the unstaged diff cannot serve yet must report that it did nothing"
    );
    cx.run_until_parked();
    assert_eq!(
        window_statuses,
        [buffer_diff::DiffHunkSecondaryStatus::HasSecondaryHunk]
    );
    let index_after_window_stage = index_text_of(&fs, "a.txt");
    let (settled_statuses, selections) =
        hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
    project
        .update(cx, |project, cx| {
            project.stage_hunk_selections(buffer.clone(), unstaged_diff.clone(), selections, cx)
        })
        .detach();
    cx.run_until_parked();
    assert_eq!(
        settled_statuses,
        [buffer_diff::DiffHunkSecondaryStatus::NoSecondaryHunk]
    );
    let index_after_settled_stage = index_text_of(&fs, "a.txt");
    assert_eq!(index_after_window_stage.as_deref(), Some(index));
    assert_eq!(index_after_settled_stage.as_deref(), Some(index));
}

/// Through the path the editor's Stage and Unstage take: with empty lines ignored, deleting "let a
/// = 1;" and changing "prefix(foo);" are two hunks that both start at the worktree's first byte, so
/// a range query for either returns both. Acting on one must change only its own bytes.
#[gpui::test]
async fn test_git_actions_on_one_of_two_touching_hunks_leave_the_other(
    cx: &mut gpui::TestAppContext,
) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let head = "let a = 1;\n\nprefix(foo);\nc = 3;\n";
    let worktree = "prefix(bar);\nc = 3;\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree("/dir", json!({".git": {}, "a.txt": worktree}))
        .await;
    fs.set_head_and_index_for_repo(path!("/dir/.git").as_ref(), &[("a.txt", head.to_string())]);
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/a.txt", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let unstaged_diff = uncommitted_diff
        .read_with(cx, |diff, _| diff.secondary_diff())
        .unwrap();
    let mode = WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
    let filter = WhitespaceDiffFilter::Override(mode);
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(mode),
            cx,
        );
    });
    cx.run_until_parked();

    let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
    let (_, selections) = hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
    let ranges = selections
        .iter()
        .map(|selection| {
            (
                selection.buffer_range.to_offset(&snapshot),
                selection.diff_base_byte_range.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(ranges, [(0..0, 0..11), (0..13, 12..25)]);

    let cases = [
        (0, "\nprefix(foo);\nc = 3;\n"),
        (1, "let a = 1;\n\nprefix(bar);\nc = 3;\n"),
    ];
    for (hunk_index, staged_index) in cases {
        let (_, selections) = hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
        project
            .update(cx, |project, cx| {
                project.stage_hunk_selections(
                    buffer.clone(),
                    unstaged_diff.clone(),
                    vec![selections[hunk_index].clone()],
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            index_text_of(&fs, "a.txt").as_deref(),
            Some(staged_index),
            "staging hunk {hunk_index} reached the hunk it touches"
        );

        let (_, selections) = hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
        project
            .update(cx, |project, cx| {
                project.unstage_uncommitted_hunk_selections(
                    buffer.clone(),
                    uncommitted_diff.clone(),
                    vec![selections[hunk_index].clone()],
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            index_text_of(&fs, "a.txt").as_deref(),
            Some(head),
            "unstaging hunk {hunk_index} did not give HEAD back"
        );
    }
}

/// Unstaging from a view that just picked ignore-whitespace, before the override recalculation
/// lands, must refuse instead of unstaging the raw hunks, which include whitespace the view hides;
/// once the mode lands, only the visible change leaves the index.
#[gpui::test]
async fn test_unstage_before_override_lands_keeps_index(cx: &mut gpui::TestAppContext) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode, WhitespaceModePending};
    init_test(cx);
    let head = "foo(1);\nmid();\nbar();\n";
    let staged = "  foo(1);\nmid();\nBAR();\n";
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    for from_staged_diff in [false, true] {
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/dir", json!({".git": {}, "a.txt": staged}))
            .await;
        fs.set_head_for_repo(
            path!("/dir/.git").as_ref(),
            &[("a.txt", head.to_string())],
            "deadbeef",
        );
        fs.set_index_for_repo(
            path!("/dir/.git").as_ref(),
            &[("a.txt", staged.to_string())],
        );
        let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer("/dir/a.txt", cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let (diff, diff_buffer) = if from_staged_diff {
            project
                .update(cx, |project, cx| {
                    project.open_staged_diff(buffer.clone(), cx)
                })
                .await
                .unwrap()
        } else {
            let diff = project
                .update(cx, |project, cx| {
                    project.open_uncommitted_diff(buffer.clone(), cx)
                })
                .await
                .unwrap();
            (diff, buffer.clone())
        };
        cx.run_until_parked();
        let viewer = cx.new(|_| ());
        diff.update(cx, |diff, cx| {
            diff.set_viewer_whitespace_filter(
                viewer.downgrade().into(),
                WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
                cx,
            );
        });
        let unstage = |selections, cx: &mut gpui::TestAppContext| {
            project.update(cx, |project, cx| {
                if from_staged_diff {
                    project.unstage_staged_hunk_selections(diff.clone(), selections, cx)
                } else {
                    project.unstage_uncommitted_hunk_selections(
                        buffer.clone(),
                        diff.clone(),
                        selections,
                        cx,
                    )
                }
            })
        };

        let (_, raw_selections) = hunk_selections_for(&diff, &diff_buffer, filter, cx);
        assert_eq!(
            raw_selections.len(),
            2,
            "both raw hunks before the mode lands"
        );
        let error = unstage(raw_selections, cx)
            .await
            .expect_err("an unstage the diff cannot serve yet must report that it did nothing");
        assert_eq!(
            error.downcast_ref::<WhitespaceModePending>(),
            Some(&WhitespaceModePending)
        );
        cx.run_until_parked();
        assert_eq!(index_text_of(&fs, "a.txt").as_deref(), Some(staged));

        let (_, selections) = hunk_selections_for(&diff, &diff_buffer, filter, cx);
        assert_eq!(
            selections.len(),
            1,
            "only the visible hunk once the mode lands"
        );
        unstage(selections, cx).await.unwrap();
        cx.run_until_parked();
        assert_eq!(
            index_text_of(&fs, "a.txt").as_deref(),
            Some("  foo(1);\nmid();\nbar();\n")
        );
    }
}

/// Per-language setting through FollowSettings on the production stage path: the guard cannot see a
/// FollowSettings disagreement, so this relies on the unstaged diff resolving the file's language.
#[gpui::test]
async fn test_stage_with_language_scoped_whitespace_setting(cx: &mut gpui::TestAppContext) {
    use buffer_diff::WhitespaceDiffFilter;
    init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"languages": {"JSON": {"whitespace_diff_mode": "ignore_whitespace"}}}"#,
                    cx,
                )
                .unwrap();
        });
    });
    let head = "{\n\"a\": 1,\n\"b\": 2\n}\n";
    let index = "{\n\"a\": 9,\n\"b\": 2\n}\n";
    let worktree = "{\n\"a\": 9,   \n\"b\": 2\n}\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree("/dir", json!({".git": {}, "data.json": worktree}))
        .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("data.json", head.to_string())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("data.json", index.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    project.read_with(cx, |project, _| project.languages().add(json_lang()));
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/data.json", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let unstaged_diff = uncommitted_diff
        .read_with(cx, |diff, _| diff.secondary_diff())
        .unwrap();
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::FollowSettings,
            cx,
        );
    });
    cx.run_until_parked();
    let modes = uncommitted_diff.read_with(cx, |diff, cx| {
        let snapshot = diff.snapshot(cx);
        (
            snapshot.whitespace_diff_mode(),
            snapshot
                .secondary_diff()
                .map(|secondary| secondary.whitespace_diff_mode()),
        )
    });
    let filter = WhitespaceDiffFilter::FollowSettings;
    assert!(uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx).view(filter).has_requested_mode()
    }));
    let (_, selections) = hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
    project
        .update(cx, |project, cx| {
            project.stage_hunk_selections(buffer.clone(), unstaged_diff.clone(), selections, cx)
        })
        .detach();
    cx.run_until_parked();
    let index_after = index_text_of(&fs, "data.json");
    assert_eq!(modes.0, buffer_diff::WhitespaceDiffMode::IgnoreWhitespace);
    assert_eq!(modes.1, Some(modes.0));
    assert_eq!(index_after.as_deref(), Some(index));
}

/// When nothing is staged, git_store reuses the unstaged update for the uncommitted diff, so the
/// uncommitted diff resolves its whitespace mode with the unstaged diff's language.
#[gpui::test]
async fn test_language_scoped_whitespace_setting_when_index_matches_head(
    cx: &mut gpui::TestAppContext,
) {
    use buffer_diff::WhitespaceDiffFilter;
    init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"languages": {"JSON": {"whitespace_diff_mode": "ignore_whitespace"}}}"#,
                    cx,
                )
                .unwrap();
        });
    });
    let head = "{\n\"a\": 1,\n\"b\": 2\n}\n";
    let worktree = "{\n\"a\": 1,   \n\"b\": 2\n}\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree("/dir", json!({".git": {}, "data.json": worktree}))
        .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("data.json", head.to_string())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("data.json", head.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    project.read_with(cx, |project, _| project.languages().add(json_lang()));
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/data.json", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::FollowSettings,
            cx,
        );
    });
    cx.run_until_parked();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
    let (mode, visible_hunks) = uncommitted_diff.read_with(cx, |diff, cx| {
        let diff_snapshot = diff.snapshot(cx);
        (
            diff_snapshot.whitespace_diff_mode(),
            diff_snapshot
                .view(WhitespaceDiffFilter::FollowSettings)
                .hunks(&snapshot)
                .count(),
        )
    });
    assert_eq!(mode, buffer_diff::WhitespaceDiffMode::IgnoreWhitespace);
    assert_eq!(visible_hunks, 0);
}

/// When the index changes, git_store updates the unstaged diff and then the uncommitted diff with
/// the unstaged diff's changed range. The uncommitted diff must report that change once: the
/// project diff rebuilds a file's excerpts on every event it hears.
#[gpui::test]
async fn test_index_change_reports_uncommitted_diff_change_once(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    let committed = "one\ntwo\nthree\n";
    let working = "one\nTWO\nthree\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree("/dir", json!({".git": {}, "file.txt": working}))
        .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
    let reported_rows = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let reported_rows = reported_rows.clone();
        let snapshot = snapshot.clone();
        cx.subscribe(&uncommitted_diff, move |_, event, _| {
            if let buffer_diff::BufferDiffEvent::DiffChanged(changed) = event
                && let Some(range) = &changed.changed_range
            {
                reported_rows
                    .borrow_mut()
                    .push(range.start.to_point(&snapshot).row..range.end.to_point(&snapshot).row);
            }
        })
    });

    fs.set_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", working.to_string())],
    );
    cx.run_until_parked();

    let statuses = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .map(|hunk| hunk.secondary_status)
            .collect::<Vec<_>>()
    });
    assert_eq!(statuses, [DiffHunkSecondaryStatus::NoSecondaryHunk]);
    assert_eq!(
        *reported_rows.borrow(),
        [1..2],
        "the uncommitted diff should report the staged hunk's rows once"
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum GitAction {
    /// Delete this text from the buffer, with the next action taken before the new diffs arrive.
    Delete(&'static str),
    Stage,
    /// Stage, with the next action taken before the index is written.
    QueuedStage,
    Unstage,
    UnstageFromStagedDiff,
}

fn whitespace_diff_filters() -> [buffer_diff::WhitespaceDiffFilter; 5] {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    [
        WhitespaceDiffFilter::Disabled,
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::None),
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::TrimWhitespace),
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines),
    ]
}

/// The index text of a.txt and the statuses of the hunks its uncommitted diff shows under
/// `filter`, first as the repository starts and then after each action. Each action runs through
/// the project, the path the editor's Stage and Unstage take, on the hunks its diff shows at the
/// given positions, or on all of them.
async fn index_after_git_actions(
    head: &str,
    index: &str,
    worktree: &str,
    filter: buffer_diff::WhitespaceDiffFilter,
    actions: &[(GitAction, Option<&[usize]>)],
    cx: &mut gpui::TestAppContext,
) -> Vec<(Option<String>, Vec<DiffHunkSecondaryStatus>)> {
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree("/dir", json!({".git": {}, "a.txt": worktree}))
        .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("a.txt", head.to_string())],
        "deadbeef",
    );
    fs.set_index_for_repo(path!("/dir/.git").as_ref(), &[("a.txt", index.to_string())]);
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/a.txt", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    let staged_diff = if actions
        .iter()
        .any(|(action, _)| *action == GitAction::UnstageFromStagedDiff)
    {
        Some(
            project
                .update(cx, |project, cx| {
                    project.open_staged_diff(buffer.clone(), cx)
                })
                .await
                .unwrap(),
        )
    } else {
        None
    };
    cx.run_until_parked();
    let unstaged_diff = uncommitted_diff
        .read_with(cx, |diff, _| diff.secondary_diff())
        .unwrap();
    let viewer = cx.new(|_| ());
    for diff in std::iter::once(&uncommitted_diff).chain(staged_diff.as_ref().map(|(diff, _)| diff))
    {
        diff.update(cx, |diff, cx| {
            diff.set_viewer_whitespace_filter(viewer.downgrade().into(), filter, cx);
        });
    }
    cx.run_until_parked();

    let mut states = vec![(
        index_text_of(&fs, "a.txt"),
        hunk_selections_for(&uncommitted_diff, &buffer, filter, cx).0,
    )];
    for (action, positions) in actions {
        let (diff, diff_buffer) = match (action, &staged_diff) {
            (GitAction::UnstageFromStagedDiff, Some((staged_diff, index_buffer))) => {
                (staged_diff, index_buffer)
            }
            _ => (&uncommitted_diff, &buffer),
        };
        let (_, shown_selections) = hunk_selections_for(diff, diff_buffer, filter, cx);
        let selections = match positions {
            Some(positions) => positions
                .iter()
                .map(|position| {
                    shown_selections
                        .get(*position)
                        .cloned()
                        .unwrap_or_else(|| panic!("{filter:?}: no shown hunk at {position}"))
                })
                .collect(),
            None => shown_selections,
        };
        let diff = diff.clone();
        let write = project.update(cx, |project, cx| match action {
            GitAction::Delete(text) => {
                buffer.update(cx, |buffer, cx| {
                    let start = buffer.text().find(text).expect("text to delete");
                    buffer.edit([(start..start + text.len(), "")], None, cx);
                });
                Task::ready(Ok(()))
            }
            GitAction::Stage | GitAction::QueuedStage => {
                project.stage_hunk_selections(buffer.clone(), unstaged_diff.clone(), selections, cx)
            }
            GitAction::Unstage => {
                project.unstage_uncommitted_hunk_selections(buffer.clone(), diff, selections, cx)
            }
            GitAction::UnstageFromStagedDiff => {
                project.unstage_staged_hunk_selections(diff, selections, cx)
            }
        });
        if matches!(action, GitAction::QueuedStage | GitAction::Delete(_)) {
            // The next action's write replaces a queued one, which then reports an error.
            write.detach();
        } else {
            write
                .await
                .unwrap_or_else(|error| panic!("{filter:?} {action:?}: {error}"));
            cx.run_until_parked();
        }
        states.push((
            index_text_of(&fs, "a.txt"),
            hunk_selections_for(&uncommitted_diff, &buffer, filter, cx).0,
        ));
    }
    states
}

/// Stage on a hunk whose middle row is already staged stages the rest of it, in regular editors
/// and under every whitespace mode.
#[gpui::test]
async fn test_stage_rest_of_a_partly_staged_hunk(cx: &mut gpui::TestAppContext) {
    init_test(cx);
    let head = "first\none\ntwo\nlast\n";
    let index = "first\nONE\nNEW\nTWO\nlast\n";
    let worktree = "first\nONE\nTWO\nlast\n";
    for filter in whitespace_diff_filters() {
        let states = index_after_git_actions(
            head,
            index,
            worktree,
            filter,
            &[(GitAction::Stage, None)],
            cx,
        )
        .await;
        assert_eq!(
            states,
            [
                (
                    Some(index.to_string()),
                    vec![DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk]
                ),
                (
                    Some(worktree.to_string()),
                    vec![DiffHunkSecondaryStatus::NoSecondaryHunk]
                ),
            ],
            "{filter:?}"
        );
    }
}

/// Where a file's last line has no final newline, Stage and Unstage write the same index text in
/// every whitespace mode as without one, rather than writing the other side's next line onto the
/// end of that last line, or cutting a call that the two sides wrap at another comma.
#[gpui::test]
async fn test_git_actions_at_a_file_end_without_final_newline(cx: &mut gpui::TestAppContext) {
    use GitAction::*;
    init_test(cx);
    // Each case: HEAD, index, worktree, the actions, and the index text after each action.
    let cases: [(&str, &str, &str, &[(GitAction, Option<&[usize]>)], &[&str]); 6] = [
        (
            "fn a() {}\nfn b() {}",
            "fn a() {}\nfn b() {}",
            "fn a() {}\nfn b() {}\nfn c() {}\n",
            &[(Stage, None)],
            &["fn a() {}\nfn b() {}\nfn c() {}\n"],
        ),
        (
            "abc\ndef\n",
            "abc",
            "abc",
            &[(Unstage, None)],
            &["abc\ndef\n"],
        ),
        ("old", "  new", "new", &[(Unstage, None)], &["old"]),
        (
            "ab\ncd",
            "ab\ncd",
            "ab   ",
            &[(Stage, None), (Unstage, None)],
            &["ab   ", "ab\ncd"],
        ),
        (
            "call(a,\n  b, c)",
            "call(a,\n  b, c)",
            "call(a, b,\n  c)\nnew()\n",
            &[(Stage, None)],
            &["call(a, b,\n  c)\nnew()\n"],
        ),
        (
            "call(a,\n  b, c)\nold()\n",
            "call(a,\n  b, c)\nold()\n",
            "call(a, b,\n  c)",
            &[(Stage, None)],
            &["call(a, b,\n  c)"],
        ),
    ];
    for (head, index, worktree, actions, expected_index_texts) in cases {
        for filter in whitespace_diff_filters() {
            let states = index_after_git_actions(head, index, worktree, filter, actions, cx).await;
            let index_texts = states
                .into_iter()
                .skip(1)
                .map(|(index_text, _)| index_text)
                .collect::<Vec<_>>();
            assert_eq!(
                index_texts,
                expected_index_texts
                    .iter()
                    .map(|text| Some(text.to_string()))
                    .collect::<Vec<_>>(),
                "{filter:?}, HEAD {head:?}, worktree {worktree:?}"
            );
        }
    }
}

/// With empty lines ignored, Unstage gives HEAD back where HEAD, the index and the worktree wrap
/// the same call at different places, including where two of them hold as many rows but break them
/// at different commas.
#[gpui::test]
async fn test_unstage_in_mode_4_where_index_and_head_wrap_differently(
    cx: &mut gpui::TestAppContext,
) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
    // Each case: HEAD, index, worktree.
    let cases = [
        ("foo(a,\n    b);\n", "foo(x, b);\n", "foo(x,\n  b);\n"),
        (
            "foo(a,\n  b,\n  c);\n",
            "foo(x, b, y);\n",
            "foo(x,\n  b,\n  y);\n",
        ),
        (
            "fn main() {\n    foo(a, b);\n    bar(c, 0);\n}\n",
            "fn main() {\n    foo(a, b); bar(c, 99);\n}\n",
            "fn main() {\n    foo(a, b);\n    bar(c, 99);\n}\n",
        ),
        (
            "call(\n  a,\n  b, c, d);\n",
            "call(\n  x, b, c,\n  d);\n",
            "call(\n  x,\n  b, c,\n  d);\n",
        ),
        (
            "call(\n  a,\n  b,\n  c, d);\n",
            "call(\n  x, b, c,\n  d);\n",
            "call(\n  x,\n  b, c,\n  d);\n",
        ),
    ];
    let mut index_texts = Vec::new();
    for (head, index, worktree) in cases {
        let states = index_after_git_actions(
            head,
            index,
            worktree,
            filter,
            &[(GitAction::Unstage, None)],
            cx,
        )
        .await;
        index_texts.push(states.last().and_then(|(index_text, _)| index_text.clone()));
    }
    assert_eq!(
        index_texts,
        cases.map(|(head, _, _)| Some(head.to_string()))
    );
}

/// Beside repeated lines, a hunk that was not staged keeps reading as not staged after its
/// neighbor is staged, and Unstage of every hunk then gives HEAD back, with empty lines ignored
/// as without a whitespace mode.
#[gpui::test]
async fn test_status_beside_repeated_lines_in_mode_4(cx: &mut gpui::TestAppContext) {
    use DiffHunkSecondaryStatus::*;
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let head = "a\nb\nc\n";
    let worktree = "x\na\nb\nb\nc\n";
    for filter in [
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::None),
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines),
    ] {
        let states = index_after_git_actions(
            head,
            head,
            worktree,
            filter,
            &[(GitAction::Stage, Some(&[0])), (GitAction::Unstage, None)],
            cx,
        )
        .await;
        assert_eq!(
            states,
            [
                (
                    Some(head.to_string()),
                    vec![HasSecondaryHunk, HasSecondaryHunk]
                ),
                (
                    Some("x\na\nb\nc\n".to_string()),
                    vec![NoSecondaryHunk, HasSecondaryHunk]
                ),
                (
                    Some(head.to_string()),
                    vec![HasSecondaryHunk, HasSecondaryHunk]
                ),
            ],
            "{filter:?}"
        );
    }
}

/// With empty lines ignored, Stage of two shown hunks whose index ranges meet stages both, and
/// Unstage of both from the staged diff gives HEAD back, rather than one edit replacing the other.
#[gpui::test]
async fn test_git_actions_on_two_hunks_whose_index_ranges_touch(cx: &mut gpui::TestAppContext) {
    use DiffHunkSecondaryStatus::*;
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let head = "prefix(bar);\nc = 3;\n";
    let worktree = "let a = 1;\n\nprefix(foo);\nc = 3;\n";
    let states = index_after_git_actions(
        head,
        head,
        worktree,
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines),
        &[
            (GitAction::Stage, None),
            (GitAction::UnstageFromStagedDiff, None),
        ],
        cx,
    )
    .await;
    assert_eq!(
        states,
        [
            (
                Some(head.to_string()),
                vec![HasSecondaryHunk, HasSecondaryHunk]
            ),
            // The empty line the mode hides stays out of the index.
            (
                Some("let a = 1;\nprefix(foo);\nc = 3;\n".to_string()),
                vec![NoSecondaryHunk, NoSecondaryHunk]
            ),
            (
                Some(head.to_string()),
                vec![HasSecondaryHunk, HasSecondaryHunk]
            ),
        ]
    );
}

/// With empty lines ignored, a change that could sit at more than one equal place reads as not
/// staged until it is staged, and Stage and both ways to unstage write only the lines it shows,
/// also where HEAD and the index space or wrap the same tokens differently, or have different blank
/// rows before the change.
#[gpui::test]
async fn test_git_actions_on_a_change_with_equal_places_in_mode_4(cx: &mut gpui::TestAppContext) {
    use DiffHunkSecondaryStatus::*;
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
    // Each case: HEAD, index, worktree, the status before Stage, and the index text after Stage
    // and after Unstage.
    let cases = [
        // Either `copy` can be the added one, and only HEAD has a line break before the first.
        (
            "left\ncopy right\n",
            "left copy\nright\n",
            "left\ncopy\ncopy\nright\n",
            OverlapsWithSecondaryHunk,
            "left copy\ncopy\nright\n",
            "left\ncopy right\n",
        ),
        // `p q r` and `q r p` can both be the removed lines, and HEAD and the index each indent
        // another `p`. Unstage puts back the lines the change shows, which leaves the index's own
        // spacing of the first `p`.
        (
            "start\n  p\nq\nr\np\nq s\nend\n",
            "start\np\nq\nr\n  p\nq s\nend\n",
            "start\np\nq s\nend\n",
            HasSecondaryHunk,
            "start\np\nq s\nend\n",
            "start\np\nq\nr\np\nq s\nend\n",
        ),
        // Any two of the three lines can be the removed ones, and only HEAD indents the first.
        (
            "  y\ny\ny\n",
            "y\ny\ny\n",
            "y\n",
            HasSecondaryHunk,
            "y\n",
            "y\ny\ny\n",
        ),
        // The index already holds one of the two added lines, so its change is the shorter one.
        (
            "x\n",
            "x y\nx\n",
            "x\nx y\nx\n",
            OverlapsWithSecondaryHunk,
            "x\nx y\nx\n",
            "x\n",
        ),
        // The added line holds the same tokens as the two unchanged lines above it.
        (
            "p\n    x\n    y\nq\n",
            "p\n    x\n    y\nq\n",
            "p\n    x\n    y\n        x y\nq\n",
            HasSecondaryHunk,
            "p\n    x\n    y\n        x y\nq\n",
            "p\n    x\n    y\nq\n",
        ),
        // Only the index has a blank row before the removed `b`.
        (
            "a\nb\nc\n",
            "a\n\nb\nc\n",
            "a\n\nc\n",
            HasSecondaryHunk,
            "a\n\nc\n",
            "a\nb\n\nc\n",
        ),
        // Only HEAD has a blank row between the lines that the removed ones are equal to.
        (
            "p\nx\nx\n\nx\nx\nx\n  x q\n",
            "p\nx\nx\nx\nx\nx\n  x q\n",
            "p\nx\n\nx\n\n  x q\n",
            HasSecondaryHunk,
            "p\nx\nx\n  x q\n",
            "p\nx\nx\nx\nx\nx\n  x q\n",
        ),
    ];
    for (head, index, worktree, status, staged_index, unstaged_index) in cases {
        for unstage in [GitAction::Unstage, GitAction::UnstageFromStagedDiff] {
            let states = index_after_git_actions(
                head,
                index,
                worktree,
                filter,
                &[(GitAction::Stage, None), (unstage, None)],
                cx,
            )
            .await;
            assert_eq!(
                states,
                [
                    (Some(index.to_string()), vec![status]),
                    (Some(staged_index.to_string()), vec![NoSecondaryHunk]),
                    (Some(unstaged_index.to_string()), vec![HasSecondaryHunk]),
                ],
                "{unstage:?}, HEAD {head:?}, index {index:?}, worktree {worktree:?}"
            );
        }
    }
}

/// With empty lines ignored, Unstage before the index is written replaces the Stage it follows, also
/// where only the index has a blank row before the removed line.
#[gpui::test]
async fn test_unstage_replaces_a_queued_stage_beside_blank_rows_in_mode_4(
    cx: &mut gpui::TestAppContext,
) {
    use DiffHunkSecondaryStatus::*;
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let index = Some("a\n\nb\nc\n".to_string());
    let states = index_after_git_actions(
        "a\nb\nc\n",
        "a\n\nb\nc\n",
        "a\n\nc\n",
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines),
        &[(GitAction::QueuedStage, None), (GitAction::Unstage, None)],
        cx,
    )
    .await;
    assert_eq!(
        states,
        [
            (index.clone(), vec![HasSecondaryHunk]),
            (index.clone(), vec![SecondaryHunkRemovalPending]),
            (index, vec![HasSecondaryHunk]),
        ]
    );
}

/// With empty lines ignored, Stage and Unstage act on the removed line they were pressed on, also
/// right after an edit that leaves only blank rows between two removed lines.
#[gpui::test]
async fn test_git_actions_on_removals_while_new_diffs_are_pending_in_mode_4(
    cx: &mut gpui::TestAppContext,
) {
    use DiffHunkSecondaryStatus::*;
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let head = "p\nx\n\nu\nv\n\ny\n\nq\n";
    let worktree = "p\n\nu\nv\n\n\nq\n";
    let x_staged = "p\n\nu\nv\n\ny\n\nq\n";
    let y_staged = "p\nx\n\nu\nv\n\n\nq\n";
    // Each case: HEAD, index, worktree, the text deleted from it, the statuses before the new diffs
    // arrive, the action and the position of its hunk, and the index text and statuses after it.
    let cases = [
        (
            (head, head, worktree, "u\nv\n"),
            vec![HasSecondaryHunk, HasSecondaryHunk],
            (GitAction::Stage, 0),
            (x_staged, vec![HasSecondaryHunk]),
        ),
        (
            (head, head, worktree, "u\nv\n"),
            vec![HasSecondaryHunk, HasSecondaryHunk],
            (GitAction::Stage, 1),
            (y_staged, vec![HasSecondaryHunk]),
        ),
        (
            (head, x_staged, worktree, "u\nv\n"),
            vec![NoSecondaryHunk, HasSecondaryHunk],
            (GitAction::Unstage, 0),
            (head, vec![HasSecondaryHunk]),
        ),
        // Only the index has a blank row before the removed `b`, and the edit is elsewhere.
        (
            ("a\nb\nc\nz\n", "a\n\nb\nc\nz\n", "a\n\nc\nz\n", "z\n"),
            vec![HasSecondaryHunk],
            (GitAction::Stage, 0),
            ("a\n\nc\nz\n", vec![NoSecondaryHunk, HasSecondaryHunk]),
        ),
    ];
    for ((head, index, worktree, deleted), pending, (action, position), after) in cases {
        let states = index_after_git_actions(
            head,
            index,
            worktree,
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines),
            &[
                (GitAction::Delete(deleted), None),
                (action, Some(&[position])),
            ],
            cx,
        )
        .await;
        assert_eq!(
            states,
            [
                (Some(index.to_string()), pending.clone()),
                (Some(index.to_string()), pending),
                (Some(after.0.to_string()), after.1),
            ],
            "{action:?} on hunk {position}, HEAD {head:?}, index {index:?}"
        );
    }
}

/// With empty lines ignored, a line that Unstage puts back keeps as many blank rows before it as
/// it has in HEAD, so the index gets HEAD's text back.
#[gpui::test]
async fn test_unstage_in_mode_4_returns_a_line_beside_blank_rows_in_head_order(
    cx: &mut gpui::TestAppContext,
) {
    use GitAction::*;
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
    // Each case: HEAD, index, worktree, the actions, and the index text after the last action.
    let cases: [(&str, &str, &str, &[(GitAction, Option<&[usize]>)], &str); 3] = [
        (
            "a\n\nx\n\nb\n",
            "a\n\nx\n\nb\n",
            "a\n\nb\n",
            &[(Stage, None), (Unstage, None)],
            "a\n\nx\n\nb\n",
        ),
        (
            "a();\nremoved();\n\nb();\n",
            "a();\n    \nb();\n",
            "a();\nb();\n",
            &[(Unstage, None)],
            "a();\nremoved();\n    \nb();\n",
        ),
        (
            "\nx\n\n\n\n",
            "\nx\n\n\n\n",
            "\n\n\n\n\n",
            &[(Stage, None), (Unstage, None)],
            "\nx\n\n\n\n",
        ),
    ];
    for (head, index, worktree, actions, expected_index) in cases {
        let states = index_after_git_actions(head, index, worktree, filter, actions, cx).await;
        assert_eq!(
            states.last().map(|(index_text, _)| index_text.clone()),
            Some(Some(expected_index.to_string())),
            "HEAD {head:?}, index {index:?}, worktree {worktree:?}"
        );
    }
}

fn whitespace_diff_mode_overrides() -> [buffer_diff::WhitespaceDiffFilter; 4] {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    [
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::None),
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::TrimWhitespace),
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines),
    ]
}

/// The index ranges of the hunks a diff of `worktree` against `index` shows under `filter`.
async fn hunks_shown(
    index: &str,
    worktree: &str,
    filter: buffer_diff::WhitespaceDiffFilter,
    cx: &mut gpui::TestAppContext,
) -> Vec<Range<usize>> {
    let buffer = text::Buffer::new(
        text::ReplicaId::LOCAL,
        text::BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    let diff = cx.new(|cx| BufferDiff::new_with_base_text(index, &snapshot, cx));
    let viewer = cx.new(|_| ());
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(viewer.downgrade().into(), filter, cx);
    });
    cx.run_until_parked();
    diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .view(filter)
            .hunks(&snapshot)
            .map(|hunk| hunk.diff_base_byte_range)
            .collect()
    })
}

/// Invariant I7: staging every hunk a view shows leaves no unstaged hunk that the same view would
/// show, so staging all is complete in the mode the user is looking at.
#[gpui::test(iterations = 40)]
async fn test_staging_every_visible_hunk_leaves_nothing_visible(
    cx: &mut gpui::TestAppContext,
    mut rng: StdRng,
) {
    init_test(cx);
    for filter in whitespace_diff_mode_overrides() {
        let (head, worktree) = buffer_diff::random_whitespace_diff_case(&mut rng);
        let states = index_after_git_actions(
            &head,
            &head,
            &worktree,
            filter,
            &[(GitAction::Stage, None)],
            cx,
        )
        .await;
        let Some((Some(index), _)) = states.last() else {
            panic!("{filter:?}: Stage left no index text for head={head:?} worktree={worktree:?}");
        };
        let leftover = hunks_shown(index, &worktree, filter, cx).await;
        assert!(
            leftover.is_empty(),
            "{filter:?} left a visible unstaged change after staging every visible hunk: \
             {leftover:?}\nhead={head:?}\nworktree={worktree:?}\nindex={index:?}"
        );
    }
}

/// Invariant I8, for the index: unstaging every visible hunk after staging them all gives HEAD back
/// byte for byte. Unstaging is byte-exact in every mode, because the index Stage starts from is
/// HEAD itself, so all an unstage edit does is put HEAD's own bytes back where they came from.
#[gpui::test(iterations = 40)]
async fn test_unstage_all_after_stage_all_gives_head_back(
    cx: &mut gpui::TestAppContext,
    mut rng: StdRng,
) {
    init_test(cx);
    for filter in whitespace_diff_mode_overrides() {
        let (head, worktree) = buffer_diff::random_whitespace_diff_case(&mut rng);
        let states = index_after_git_actions(
            &head,
            &head,
            &worktree,
            filter,
            &[(GitAction::Stage, None), (GitAction::Unstage, None)],
            cx,
        )
        .await;
        let indexes: Vec<_> = states.into_iter().map(|(index, _)| index).collect();
        assert_eq!(
            indexes.last(),
            Some(&Some(head.clone())),
            "{filter:?} did not give HEAD back byte for byte when unstaging everything\n\
             head={head:?}\nworktree={worktree:?}\nindexes={indexes:?}"
        );
    }
}

/// With empty lines ignored, a deletion that follows a blank or whitespace-only row is anchored
/// after that row, so unstaging puts the deleted line back after it, as in HEAD.
#[gpui::test]
async fn test_unstage_after_a_deletion_beside_a_blank_line_gives_head_back_in_mode_4(
    cx: &mut gpui::TestAppContext,
) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
    for (head, worktree) in [
        ("a();\n\nb();\n", "a();\n\n"),
        ("a();\n\nb();\nc();\n", "a();\n\nc();\n"),
        ("a();\nb();\n", "a();\n"),
    ] {
        let states = index_after_git_actions(
            head,
            head,
            worktree,
            filter,
            &[(GitAction::Stage, None), (GitAction::Unstage, None)],
            cx,
        )
        .await;
        let indexes: Vec<_> = states.into_iter().map(|(index, _)| index).collect();
        assert_eq!(
            indexes.last(),
            Some(&Some(head.to_string())),
            "unstage reordered HEAD's lines for head={head:?} worktree={worktree:?}\n\
             indexes={indexes:?}"
        );
    }
}

/// The two hunks this mode shows for a deleted first line beside a changed later line touch in the
/// buffer at offset 0, while their HEAD sides are 0..11 and 12..25, so HEAD's blank row at 11..12
/// belongs to neither hunk. Staging both has to leave that row in the index, and unstaging has to
/// give HEAD back whether the two hunks go together or one at a time, in either order.
#[gpui::test]
async fn test_touching_hunks_round_trip_in_every_stage_order(cx: &mut gpui::TestAppContext) {
    use GitAction::*;
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
    let head = "let a = 1;\n\nprefix(foo);\nc = 3;\n";
    let worktree = "prefix(bar);\nc = 3;\n";
    let staged = "\nprefix(bar);\nc = 3;\n";
    let orders: [&[(GitAction, Option<&[usize]>)]; 3] = [
        &[(Stage, Some(&[0, 1])), (Unstage, Some(&[0, 1]))],
        &[
            (Stage, Some(&[0, 1])),
            (Unstage, Some(&[0])),
            (Unstage, Some(&[1])),
        ],
        &[
            (Stage, Some(&[0, 1])),
            (Unstage, Some(&[1])),
            (Unstage, Some(&[0])),
        ],
    ];
    for actions in orders {
        let states = index_after_git_actions(head, head, worktree, filter, actions, cx).await;
        let indexes: Vec<_> = states.into_iter().map(|(index, _)| index).collect();
        assert_eq!(
            (indexes.get(1), indexes.last()),
            (
                Some(&Some(staged.to_string())),
                Some(&Some(head.to_string()))
            ),
            "staging both hunks must keep HEAD's blank row, which belongs to neither, and \
             {actions:?} must give HEAD back: {indexes:?}"
        );
    }
}

/// A deleted line that a blank row follows has to come back in front of that row, not behind it.
/// Where the insertion goes is chosen by comparing HEAD's bytes on each side of the hunk against
/// the index's run of blank rows, and a run of one row is a single newline, so the comparison in
/// front of the hunk has to ask whether those bytes begin a row rather than end one. The case is
/// HEAD's second line gone from the worktree with a blank row sitting where it was, and a later
/// line changed, so two hunks are in play.
#[gpui::test]
async fn test_unstaged_line_returns_before_the_blank_row_it_precedes(
    cx: &mut gpui::TestAppContext,
) {
    use GitAction::*;
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
    let head = "    foo(a);\na\u{a0}b\n\nfoo(a);\n    foo(a);\n";
    let worktree = "foo(a);  \nfoo(a);\n\nfoo(b);\n    foo(a);\n";
    let orders: [&[(GitAction, Option<&[usize]>)]; 3] = [
        &[(Stage, None), (Unstage, None)],
        &[(Stage, None), (Unstage, Some(&[0])), (Unstage, Some(&[1]))],
        &[(Stage, None), (Unstage, Some(&[1])), (Unstage, Some(&[0]))],
    ];
    for actions in orders {
        let states = index_after_git_actions(head, head, worktree, filter, actions, cx).await;
        let indexes: Vec<_> = states.into_iter().map(|(index, _)| index).collect();
        assert_eq!(
            indexes.last(),
            Some(&Some(head.to_string())),
            "{actions:?} must give HEAD back byte for byte: {indexes:?}"
        );
    }
}

/// Corpus cases 10, 11, 13a, and 13b stage through the project's Stage path so hidden
/// whitespace and wrapped blocks around the shown hunk are not written to the index.
#[gpui::test]
async fn test_whitespace_corpus_stages_through_project(cx: &mut gpui::TestAppContext) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);

    let case10_before = "fn process() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n";
    let case10_after =
        "fn process() {\n        let a = 1;\n        let b = 20;\n        let c = 3;\n}\n";
    for mode in [
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let filter = WhitespaceDiffFilter::Override(mode);
        let states = index_after_git_actions(
            case10_before,
            case10_before,
            case10_after,
            filter,
            &[(GitAction::Stage, None)],
            cx,
        )
        .await;
        assert_eq!(
            states.last().and_then(|(index, _)| index.as_deref()),
            Some("fn process() {\n    let a = 1;\n        let b = 20;\n    let c = 3;\n}\n"),
            "case 10 in {mode:?}"
        );
    }

    let mode4 = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
    let case11_before = "fn run() {\n    let x = foo(a, b);\n    let y = 10;\n}\n";
    let case11_after =
        "fn run() {\n    let x = foo(\n        a,\n        b\n    );\n    let y = 20;\n}\n";
    let states = index_after_git_actions(
        case11_before,
        case11_before,
        case11_after,
        mode4,
        &[(GitAction::Stage, None)],
        cx,
    )
    .await;
    assert_eq!(
        states.last().and_then(|(index, _)| index.as_deref()),
        Some("fn run() {\n    let x = foo(a, b);\n    let y = 20;\n}\n"),
        "case 11"
    );

    let case13_unwrapped = "f(a, b);\nend();\n";
    let case13_wrapped = "f(\n  a, b\n);\ncheck();\nend();\n";
    let states_13a = index_after_git_actions(
        case13_unwrapped,
        case13_unwrapped,
        case13_wrapped,
        mode4,
        &[(GitAction::Stage, None)],
        cx,
    )
    .await;
    assert_eq!(
        states_13a.last().and_then(|(index, _)| index.as_deref()),
        Some("f(a, b);\ncheck();\nend();\n"),
        "case 13a"
    );

    let states_13b = index_after_git_actions(
        case13_wrapped,
        case13_wrapped,
        case13_unwrapped,
        mode4,
        &[(GitAction::Stage, None)],
        cx,
    )
    .await;
    assert_eq!(
        states_13b.last().and_then(|(index, _)| index.as_deref()),
        Some("f(\n  a, b\n);\nend();\n"),
        "case 13b"
    );
}

/// Touching non-empty and pure-deletion hunks separated by a hidden blank line stage independently
/// through the project's Stage path.
#[gpui::test]
async fn test_stage_touching_hunks_stays_separate_in_mode_4(cx: &mut gpui::TestAppContext) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
    let head = "foo(1)\n\nlet b = 2;\nc = 3;\n";
    let worktree = "bar(1)\nc = 3;\n";

    let states_0 = index_after_git_actions(
        head,
        head,
        worktree,
        filter,
        &[(GitAction::Stage, Some(&[0]))],
        cx,
    )
    .await;
    assert_eq!(
        states_0.last().and_then(|(index, _)| index.as_deref()),
        Some("bar(1)\n\nlet b = 2;\nc = 3;\n"),
        "staging hunk 0 must leave hunk 1 unstaged"
    );

    let states_1 = index_after_git_actions(
        head,
        head,
        worktree,
        filter,
        &[(GitAction::Stage, Some(&[1]))],
        cx,
    )
    .await;
    assert_eq!(
        states_1.last().and_then(|(index, _)| index.as_deref()),
        Some("foo(1)\n\nc = 3;\n"),
        "staging hunk 1 must leave hunk 0 unstaged"
    );
}

/// Leading and trailing touching pure-deletion hunks keep both hunks marked pending when staged in
/// either order before the write finishes.
#[gpui::test]
async fn test_stage_leading_and_trailing_touching_hunks_keeps_blank_rows_and_pending(
    cx: &mut gpui::TestAppContext,
) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);

    for (label, case_head, case_worktree) in [
        (
            "leading",
            "let a = 1;\n\nprefix(foo);\nc = 3;\n",
            "prefix(bar);\nc = 3;\n",
        ),
        (
            "trailing",
            "foo(1)\n\nlet b = 2;\nc = 3;\n",
            "bar(1)\nc = 3;\n",
        ),
    ] {
        for order in [[0usize, 1usize], [1, 0]] {
            let fs = FakeFs::new(cx.background_executor.clone());
            fs.insert_tree("/dir", json!({".git": {}, "a.txt": case_worktree}))
                .await;
            fs.set_head_for_repo(
                path!("/dir/.git").as_ref(),
                &[("a.txt", case_head.to_string())],
                "deadbeef",
            );
            fs.set_index_for_repo(
                path!("/dir/.git").as_ref(),
                &[("a.txt", case_head.to_string())],
            );
            let project = Project::test(fs, ["/dir".as_ref()], cx).await;
            let buffer = project
                .update(cx, |project, cx| {
                    project.open_local_buffer("/dir/a.txt", cx)
                })
                .await
                .unwrap();
            cx.run_until_parked();
            let uncommitted_diff = project
                .update(cx, |project, cx| {
                    project.open_uncommitted_diff(buffer.clone(), cx)
                })
                .await
                .unwrap();
            cx.run_until_parked();
            let unstaged_diff = uncommitted_diff
                .read_with(cx, |diff, _| diff.secondary_diff())
                .unwrap();
            let viewer = cx.new(|_| ());
            uncommitted_diff.update(cx, |diff, cx| {
                diff.set_viewer_whitespace_filter(viewer.downgrade().into(), filter, cx);
            });
            cx.run_until_parked();

            let (_, shown_selections) = hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
            assert_eq!(shown_selections.len(), 2, "{label} {order:?}");
            let mut tasks = Vec::new();
            for index in order {
                let selection = shown_selections[index].clone();
                tasks.push(project.update(cx, |project, cx| {
                    project.stage_hunk_selections(
                        buffer.clone(),
                        unstaged_diff.clone(),
                        vec![selection],
                        cx,
                    )
                }));
            }
            let (pending_statuses, _) = hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
            assert_eq!(
                pending_statuses,
                vec![
                    DiffHunkSecondaryStatus::SecondaryHunkRemovalPending,
                    DiffHunkSecondaryStatus::SecondaryHunkRemovalPending,
                ],
                "{label} {order:?}"
            );
            for task in tasks {
                task.await.unwrap();
            }
        }
    }
}

/// After git_store's staggered update order (unstaged computed, viewer override picked,
/// uncommitted computed, then both applied), staging the shown hunk under Override(IgnoreWhitespace)
/// must leave the index unchanged.
#[gpui::test]
async fn test_stage_under_viewer_override_ignores_hidden_whitespace(cx: &mut gpui::TestAppContext) {
    use buffer_diff::{WhitespaceDiffFilter, WhitespaceDiffMode};
    init_test(cx);
    let head = "foo(1);\nbar();\n";
    let index = "foo(2);\nbar();\n";
    let worktree = "foo(2);  \nbar();\n";
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree("/dir", json!({".git": {}, "a.txt": worktree}))
        .await;
    fs.set_head_for_repo(
        path!("/dir/.git").as_ref(),
        &[("a.txt", head.to_string())],
        "deadbeef",
    );
    fs.set_index_for_repo(path!("/dir/.git").as_ref(), &[("a.txt", index.to_string())]);
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/a.txt", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let unstaged_diff = uncommitted_diff
        .read_with(cx, |diff, _| diff.secondary_diff())
        .unwrap();
    let buffer_snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
    let viewer = cx.new(|_| ());

    let start_recalculation = |diff: &Entity<BufferDiff>, cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| {
            let base_text = diff.base_text(cx);
            diff.update_diff(
                buffer_snapshot.clone(),
                &base_text,
                Some(Arc::from(base_text.text())),
                cx,
            )
        })
    };

    let unstaged_update = start_recalculation(&unstaged_diff, cx).await;
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(viewer.downgrade().into(), filter, cx);
    });
    let uncommitted_update = start_recalculation(&uncommitted_diff, cx).await;
    cx.run_until_parked();
    let unstaged_range = unstaged_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(unstaged_update, None, true, cx)
    });
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(uncommitted_update, unstaged_range, true, cx)
    });
    cx.run_until_parked();

    let (_, selections) = hunk_selections_for(&uncommitted_diff, &buffer, filter, cx);
    assert_eq!(
        selections.len(),
        1,
        "expected the visible hunk so Stage cannot pass on an empty selection"
    );
    project
        .update(cx, |project, cx| {
            project.stage_hunk_selections(buffer.clone(), unstaged_diff.clone(), selections, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        index_text_of(&fs, "a.txt").as_deref(),
        Some(index),
        "staging a hunk whose only difference is hidden whitespace must not change the index"
    );
}

/// The repository skips a queued index write of a file when a later write of the same file replaces
/// it. The skipped write resolves with the later write's outcome, so a caller waiting on it learns
/// whether its change reached the index.
#[gpui::test]
async fn test_superseded_index_write_resolves_with_the_later_outcome(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let committed_contents = "zero\none\ntwo\nthree\nfour\nfive\n";
    let file_contents = "one\nTWO\nthree\nFOUR\nfive\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents,
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let hunk_ranges = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .map(|hunk| hunk.buffer_range)
            .collect::<Vec<_>>()
    });
    assert_eq!(hunk_ranges.len(), 3);
    let stage = |range: Range<Anchor>, cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
    };

    let first = stage(hunk_ranges[0].clone(), cx);
    let second = stage(hunk_ranges[2].clone(), cx);
    cx.run_until_parked();
    first.await.expect("the later write succeeded");
    second.await.expect("the write succeeded");

    fs.set_error_message_for_index_write(
        path!("/dir/.git").as_ref(),
        Some("index.lock exists".to_string()),
    );
    let first = stage(hunk_ranges[1].clone(), cx);
    let second = project.update(cx, |project, cx| {
        project.unstage_uncommitted_hunks(
            buffer.clone(),
            uncommitted_diff.clone(),
            vec![hunk_ranges[2].clone()],
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(
        first.await.map_err(|error| error.to_string()),
        Err("index.lock exists".to_string()),
        "the write replaced by a failed one reports that failure"
    );
    assert_eq!(
        second.await.map_err(|error| error.to_string()),
        Err("index.lock exists".to_string())
    );
    assert_eq!(
        fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            state
                .index_contents
                .get(&repo_path("file.txt"))
                .map(|content| String::from_utf8_lossy(content).into_owned())
        })
        .unwrap()
        .as_deref(),
        Some("one\ntwo\nthree\nFOUR\nfive\n"),
        "only the first two writes reached the index"
    );
}

/// A write that fails while a later write of the same file waits behind it leaves the pending edits
/// alone: the later write carries them, so its outcome is the failed write's too, and an operation
/// made before Git reads the index back still builds on every edit made so far.
#[gpui::test]
async fn test_failed_index_write_keeps_the_edits_of_a_queued_later_write(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let committed_contents = "zero\none\ntwo\nthree\nfour\nfive\n";
    let file_contents = "one\nTWO\nthree\nFOUR\nfive\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents,
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let hunk_ranges = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .map(|hunk| hunk.buffer_range)
            .collect::<Vec<_>>()
    });
    assert_eq!(hunk_ranges.len(), 3);
    let stage = |range: Range<Anchor>, cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
    };
    let (first_write_result, first_write_outcome) = oneshot::channel();
    let (second_write_result, second_write_outcome) = oneshot::channel();
    fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
        let mut outcomes = state.scripted_index_write_outcomes.lock();
        outcomes.push_back(first_write_outcome);
        outcomes.push_back(second_write_outcome);
    })
    .unwrap();

    let first = stage(hunk_ranges[0].clone(), cx);
    cx.run_until_parked();
    let second = stage(hunk_ranges[1].clone(), cx);
    cx.run_until_parked();
    first_write_result
        .send(Err("index.lock exists".to_string()))
        .unwrap();
    cx.run_until_parked();
    let third = stage(hunk_ranges[2].clone(), cx);
    cx.run_until_parked();
    second_write_result.send(Ok(())).unwrap();
    cx.run_until_parked();

    assert_eq!(
        first.await.map_err(|error| error.to_string()),
        Ok(()),
        "the second write wrote the first write's edits"
    );
    second.await.expect("the second write succeeded");
    third.await.expect("the third write succeeded");
    assert_eq!(
        fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            state
                .index_contents
                .get(&repo_path("file.txt"))
                .map(|content| String::from_utf8_lossy(content).into_owned())
        })
        .unwrap()
        .as_deref(),
        Some(file_contents),
        "all three hunks are staged"
    );
}

/// A failed stage takes a queued later write's outcome only while that write still carries the
/// stage: once the hunk is unstaged meanwhile, the later write leaves it out of the index, so the
/// stage reports its failure and Stage and Next does not move past a hunk that is still unstaged.
#[gpui::test]
async fn test_failed_stage_replaced_by_a_queued_unstage_reports_its_failure(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let committed_contents = "zero\none\ntwo\nthree\nfour\nfive\n";
    let file_contents = "one\nTWO\nthree\nFOUR\nfive\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents,
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let two_hunk = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .nth(1)
            .map(|hunk| hunk.buffer_range)
            .unwrap()
    });
    let (stage_write_result, stage_write_outcome) = oneshot::channel();
    let (unstage_write_result, unstage_write_outcome) = oneshot::channel();
    fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
        let mut outcomes = state.scripted_index_write_outcomes.lock();
        outcomes.push_back(stage_write_outcome);
        outcomes.push_back(unstage_write_outcome);
    })
    .unwrap();

    let stage = project.update(cx, |project, cx| {
        let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
        project.stage_hunks(buffer.clone(), unstaged_diff, vec![two_hunk.clone()], cx)
    });
    cx.run_until_parked();
    let unstage = project.update(cx, |project, cx| {
        project.unstage_uncommitted_hunks(
            buffer.clone(),
            uncommitted_diff.clone(),
            vec![two_hunk.clone()],
            cx,
        )
    });
    cx.run_until_parked();
    stage_write_result
        .send(Err("index.lock exists".to_string()))
        .unwrap();
    cx.run_until_parked();
    unstage_write_result.send(Ok(())).unwrap();
    cx.run_until_parked();

    assert_eq!(
        stage.await.map_err(|error| error.to_string()),
        Err("index.lock exists".to_string()),
        "the stage failed and the unstage replaced it"
    );
    unstage.await.expect("the unstage succeeded");
    assert_eq!(
        fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            state
                .index_contents
                .get(&repo_path("file.txt"))
                .map(|content| String::from_utf8_lossy(content).into_owned())
        })
        .unwrap()
        .as_deref(),
        Some(committed_contents),
        "TWO is not staged"
    );
}

/// Stage and Next waits for the write of the hunk it staged. When Git skips
/// that write for a later one, the stage takes the later write's outcome as
/// long as the later write still stages that hunk, even if an unstage of
/// another hunk meanwhile replaced an edit the skipped write also carried.
#[gpui::test]
async fn test_skipped_stage_takes_the_outcome_of_a_later_write_that_unstaged_another_hunk(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let committed_contents = "zero\none\ntwo\nthree\nfour\nfive\n";
    let file_contents = "one\nTWO\nthree\nFOUR\nfive\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents,
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let hunk_ranges = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .map(|hunk| hunk.buffer_range)
            .collect::<Vec<_>>()
    });
    assert_eq!(hunk_ranges.len(), 3);
    let (two_hunk, four_hunk) = (hunk_ranges[1].clone(), hunk_ranges[2].clone());
    let stage = |range: Range<Anchor>, cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
    };
    let (running_write_result, running_write_outcome) = oneshot::channel();
    let (last_write_result, last_write_outcome) = oneshot::channel();
    fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
        let mut outcomes = state.scripted_index_write_outcomes.lock();
        outcomes.push_back(running_write_outcome);
        outcomes.push_back(last_write_outcome);
    })
    .unwrap();

    let stage_two = stage(two_hunk.clone(), cx);
    cx.run_until_parked();
    let stage_four = stage(four_hunk, cx);
    cx.run_until_parked();
    let unstage_two = project.update(cx, |project, cx| {
        project.unstage_uncommitted_hunks(
            buffer.clone(),
            uncommitted_diff.clone(),
            vec![two_hunk],
            cx,
        )
    });
    cx.run_until_parked();
    running_write_result.send(Ok(())).unwrap();
    cx.run_until_parked();
    last_write_result.send(Ok(())).unwrap();
    cx.run_until_parked();

    stage_two.await.expect("the running write staged TWO");
    assert_eq!(
        stage_four.await.map_err(|error| error.to_string()),
        Ok(()),
        "the last write staged FOUR in place of the skipped one"
    );
    unstage_two.await.expect("the last write unstaged TWO");
    assert_eq!(
        fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            state
                .index_contents
                .get(&repo_path("file.txt"))
                .map(|content| String::from_utf8_lossy(content).into_owned())
        })
        .unwrap()
        .as_deref(),
        Some("zero\none\ntwo\nthree\nFOUR\nfive\n"),
        "FOUR is staged and TWO is unstaged again"
    );
}

/// A failed stage that took a later write's outcome reports success only if
/// the write Git ran in the end still staged its hunk. Staging TWO fails while
/// staging FOUR waits; staging FOUR then fails while unstaging TWO waits, and
/// that write stages FOUR alone, so staging TWO reports its failure.
#[gpui::test]
async fn test_failed_stage_judged_by_the_write_that_ran_after_later_writes_failed(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let committed_contents = "zero\none\ntwo\nthree\nfour\nfive\n";
    let file_contents = "one\nTWO\nthree\nFOUR\nfive\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents,
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let hunk_ranges = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .map(|hunk| hunk.buffer_range)
            .collect::<Vec<_>>()
    });
    assert_eq!(hunk_ranges.len(), 3);
    let (two_hunk, four_hunk) = (hunk_ranges[1].clone(), hunk_ranges[2].clone());
    let stage = |range: Range<Anchor>, cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
    };
    let (stage_two_write_result, stage_two_write_outcome) = oneshot::channel();
    let (stage_four_write_result, stage_four_write_outcome) = oneshot::channel();
    let (unstage_two_write_result, unstage_two_write_outcome) = oneshot::channel();
    fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
        let mut outcomes = state.scripted_index_write_outcomes.lock();
        outcomes.push_back(stage_two_write_outcome);
        outcomes.push_back(stage_four_write_outcome);
        outcomes.push_back(unstage_two_write_outcome);
    })
    .unwrap();

    let stage_two = stage(two_hunk.clone(), cx);
    cx.run_until_parked();
    let stage_four = stage(four_hunk, cx);
    cx.run_until_parked();
    stage_two_write_result
        .send(Err("index.lock exists".to_string()))
        .unwrap();
    cx.run_until_parked();
    let unstage_two = project.update(cx, |project, cx| {
        project.unstage_uncommitted_hunks(
            buffer.clone(),
            uncommitted_diff.clone(),
            vec![two_hunk],
            cx,
        )
    });
    cx.run_until_parked();
    stage_four_write_result
        .send(Err("index.lock exists".to_string()))
        .unwrap();
    cx.run_until_parked();
    unstage_two_write_result.send(Ok(())).unwrap();
    cx.run_until_parked();

    assert_eq!(
        stage_two.await.map_err(|error| error.to_string()),
        Err("index.lock exists".to_string()),
        "the write that ran unstaged TWO"
    );
    assert_eq!(
        stage_four.await.map_err(|error| error.to_string()),
        Ok(()),
        "the write that ran staged FOUR"
    );
    unstage_two.await.expect("the unstage succeeded");
    assert_eq!(
        fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            state
                .index_contents
                .get(&repo_path("file.txt"))
                .map(|content| String::from_utf8_lossy(content).into_owned())
        })
        .unwrap()
        .as_deref(),
        Some("zero\none\ntwo\nthree\nFOUR\nfive\n"),
        "FOUR is staged and TWO is not"
    );
}

/// A failed stage is judged by what the write Git ran in the end wrote, even
/// when the write it waited for failed its own stage. Staging TWO fails while
/// staging FOUR waits; staging FOUR then fails while unstaging FOUR waits, and
/// that write stages TWO alone, so staging TWO succeeds and staging FOUR fails.
#[gpui::test]
async fn test_failed_stage_judged_by_the_write_that_ran_after_the_write_it_waited_for_failed(
    cx: &mut gpui::TestAppContext,
) {
    init_test(cx);

    let committed_contents = "zero\none\ntwo\nthree\nfour\nfive\n";
    let file_contents = "one\nTWO\nthree\nFOUR\nfive\n";
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/dir",
        json!({
            ".git": {},
            "file.txt": file_contents,
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/dir/.git").as_ref(),
        &[("file.txt", committed_contents.to_string())],
    );
    let project = Project::test(fs.clone(), ["/dir".as_ref()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/dir/file.txt", cx)
        })
        .await
        .unwrap();
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let uncommitted_diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let hunk_ranges = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(&snapshot)
            .map(|hunk| hunk.buffer_range)
            .collect::<Vec<_>>()
    });
    assert_eq!(hunk_ranges.len(), 3);
    let (two_hunk, four_hunk) = (hunk_ranges[1].clone(), hunk_ranges[2].clone());
    let stage = |range: Range<Anchor>, cx: &mut gpui::TestAppContext| {
        project.update(cx, |project, cx| {
            let unstaged_diff = uncommitted_diff.read(cx).secondary_diff().unwrap();
            project.stage_hunks(buffer.clone(), unstaged_diff, vec![range], cx)
        })
    };
    let (stage_two_write_result, stage_two_write_outcome) = oneshot::channel();
    let (stage_four_write_result, stage_four_write_outcome) = oneshot::channel();
    let (unstage_four_write_result, unstage_four_write_outcome) = oneshot::channel();
    fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
        let mut outcomes = state.scripted_index_write_outcomes.lock();
        outcomes.push_back(stage_two_write_outcome);
        outcomes.push_back(stage_four_write_outcome);
        outcomes.push_back(unstage_four_write_outcome);
    })
    .unwrap();

    let stage_two = stage(two_hunk, cx);
    cx.run_until_parked();
    let stage_four = stage(four_hunk.clone(), cx);
    cx.run_until_parked();
    stage_two_write_result
        .send(Err("index.lock exists".to_string()))
        .unwrap();
    cx.run_until_parked();
    let unstage_four = project.update(cx, |project, cx| {
        project.unstage_uncommitted_hunks(
            buffer.clone(),
            uncommitted_diff.clone(),
            vec![four_hunk],
            cx,
        )
    });
    cx.run_until_parked();
    stage_four_write_result
        .send(Err("index.lock exists".to_string()))
        .unwrap();
    cx.run_until_parked();
    unstage_four_write_result.send(Ok(())).unwrap();
    cx.run_until_parked();

    assert_eq!(
        stage_two.await.map_err(|error| error.to_string()),
        Ok(()),
        "the write that ran staged TWO"
    );
    assert_eq!(
        stage_four.await.map_err(|error| error.to_string()),
        Err("index.lock exists".to_string()),
        "the write that ran unstaged FOUR"
    );
    unstage_four.await.expect("the unstage succeeded");
    assert_eq!(
        fs.with_git_state(path!("/dir/.git").as_ref(), false, |state| {
            state
                .index_contents
                .get(&repo_path("file.txt"))
                .map(|content| String::from_utf8_lossy(content).into_owned())
        })
        .unwrap()
        .as_deref(),
        Some("zero\none\nTWO\nthree\nfour\nfive\n"),
        "TWO is staged and FOUR is not"
    );
}
