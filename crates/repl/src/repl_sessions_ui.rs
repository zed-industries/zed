use editor::Editor;
use gpui::{
    AnyElement, App, Entity, EventEmitter, FocusHandle, Focusable, Subscription, TaskExt, actions,
    prelude::*,
};
use language::{Buffer, BufferEvent};
use project::{Project, trusted_worktrees::TrustedWorktrees};
use ui::{ButtonLike, ElevationIndex, KeyBinding, prelude::*};
use util::ResultExt as _;
use workspace::item::ItemEvent;
use workspace::{Workspace, item::Item};

use crate::jupyter_settings::JupyterSettings;
use crate::repl_store::{KernelLocation, ReplStore};

fn python_kernel_location(buffer: &Buffer, cx: &App) -> Option<KernelLocation> {
    if buffer.language()?.name() != "Python" {
        return None;
    }
    crate::repl_editor::kernel_location_for_buffer(buffer, cx)
}

fn refresh_python_kernelspecs(location: KernelLocation, project: &Entity<Project>, cx: &mut App) {
    let store = ReplStore::global(cx);
    store.update(cx, |store, cx| {
        store
            .refresh_python_kernelspecs(location, project, cx)
            .detach_and_log_err(cx);
    });
}

actions!(
    repl,
    [
        /// Runs the current cell and advances to the next one.
        Run,
        /// Runs the current cell without advancing.
        RunInPlace,
        /// Clears all outputs in the REPL.
        ClearOutputs,
        /// Clears the output of the cell at the current cursor position.
        ClearCurrentOutput,
        /// Opens the REPL sessions panel.
        Sessions,
        /// Interrupts the currently running kernel.
        Interrupt,
        /// Shuts down the current kernel.
        Shutdown,
        /// Restarts the current kernel.
        Restart,
        /// Refreshes the list of available kernelspecs.
        RefreshKernelspecs
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _cx: &mut Context<Workspace>| {
            workspace.register_action(|workspace, _: &Sessions, window, cx| {
                let existing = workspace
                    .active_pane()
                    .read(cx)
                    .items()
                    .find_map(|item| item.downcast::<ReplSessionsPage>());

                if let Some(existing) = existing {
                    workspace.activate_item(&existing, true, true, window, cx);
                } else {
                    let repl_sessions_page = ReplSessionsPage::new(window, cx);
                    workspace.add_item_to_active_pane(
                        Box::new(repl_sessions_page),
                        None,
                        true,
                        window,
                        cx,
                    )
                }
            });

            workspace.register_action(|_workspace, _: &RefreshKernelspecs, _, cx| {
                let store = ReplStore::global(cx);
                store.update(cx, |store, cx| {
                    store.refresh_kernelspecs(cx).detach();
                });
            });
        },
    )
    .detach();

    cx.observe_new(
        move |editor: &mut Editor, window, cx: &mut Context<Editor>| {
            let Some(window) = window else {
                return;
            };

            if !editor.use_modal_editing() || !editor.buffer().read(cx).is_singleton() {
                return;
            }

            cx.defer_in(window, |editor, _window, cx| {
                let project = editor.project().cloned();

                let is_valid_project = project
                    .as_ref()
                    .map(|project| {
                        let p = project.read(cx);
                        !p.is_via_collab()
                    })
                    .unwrap_or(false);

                if !is_valid_project {
                    return;
                }

                let buffer = editor.buffer().read(cx).as_singleton();

                let editor_handle = cx.entity().downgrade();

                // Subscribe to the buffer's `LanguageChanged` events so remote projects,
                // where language detection can complete after the editor is observed,
                // still trigger a kernelspec refresh. Without this the REPL UI stays
                // hidden until something else populates the global kernel list.
                if let Some((buffer, project)) = buffer.zip(project) {
                    let mut last_location = python_kernel_location(buffer.read(cx), cx);
                    if let Some(location) = last_location.clone() {
                        refresh_python_kernelspecs(location, &project, cx);
                    }

                    if project.read(cx).is_local()
                        && let Some(trust) = TrustedWorktrees::try_get_global(cx)
                    {
                        cx.subscribe(&trust, |editor, _, event, cx| {
                            let Some(project) = editor.project() else {
                                return;
                            };
                            let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                                return;
                            };
                            let Some(location) = python_kernel_location(buffer.read(cx), cx) else {
                                return;
                            };
                            ReplStore::global(cx).update(cx, |store, cx| {
                                store.refresh_python_kernelspecs_after_trust(
                                    location, project, event, cx,
                                );
                            });
                        })
                        .detach();
                    }

                    cx.subscribe(&buffer, move |_editor, buffer, event, cx| {
                        let language_changed = match event {
                            BufferEvent::LanguageChanged(_) => true,
                            BufferEvent::FileHandleChanged => false,
                            _ => return,
                        };
                        let location = python_kernel_location(buffer.read(cx), cx);
                        // Saving can update the file handle without changing the kernel directory.
                        if (language_changed || location != last_location)
                            && let Some(location) = location.clone()
                        {
                            refresh_python_kernelspecs(location, &project, cx);
                        }
                        last_location = location;
                    })
                    .detach();
                }

                editor
                    .register_action({
                        let editor_handle = editor_handle.clone();
                        move |_: &Run, window, cx| {
                            if !JupyterSettings::enabled(cx) {
                                return;
                            }

                            crate::run(editor_handle.clone(), true, window, cx).log_err();
                        }
                    })
                    .detach();

                editor
                    .register_action({
                        move |_: &RunInPlace, window, cx| {
                            if !JupyterSettings::enabled(cx) {
                                return;
                            }

                            crate::run(editor_handle.clone(), false, window, cx).log_err();
                        }
                    })
                    .detach();
            });
        },
    )
    .detach();
}

pub struct ReplSessionsPage {
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ReplSessionsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Workspace>) -> Entity<Self> {
        cx.new(|cx| {
            let focus_handle = cx.focus_handle();

            let subscriptions = vec![
                cx.on_focus_in(&focus_handle, window, |_this, _window, cx| cx.notify()),
                cx.on_focus_out(&focus_handle, window, |_this, _event, _window, cx| {
                    cx.notify()
                }),
            ];

            Self {
                focus_handle,
                _subscriptions: subscriptions,
            }
        })
    }
}

impl EventEmitter<ItemEvent> for ReplSessionsPage {}

impl Focusable for ReplSessionsPage {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ReplSessionsPage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "REPL Sessions".into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("REPL Session Started")
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(workspace::item::ItemEvent)) {
        f(*event)
    }
}

impl Render for ReplSessionsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = ReplStore::global(cx);

        let (kernel_specifications, sessions) = store.update(cx, |store, cx| {
            store.ensure_kernelspecs(cx);
            (
                store
                    .pure_jupyter_kernel_specifications()
                    .cloned()
                    .collect::<Vec<_>>(),
                store.sessions().cloned().collect::<Vec<_>>(),
            )
        });

        // When there are no kernel specifications, show a link to the Zed docs explaining how to
        // install kernels. It can be assumed they don't have a running kernel if we have no
        // specifications.
        if kernel_specifications.is_empty() {
            let instructions = "To start interactively running code in your editor, you need to install and configure Jupyter kernels.";

            return ReplSessionsContainer::new("No Jupyter Kernels Available")
                .child(Label::new(instructions))
                .child(
                    h_flex().w_full().p_4().justify_center().gap_2().child(
                        ButtonLike::new("install-kernels")
                            .style(ButtonStyle::Filled)
                            .size(ButtonSize::Large)
                            .layer(ElevationIndex::ModalSurface)
                            .child(Label::new("Install Kernels"))
                            .on_click(move |_, _, cx| {
                                cx.open_url(
                                    "https://zed.dev/docs/repl#language-specific-instructions",
                                )
                            }),
                    ),
                );
        }

        // When there are no sessions, show the command to run code in an editor
        if sessions.is_empty() {
            let instructions = "To run code in a Jupyter kernel, select some code and use the 'repl::Run' command.";

            return ReplSessionsContainer::new("No Jupyter Kernel Sessions").child(
                v_flex()
                    .child(Label::new(instructions))
                    .child(KeyBinding::for_action(&Run, cx)),
            );
        }

        ReplSessionsContainer::new("Jupyter Kernel Sessions").children(sessions)
    }
}

#[derive(IntoElement)]
struct ReplSessionsContainer {
    title: SharedString,
    children: Vec<AnyElement>,
}

impl ReplSessionsContainer {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            children: Vec::new(),
        }
    }
}

impl ParentElement for ReplSessionsContainer {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements)
    }
}

impl RenderOnce for ReplSessionsContainer {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        v_flex()
            .p_4()
            .gap_2()
            .size_full()
            .child(Label::new(self.title).size(LabelSize::Large))
            .children(self.children)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use async_trait::async_trait;
    use collections::HashMap;
    use editor::EditorMode;
    use gpui::TestAppContext;
    use language::{
        Language, LanguageConfig, LanguageMatcher, LanguageName, ManifestName, Toolchain,
        ToolchainList, ToolchainLister, ToolchainMetadata,
    };
    use multi_buffer::MultiBuffer;
    use task::ShellKind;
    use util::path;

    pub(crate) struct TestPythonToolchainLister {
        path: SharedString,
        calls: AtomicUsize,
    }

    impl TestPythonToolchainLister {
        pub(crate) fn new(path: &'static str) -> Self {
            Self {
                path: SharedString::new_static(path),
                calls: AtomicUsize::new(0),
            }
        }

        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl ToolchainLister for TestPythonToolchainLister {
        async fn list(
            &self,
            _worktree_root: PathBuf,
            _subroot_relative_path: Arc<util::rel_path::RelPath>,
            _project_env: Option<HashMap<String, String>>,
        ) -> ToolchainList {
            self.calls.fetch_add(1, Ordering::Relaxed);
            ToolchainList {
                toolchains: vec![Toolchain {
                    name: SharedString::new_static("Test Python"),
                    path: self.path.clone(),
                    language_name: LanguageName::new_static("Python"),
                    as_json: serde_json::Value::Null,
                }],
                ..Default::default()
            }
        }

        async fn resolve(
            &self,
            _path: PathBuf,
            _project_env: Option<HashMap<String, String>>,
        ) -> anyhow::Result<Toolchain> {
            anyhow::bail!("not implemented")
        }

        fn activation_script(
            &self,
            _toolchain: &Toolchain,
            _shell: ShellKind,
            _cx: &App,
        ) -> futures::future::BoxFuture<'static, Vec<String>> {
            Box::pin(async { Vec::new() })
        }

        fn meta(&self) -> ToolchainMetadata {
            ToolchainMetadata {
                term: SharedString::new_static("Python"),
                manifest_name: ManifestName::from(SharedString::new_static("pyproject.toml")),
            }
        }
    }

    #[gpui::test]
    async fn test_refreshes_python_kernelspecs_when_buffer_language_changes(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let fs = project::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                "main.txt": "print('hi')",
                "src": {},
            }),
        )
        .await;

        let project = project::Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let lister = Arc::new(TestPythonToolchainLister::new("/test/python"));
        let python = Arc::new(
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
                None,
            )
            .with_manifest(Some(ManifestName::from(SharedString::new_static(
                "pyproject.toml",
            ))))
            .with_toolchain_lister(Some(lister.clone())),
        );
        project.read_with(cx, |project, _cx| {
            project.languages().add(python.clone());
        });

        cx.update(|cx| crate::init(fs, cx));

        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/project/main.txt"), cx)
            })
            .await
            .expect("failed to open buffer");

        let location = buffer
            .read_with(cx, crate::repl_editor::kernel_location_for_buffer)
            .expect("buffer should have a kernel location");

        cx.add_window(|window, cx| {
            let multi_buffer = MultiBuffer::build_from_buffer(buffer.clone(), cx);
            Editor::new(
                EditorMode::full(),
                multi_buffer,
                Some(project.clone()),
                window,
                cx,
            )
        });
        cx.run_until_parked();

        let store = cx.update(|cx| ReplStore::global(cx));
        assert!(!cx.update(|cx| store.read(cx).has_python_kernelspecs(&location)));

        buffer.update(cx, |buffer, cx| {
            buffer.set_language(Some(python), cx);
        });
        cx.run_until_parked();

        assert!(cx.update(|cx| store.read(cx).has_python_kernelspecs(&location)));

        let calls_after_discovery = lister.calls();
        assert!(calls_after_discovery > 0);
        for text in ["# first save\n", "# second save\n"] {
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, text)], None, cx);
            });
            project
                .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
                .await
                .unwrap();
            cx.run_until_parked();
        }
        assert_eq!(
            lister.calls(),
            calls_after_discovery,
            "saving in the same directory should not rediscover Python toolchains"
        );

        project
            .update(cx, |project, cx| {
                project.save_buffer_as(
                    buffer.clone(),
                    project::ProjectPath {
                        worktree_id: location.worktree_id,
                        path: util::rel_path::RelPath::new_test("src/main.py")
                            .into_owned()
                            .into(),
                    },
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let moved = buffer
            .read_with(cx, crate::repl_editor::kernel_location_for_buffer)
            .unwrap();
        assert_ne!(moved, location);
        assert!(cx.update(|cx| store.read(cx).has_python_kernelspecs(&moved)));
    }

    #[gpui::test]
    async fn test_review_single_file_environment(cx: &mut TestAppContext) {
        cx.update(|cx| settings::init(cx));
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let file = root.join("main.py");
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(root, serde_json::json!({"main.py": "print(42)"}))
            .await;
        let project = project::Project::test(fs, [file.as_path()], cx).await;
        let id = project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap();
            assert!(worktree.read(cx).is_single_file());
            worktree.read(cx).id()
        });
        let directory = cx
            .update(|cx| crate::kernels::worktree_working_directory(&project, id, cx))
            .unwrap();
        assert_eq!(directory.as_ref(), root);
        let result = cx
            .update(|cx| {
                crate::kernels::local_kernel_environment(&project, Some(id), &directory, cx)
            })
            .unwrap()
            .await;
        assert!(
            result.is_some(),
            "a standalone Python file should resolve its parent's environment"
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn test_review_mixed_trust_kernel_availability(cx: &mut TestAppContext) {
        assert_kernel_available_after_trust(cx, false).await;
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn test_trust_granted_during_kernel_discovery(cx: &mut TestAppContext) {
        assert_kernel_available_after_trust(cx, true).await;
    }

    #[cfg(unix)]
    async fn assert_kernel_available_after_trust(
        cx: &mut TestAppContext,
        discovery_in_progress: bool,
    ) {
        use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};

        let directory = tempfile::tempdir().unwrap();
        let trusted = directory.path().join("trusted");
        let restricted = directory.path().join("restricted");
        for path in [&trusted, &restricted] {
            std::fs::create_dir(path).unwrap();
        }
        cx.update(|cx| {
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            trusted_worktrees::init(
                [(None, [trusted.clone()].into_iter().collect())]
                    .into_iter()
                    .collect(),
                cx,
            );
        });
        cx.executor().allow_parking();
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            directory.path(),
            serde_json::json!({
                "trusted": {},
                "restricted": {"main.py": "print(42)", "other.py": "print(21)"},
            }),
        )
        .await;
        let project = project::Project::test_with_worktree_trust(
            fs.clone(),
            [trusted.as_path(), restricted.as_path()],
            cx,
        )
        .await;
        let lister = Arc::new(TestPythonToolchainLister::new("/usr/bin/true"));
        let python = Arc::new(
            Language::new(
                LanguageConfig {
                    name: "Python".into(),
                    ..Default::default()
                },
                None,
            )
            .with_manifest(Some(ManifestName::from(SharedString::new_static(
                "pyproject.toml",
            ))))
            .with_toolchain_lister(Some(lister.clone())),
        );
        let (trusted_id, restricted_id, store) = project.read_with(cx, |project, cx| {
            project.languages().add(python.clone());
            let worktree_id = |path: &std::path::Path| {
                project
                    .worktrees(cx)
                    .find(|tree| tree.read(cx).abs_path().as_ref() == path)
                    .unwrap()
                    .read(cx)
                    .id()
            };
            (
                worktree_id(&trusted),
                worktree_id(&restricted),
                project.worktree_store(),
            )
        });
        let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).unwrap());
        trust.update(cx, |trust, cx| {
            assert!(trust.require_trust(&store, trusted_id, cx));
            assert!(!trust.require_trust(&store, restricted_id, cx));
        });
        let specs = cx
            .update(|cx| {
                let trust =
                    crate::kernels::PythonKernelTrust::for_worktree(&project, trusted_id, cx);
                crate::kernels::python_env_kernel_specifications(
                    &project, trusted_id, None, trust, cx,
                )
            })
            .await
            .unwrap();
        assert_eq!(specs.len(), 1);
        assert!(
            specs[0].has_ipykernel(),
            "a restricted sibling must not hide an available kernel"
        );
        let specs = cx
            .update(|cx| {
                let trust =
                    crate::kernels::PythonKernelTrust::for_worktree(&project, restricted_id, cx);
                crate::kernels::python_env_kernel_specifications(
                    &project,
                    restricted_id,
                    None,
                    trust,
                    cx,
                )
            })
            .await
            .unwrap();
        assert_eq!(specs.len(), 1);
        assert!(!specs[0].has_ipykernel());
        assert!(
            !specs[0].needs_ipykernel_install(),
            "skipping the check should not trigger installation"
        );

        cx.update(|cx| crate::init(fs, cx));
        let location = KernelLocation {
            worktree_id: restricted_id,
            working_directory: Some(restricted.clone()),
        };
        for file in ["main.py", "other.py"] {
            let buffer = project
                .update(cx, |project, cx| {
                    project.open_local_buffer(restricted.join(file), cx)
                })
                .await
                .unwrap();
            buffer.update(cx, |buffer, cx| {
                buffer.set_language(Some(python.clone()), cx)
            });
            assert_eq!(
                buffer.read_with(cx, crate::repl_editor::kernel_location_for_buffer),
                Some(location.clone())
            );
            cx.add_window(|window, cx| {
                let multi_buffer = MultiBuffer::build_from_buffer(buffer, cx);
                Editor::new(
                    EditorMode::full(),
                    multi_buffer,
                    Some(project.clone()),
                    window,
                    cx,
                )
            });
        }
        cx.run_until_parked();
        let repl_store = cx.update(|cx| ReplStore::global(cx));
        cx.condition(&repl_store, |store, _cx| {
            store.has_python_kernelspecs(&location)
        })
        .await;
        assert!(repl_store.read_with(cx, |store, cx| {
            store
                .active_kernelspec(&location, Some(python.clone()), cx)
                .is_none()
        }));
        let calls_while_restricted = lister.calls();
        cx.update(|cx| {
            if discovery_in_progress {
                // Start under restricted mode but grant trust before the discovery task can finish.
                ReplStore::global(cx).update(cx, |store, cx| {
                    store
                        .refresh_python_kernelspecs(location.clone(), &project, cx)
                        .detach_and_log_err(cx);
                });
            }
            trust.update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(restricted_id)].into_iter().collect(),
                    cx,
                );
            });
        });
        cx.condition(&repl_store, |store, cx| {
            store
                .active_kernelspec(&location, Some(python.clone()), cx)
                .is_some_and(|spec| spec.has_ipykernel())
        })
        .await;
        assert_eq!(
            lister.calls(),
            calls_while_restricted + usize::from(discovery_in_progress) + 1,
            "two open editors should share one discovery after the grant"
        );
    }
}
