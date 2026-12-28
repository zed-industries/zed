use anyhow::anyhow;
use commit_modal::CommitModal;
use editor::{Editor, actions::DiffClipboardWithSelectionData};

use workspace::{Toast, notifications::NotificationId};

mod blame_ui;
pub mod clone;
mod clone_suggestions;

use git::{
    GitHostingProvider, GitHostingProviderRegistry, Oid, normalize_branch_name,
    repository::{Branch, CommitDetails, Upstream, UpstreamTracking, UpstreamTrackingStatus},
    status::{FileStatus, StatusCode, UnmergedStatus, UnmergedStatusCode},
};
use git_hosting_providers::{
    repository_search_enabled, repository_search_override, repository_search_providers,
    toggle_repository_search_provider,
};
use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    KeyContext, SharedString, Subscription, Task, WeakEntity, Window,
};
use http_client::HttpClient;
use itertools::Itertools as _;
use menu::{Cancel, Confirm};
use notifications::status_toast::StatusToast;
use picker::{Picker, PickerDelegate};
use project::{
    Fs,
    git_store::{
        Repository,
        diff_buffer_list::{DiffBase, DiffBufferList},
    },
    project_settings::ProjectSettings,
};
use project_diff::ProjectDiff;
use settings::{Settings as _, SettingsStore, update_settings_file_with_completion};
use time::OffsetDateTime;
use ui::{
    ButtonLike, CommonAnimationExt, ContextMenu, ElevationIndex, Indicator, ListItem,
    ListItemSpacing, PopoverMenu, PopoverMenuHandle, TintColor, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    ModalView, Workspace,
    notifications::{DetachAndPromptErr, NotifyTaskExt},
};

use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
    time::Duration,
};

use crate::{
    commit_view::CommitView,
    git_panel::{GitPanel, GitStatusEntry, RemoteOperationKind},
    solo_diff_view::SoloDiffView,
    text_diff_view::TextDiffView,
};

pub mod branch_diff;
pub mod branch_picker;
mod commit_context_menu;
mod commit_modal;
pub mod commit_tooltip;
pub mod commit_view;
mod conflict_view;
mod diff_multibuffer;
pub mod git_graph;
pub mod git_panel;
mod git_panel_settings;
pub mod git_picker;
mod git_runtime_diagnostics;
mod git_timestamp;
pub mod multi_diff_view;
pub mod picker_prompt;
pub mod project_diff;
pub(crate) mod remote_output;
pub mod repository_selector;
pub mod solo_diff_view;
pub mod staged_diff;
pub mod stash_picker;
pub mod text_diff_view;
pub mod unstaged_diff;

pub use blame_ui::GitBlameStatus;
pub use conflict_view::MergeConflictIndicator;

pub fn init(cx: &mut App) {
    editor::set_blame_renderer(blame_ui::GitBlameRenderer, cx);
    commit_view::init(cx);
    git_graph::init(cx);

    git_ui_core::set_branch_picker_builder(
        |workspace, repository, window, cx| {
            let picker = git_picker::popover(
                workspace,
                repository,
                git_picker::GitPickerTab::Branches,
                gpui::rems(34.),
                window,
                cx,
            );
            cx.new(|cx| git_ui_core::GitPickerPopover::new(picker, cx))
        },
        cx,
    );

    git_ui_core::set_file_history_opener(
        |workspace, project_path, window, cx| {
            let Some((repo_id, log_source)) =
                git_graph::resolve_file_history_target_from_project_path(
                    workspace,
                    project_path,
                    cx,
                )
            else {
                return;
            };
            let git_store = workspace.project().read(cx).git_store().clone();
            git_graph::open_or_reuse_graph(
                workspace, repo_id, git_store, log_source, None, window, cx,
            );
        },
        cx,
    );

    cx.observe_new(|editor: &mut Editor, _, cx| {
        conflict_view::register_editor(editor, editor.buffer().clone(), cx);
    })
    .detach();

    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        ProjectDiff::register(workspace, cx);
        staged_diff::StagedDiff::register(workspace, cx);
        unstaged_diff::UnstagedDiff::register(workspace, cx);
        branch_diff::BranchDiff::register(workspace, cx);
        CommitModal::register(workspace);
        git_panel::register(workspace);
        repository_selector::register(workspace);
        git_picker::register(workspace);

        workspace.register_action(
            |workspace, action: &zed_actions::CreateWorktree, window, cx| {
                git_ui_core::worktree_service::handle_create_worktree(
                    workspace, action, window, None, cx,
                );
            },
        );
        workspace.register_action(
            |workspace, action: &zed_actions::SwitchWorktree, window, cx| {
                git_ui_core::worktree_service::handle_switch_worktree(
                    workspace, action, window, None, cx,
                );
            },
        );

        workspace.register_action(|workspace, _: &zed_actions::git::Worktree, window, cx| {
            let focused_dock = workspace.focused_dock_position(window, cx);
            let project = workspace.project().clone();
            let workspace_handle = workspace.weak_handle();
            workspace.toggle_modal(window, cx, |window, cx| {
                git_ui_core::worktree_picker::WorktreePicker::new_modal(
                    project,
                    workspace_handle,
                    focused_dock,
                    window,
                    cx,
                )
            });
        });

        workspace.register_action(
            |workspace, action: &zed_actions::OpenWorktreeInNewWindow, window, cx| {
                git_ui_core::worktree_picker::open_worktree_paths_in_new_window(
                    workspace,
                    vec![action.path.clone()],
                    window,
                    cx,
                );
            },
        );

        let project = workspace.project().read(cx);
        if project.is_read_only(cx) {
            return;
        }
        if !project.is_via_collab() {
            workspace.register_action(
                |workspace, _: &zed_actions::git::CreatePullRequest, window, cx| {
                    if let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.create_pull_request(window, cx);
                        });
                    }
                },
            );
            workspace.register_action(|workspace, _: &git::Fetch, window, cx| {
                let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.fetch(true, window, cx);
                });
            });
            workspace.register_action(|workspace, _: &git::FetchFrom, window, cx| {
                let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.fetch(false, window, cx);
                });
            });
            workspace.register_action(|workspace, _: &git::Push, window, cx| {
                let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.push(false, false, window, cx);
                });
            });
            workspace.register_action(|workspace, _: &git::PushTo, window, cx| {
                let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.push(false, true, window, cx);
                });
            });
            workspace.register_action(|workspace, _: &git::ForcePush, window, cx| {
                let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.push(true, false, window, cx);
                });
            });
            workspace.register_action(|workspace, _: &git::Pull, window, cx| {
                let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.pull(false, window, cx);
                });
            });
            workspace.register_action(|workspace, _: &git::PullRebase, window, cx| {
                let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.pull(true, window, cx);
                });
            });
        }
        workspace.register_action(|workspace, action: &git::StashAll, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.stash_all(action, window, cx);
            });
        });
        workspace.register_action(|workspace, action: &git::StashStaged, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.stash_staged(action, window, cx);
            });
        });
        workspace.register_action(|workspace, action: &git::StashTracked, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.stash_tracked(action, window, cx);
            });
        });
        workspace.register_action(|workspace, action: &git::StashPop, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.stash_pop(action, window, cx);
            });
        });
        workspace.register_action(|workspace, action: &git::StashApply, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.stash_apply(action, window, cx);
            });
        });
        workspace.register_action(|workspace, action: &git::StageAll, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.stage_all(action, window, cx);
            });
        });
        workspace.register_action(|workspace, action: &git::UnstageAll, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.unstage_all(action, window, cx);
            });
        });
        workspace.register_action(|workspace, _: &git::Uncommit, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.uncommit(window, cx);
            })
        });
        workspace.register_action(|workspace, _action: &git::Init, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.git_init(window, cx);
            });
        });
        workspace.register_action(|workspace, _action: &git::Clone, window, cx| {
            let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
                return;
            };
            let http_client = workspace.client().http_client();
            let fs = workspace.app_state().fs.clone();

            workspace.toggle_modal(window, cx, |window, cx| {
                GitCloneModal::show(panel, http_client, fs, window, cx)
            });
        });
        workspace.register_action(|workspace, _: &git::OpenModifiedFiles, window, cx| {
            open_modified_files(workspace, window, cx);
        });
        workspace.register_action_renderer(|div, workspace, _window, cx| {
            div.when_some(
                file_diff_entry(workspace, cx),
                |div, (entry, repository, diff_base)| {
                    let workspace = workspace.weak_handle();
                    div.on_action(move |_: &git::OpenFileDiff, window, cx| {
                        open_file_diff(
                            entry.clone(),
                            repository.clone(),
                            diff_base.clone(),
                            workspace.clone(),
                            window,
                            cx,
                        );
                    })
                },
            )
        });
        workspace.register_action(|workspace, _: &git::RenameBranch, window, cx| {
            rename_current_branch(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &git::CreateTagAtHead, window, cx| {
            create_tag_at_head(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &git::CopyBranchName, _, cx| {
            copy_branch_name(workspace, cx);
        });
        workspace.register_action(show_ref_picker);
        workspace.register_action(
            |workspace, action: &DiffClipboardWithSelectionData, window, cx| {
                if let Some(task) = TextDiffView::open(action, workspace, window, cx) {
                    task.detach();
                };
            },
        );
    })
    .detach();
}

fn open_file_diff(
    entry: GitStatusEntry,
    repository: Entity<Repository>,
    diff_base: DiffBase,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        SoloDiffView::open_or_focus(entry, repository, diff_base, workspace.clone(), window, cx)
            .detach_and_notify_err(workspace, window, cx);
    });
}

fn file_diff_entry(
    workspace: &Workspace,
    cx: &App,
) -> Option<(GitStatusEntry, Entity<Repository>, DiffBase)> {
    let project_path = workspace.active_item(cx)?.project_path(cx)?;

    workspace
        .project()
        .read(cx)
        .repositories(cx)
        .values()
        .find_map(|repository| {
            let repo_path = repository
                .read(cx)
                .project_path_to_repo_path(&project_path, cx)?;
            let status_entry = repository.read(cx).status_for_path(&repo_path)?;
            // Panel selection can point at a different section after switching
            // diff tabs, so prefer the active view's base.
            let diff_base = workspace
                .active_item_as::<SoloDiffView>(cx)
                .and_then(|solo_diff| {
                    solo_diff
                        .read(cx)
                        .diff_base_for_repo_path(repository, &repo_path, cx)
                })
                .or_else(|| {
                    let diff_list = workspace.active_item_as::<DiffBufferList>(cx)?;
                    let diff_list = diff_list.read(cx);
                    match diff_list.diff_base() {
                        diff_base @ (DiffBase::Head | DiffBase::Index | DiffBase::Staged) => {
                            Some(diff_base.clone())
                        }
                        // SoloDiffView does not load merge-base diffs.
                        DiffBase::Merge { .. } => None,
                    }
                })
                .unwrap_or(DiffBase::Head);
            Some((
                GitStatusEntry {
                    repo_path,
                    status: status_entry.status,
                    staging: status_entry.status.staging(),
                    diff_stat: status_entry.diff_stat,
                },
                repository.clone(),
                diff_base,
            ))
        })
}

fn open_modified_files(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
        return;
    };
    let modified_paths: Vec<_> = panel.update(cx, |panel, cx| {
        let Some(repo) = panel.active_repository.as_ref() else {
            return Vec::new();
        };
        let repo = repo.read(cx);
        repo.cached_status()
            .filter_map(|entry| {
                if entry.status.is_modified() {
                    repo.repo_path_to_project_path(&entry.repo_path, cx)
                } else {
                    None
                }
            })
            .collect()
    });
    for path in modified_paths {
        workspace.open_path(path, None, true, window, cx).detach();
    }
}

pub fn git_status_icon(status: FileStatus) -> impl IntoElement {
    GitStatusIcon::new(status)
}

struct RenameBranchModal {
    current_branch: SharedString,
    editor: Entity<Editor>,
    repo: Entity<Repository>,
    _editor_subscription: Subscription,
}

impl RenameBranchModal {
    fn new(
        current_branch: String,
        repo: Entity<Repository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(current_branch.clone(), window, cx);
            editor
        });
        let editor_subscription = cx.subscribe(&editor, |_, _, event, cx| {
            if let editor::EditorEvent::BufferEdited = event {
                cx.notify();
            }
        });
        Self {
            current_branch: current_branch.into(),
            editor,
            repo,
            _editor_subscription: editor_subscription,
        }
    }

    fn cancel(&mut self, _: &Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let new_name = normalize_branch_name(&self.editor.read(cx).text(cx));
        if new_name.is_empty() || new_name == self.current_branch.as_ref() {
            cx.emit(DismissEvent);
            return;
        }

        let repo = self.repo.clone();
        let current_branch = self.current_branch.to_string();
        cx.spawn(async move |_, cx| {
            match repo
                .update(cx, |repo, _| {
                    repo.rename_branch(current_branch, new_name.clone())
                })
                .await
            {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(error)) => Err(error),
                Err(_) => Err(anyhow!("Operation was canceled")),
            }
        })
        .detach_and_prompt_err("Failed to rename branch", window, cx, |_, _, _| None);
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for RenameBranchModal {}
impl ModalView for RenameBranchModal {}
impl Focusable for RenameBranchModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for RenameBranchModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let new_name = normalize_branch_name(&self.editor.read(cx).text(cx));
        v_flex()
            .key_context("RenameBranchModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_2(cx)
            .w(rems(34.))
            .child(
                h_flex()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .w_full()
                    .gap_1p5()
                    .child(Icon::new(IconName::GitBranch).size(IconSize::XSmall))
                    .child(
                        Headline::new(format!("Rename Branch ({})", self.current_branch))
                            .size(HeadlineSize::XSmall),
                    ),
            )
            .child(
                v_flex()
                    .px_3()
                    .pb_3()
                    .w_full()
                    .gap_2()
                    .child(self.editor.clone())
                    .child(
                        Label::new(new_name)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .single_line()
                            .truncate(),
                    ),
            )
    }
}

struct CreateTagModal {
    commit: Oid,
    at_head: bool,
    editor: Entity<Editor>,
    repo: Entity<Repository>,
    workspace: WeakEntity<Workspace>,
}

impl CreateTagModal {
    fn new(
        commit: Oid,
        at_head: bool,
        repo: Entity<Repository>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Tag name", window, cx);
            editor
        });
        Self {
            commit,
            at_head,
            editor,
            repo,
            workspace,
        }
    }

    fn tag_target_commit_label(&self) -> String {
        let short_sha = self.commit.display_short();

        if self.at_head {
            return format!("{short_sha} (HEAD)");
        }

        short_sha
    }

    fn cancel(&mut self, _: &Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let tag_name = self.editor.read(cx).text(cx).trim().to_string();
        if tag_name.is_empty() {
            return;
        }

        let repo = self.repo.clone();
        let commit = self.commit.to_string();
        let workspace = self.workspace.clone();
        let success_message = format!(
            "Created tag \"{tag_name}\" at {}",
            self.tag_target_commit_label()
        );
        cx.spawn(async move |_, cx| {
            repo.update(cx, |repo, _| repo.create_tag(tag_name, commit))
                .await??;

            workspace
                .update(cx, |workspace, cx| {
                    let toast = StatusToast::new(success_message, cx, |this, _| this);
                    workspace.toggle_status_toast(toast, cx);
                })
                .log_err();
            Ok(())
        })
        .detach_and_prompt_err("Failed to create tag", window, cx, |error, _, _| {
            Some(error.to_string())
        });
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for CreateTagModal {}
impl ModalView for CreateTagModal {}
impl Focusable for CreateTagModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for CreateTagModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = format!("Create Tag at {}", self.tag_target_commit_label());
        v_flex()
            .key_context("CreateTagModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_2(cx)
            .w(rems(34.))
            .child(
                h_flex()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .w_full()
                    .gap_1p5()
                    .child(Icon::new(IconName::GitCommit).size(IconSize::XSmall))
                    .child(Headline::new(title).size(HeadlineSize::XSmall)),
            )
            .child(div().px_3().pb_3().w_full().child(self.editor.clone()))
    }
}

fn rename_current_branch(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<git_panel::GitPanel>(cx) else {
        return;
    };
    let current_branch: Option<String> = panel.update(cx, |panel, cx| {
        let repo = panel.active_repository.as_ref()?;
        let repo = repo.read(cx);
        repo.branch.as_ref().map(|branch| branch.name().to_string())
    });

    let Some(current_branch_name) = current_branch else {
        return;
    };

    let repo = panel.read(cx).active_repository.clone();
    let Some(repo) = repo else {
        return;
    };

    workspace.toggle_modal(window, cx, |window, cx| {
        RenameBranchModal::new(current_branch_name, repo, window, cx)
    });
}

fn create_tag_at_head(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(repo) = workspace.project().read(cx).active_repository(cx) else {
        return;
    };
    let Some(commit) = repo
        .read(cx)
        .head_commit
        .as_ref()
        .and_then(|commit| Oid::try_from(commit.sha.as_ref()).ok())
    else {
        return;
    };
    create_tag_at_commit(commit, true, repo, workspace, window, cx);
}

pub(crate) fn create_tag_at_commit(
    commit: Oid,
    at_head: bool,
    repo: Entity<Repository>,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        CreateTagModal::new(commit, at_head, repo, workspace_handle, window, cx)
    });
}

fn copy_branch_name(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    let Some(panel) = workspace.panel::<GitPanel>(cx) else {
        return;
    };
    let branch_name = panel.update(cx, |panel, cx| {
        let repo = panel.active_repository.as_ref()?;
        let repo = repo.read(cx);
        repo.branch.as_ref().map(|branch| branch.name().to_string())
    });
    if let Some(name) = branch_name {
        cx.write_to_clipboard(ClipboardItem::new_string(name));
    }
}

struct RefPickerModal {
    editor: Entity<Editor>,
    repo: Entity<Repository>,
    workspace: WeakEntity<Workspace>,
    commit_details: Option<CommitDetails>,
    lookup_task: Option<Task<()>>,
    _editor_subscription: Subscription,
}

impl RefPickerModal {
    fn new(
        repo: Entity<Repository>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Enter git ref...", window, cx);
            editor
        });

        let _editor_subscription = cx.subscribe_in(
            &editor,
            window,
            |this, _editor, event: &editor::EditorEvent, window, cx| {
                if let editor::EditorEvent::BufferEdited = event {
                    this.lookup_commit_details(window, cx);
                }
            },
        );

        Self {
            editor,
            repo,
            workspace,
            commit_details: None,
            lookup_task: None,
            _editor_subscription,
        }
    }

    fn lookup_commit_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let git_ref = self.editor.read(cx).text(cx);
        let git_ref = git_ref.trim().to_string();

        if git_ref.is_empty() {
            self.commit_details = None;
            cx.notify();
            return;
        }

        let repo = self.repo.clone();
        self.lookup_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(300))
                .await;

            let show_result = repo
                .update(cx, |repo, _| repo.show(git_ref.clone()))
                .await
                .ok();

            if let Some(show_future) = show_result {
                if let Ok(details) = show_future {
                    this.update(cx, |this, cx| {
                        this.commit_details = Some(details);
                        cx.notify();
                    })
                    .ok();
                } else {
                    this.update(cx, |this, cx| {
                        this.commit_details = None;
                        cx.notify();
                    })
                    .ok();
                }
            }
        }));
    }

    fn cancel(&mut self, _: &Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let git_ref = self.editor.read(cx).text(cx);
        let git_ref = git_ref.trim();

        if git_ref.is_empty() {
            cx.emit(DismissEvent);
            return;
        }

        let git_ref_string = git_ref.to_string();

        let repo = self.repo.clone();
        let workspace = self.workspace.clone();

        window
            .spawn(cx, async move |cx| -> anyhow::Result<()> {
                let show_future = repo.update(cx, |repo, _| repo.show(git_ref_string.clone()));
                let show_result = show_future.await;

                match show_result {
                    Ok(Ok(details)) => {
                        workspace.update_in(cx, |workspace, window, cx| {
                            CommitView::open(
                                details.sha.to_string(),
                                repo.downgrade(),
                                workspace.weak_handle(),
                                Default::default(),
                                window,
                                cx,
                            );
                        })?;
                    }
                    Ok(Err(_)) | Err(_) => {
                        workspace.update(cx, |workspace, cx| {
                            let error = anyhow::anyhow!("View commit failed");
                            Self::show_git_error_toast(&git_ref_string, error, workspace, cx);
                        })?;
                    }
                }

                Ok(())
            })
            .detach();
        cx.emit(DismissEvent);
    }

    fn show_git_error_toast(
        _git_ref: &str,
        error: anyhow::Error,
        workspace: &mut Workspace,
        cx: &mut Context<Workspace>,
    ) {
        let toast = Toast::new(NotificationId::unique::<()>(), error.to_string());
        workspace.show_toast(toast, cx);
    }
}

impl EventEmitter<DismissEvent> for RefPickerModal {}
impl ModalView for RefPickerModal {}
impl Focusable for RefPickerModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for RefPickerModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_commit_details = self.commit_details.is_some();
        let commit_preview = self.commit_details.as_ref().map(|details| {
            let commit_time = OffsetDateTime::from_unix_timestamp(details.commit_timestamp)
                .unwrap_or_else(|_| OffsetDateTime::now_utc());
            let local_offset =
                time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
            let formatted_time = time_format::format_localized_timestamp(
                commit_time,
                OffsetDateTime::now_utc(),
                local_offset,
                time_format::TimestampFormat::Relative,
            );

            let subject = details.message.lines().next().unwrap_or("").to_string();
            let author_and_subject = format!("{} • {}", details.author_name, subject);

            h_flex()
                .w_full()
                .gap_6()
                .justify_between()
                .overflow_x_hidden()
                .child(
                    div().max_w_96().child(
                        Label::new(author_and_subject)
                            .size(LabelSize::Small)
                            .truncate()
                            .color(Color::Muted),
                    ),
                )
                .child(
                    Label::new(formatted_time)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
        });

        v_flex()
            .key_context("RefPickerModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_2(cx)
            .w(rems(34.))
            .child(
                h_flex()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .w_full()
                    .gap_1p5()
                    .child(Icon::new(IconName::Hash).size(IconSize::XSmall))
                    .child(Headline::new("View Commit").size(HeadlineSize::XSmall)),
            )
            .child(div().px_3().w_full().child(self.editor.clone()))
            .when_some(commit_preview, |el, preview| {
                el.child(div().px_3().pb_3().w_full().child(preview))
            })
            .when(!has_commit_details, |el| el.child(div().pb_3()))
    }
}

fn show_ref_picker(
    workspace: &mut Workspace,
    _: &git::ViewCommit,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(repo) = workspace.project().read(cx).active_repository(cx) else {
        return;
    };

    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        RefPickerModal::new(repo, workspace_handle, window, cx)
    });
}

fn render_remote_button(
    id: impl Into<SharedString>,
    branch: &Branch,
    keybinding_target: FocusHandle,
    menu_key_context: Option<KeyContext>,
    in_progress_operation: Option<RemoteOperationKind>,
    menu_handle: PopoverMenuHandle<ContextMenu>,
) -> impl IntoElement {
    let id = id.into();
    let upstream = branch.upstream.as_ref();
    let right = remote_button::render_git_action_menu(
        format!("split-button-right-{}", id),
        keybinding_target.clone(),
        menu_key_context,
        menu_handle,
    )
    .into_any_element();

    match upstream {
        Some(Upstream {
            tracking: UpstreamTracking::Tracked(UpstreamTrackingStatus { ahead, behind }),
            ..
        }) => match (*ahead, *behind) {
            (0, 0) => remote_button::render_fetch_button(
                keybinding_target,
                id,
                in_progress_operation,
                right,
            ),
            (ahead, 0) => remote_button::render_push_button(
                keybinding_target,
                id,
                ahead,
                in_progress_operation,
                right,
            ),
            (ahead, behind) => remote_button::render_pull_button(
                keybinding_target,
                id,
                ahead,
                behind,
                in_progress_operation,
                right,
            ),
        },
        Some(Upstream {
            tracking: UpstreamTracking::Gone,
            ..
        }) => remote_button::render_republish_button(
            keybinding_target,
            id,
            in_progress_operation,
            right,
        ),
        None => remote_button::render_publish_button(
            keybinding_target,
            id,
            in_progress_operation,
            right,
        ),
    }
}

mod remote_button {
    use crate::git_panel::RemoteOperationKind;
    use gpui::{Action, Anchor, AnyView, ClickEvent, FocusHandle, KeyContext};
    use ui::{
        ButtonLike, CommonAnimationExt, ContextMenu, ElevationIndex, PopoverMenu,
        PopoverMenuHandle, SplitButton, Tooltip, prelude::*,
    };

    pub fn render_fetch_button(
        keybinding_target: FocusHandle,
        id: SharedString,
        in_progress_operation: Option<RemoteOperationKind>,
        right: AnyElement,
    ) -> SplitButton {
        split_button(
            id,
            "Fetch",
            0,
            0,
            Some(IconName::ArrowCircle),
            in_progress_operation,
            right,
            move |_, window, cx| {
                window.dispatch_action(Box::new(git::Fetch), cx);
            },
            move |_window, cx| {
                Tooltip::with_meta_in(
                    "Fetch updates from remote",
                    Some(&git::Fetch),
                    "git fetch",
                    &keybinding_target,
                    cx,
                )
            },
        )
    }

    pub fn render_push_button(
        keybinding_target: FocusHandle,
        id: SharedString,
        ahead: u32,
        in_progress_operation: Option<RemoteOperationKind>,
        right: AnyElement,
    ) -> SplitButton {
        split_button(
            id,
            "Push",
            ahead as usize,
            0,
            None,
            in_progress_operation,
            right,
            move |_, window, cx| {
                window.dispatch_action(Box::new(git::Push), cx);
            },
            move |_window, cx| {
                Tooltip::with_meta_in(
                    "Push committed changes to remote",
                    Some(&git::Push),
                    "git push",
                    &keybinding_target,
                    cx,
                )
            },
        )
    }

    pub fn render_pull_button(
        keybinding_target: FocusHandle,
        id: SharedString,
        ahead: u32,
        behind: u32,
        in_progress_operation: Option<RemoteOperationKind>,
        right: AnyElement,
    ) -> SplitButton {
        split_button(
            id,
            "Pull",
            ahead as usize,
            behind as usize,
            None,
            in_progress_operation,
            right,
            move |_, window, cx| {
                window.dispatch_action(Box::new(git::Pull), cx);
            },
            move |_window, cx| {
                Tooltip::with_meta_in("Pull", Some(&git::Pull), "git pull", &keybinding_target, cx)
            },
        )
    }

    pub fn render_publish_button(
        keybinding_target: FocusHandle,
        id: SharedString,
        in_progress_operation: Option<RemoteOperationKind>,
        right: AnyElement,
    ) -> SplitButton {
        split_button(
            id,
            "Publish",
            0,
            0,
            Some(IconName::ExpandUp),
            in_progress_operation,
            right,
            move |_, window, cx| {
                window.dispatch_action(Box::new(git::Push), cx);
            },
            move |_window, cx| {
                Tooltip::with_meta_in(
                    "Publish branch to remote",
                    Some(&git::Push),
                    "git push --set-upstream",
                    &keybinding_target,
                    cx,
                )
            },
        )
    }

    pub fn render_republish_button(
        keybinding_target: FocusHandle,
        id: SharedString,
        in_progress_operation: Option<RemoteOperationKind>,
        right: AnyElement,
    ) -> SplitButton {
        split_button(
            id,
            "Republish",
            0,
            0,
            Some(IconName::ExpandUp),
            in_progress_operation,
            right,
            move |_, window, cx| {
                window.dispatch_action(Box::new(git::Push), cx);
            },
            move |_window, cx| {
                Tooltip::with_meta_in(
                    "Re-publish branch to remote",
                    Some(&git::Push),
                    "git push --set-upstream",
                    &keybinding_target,
                    cx,
                )
            },
        )
    }

    fn in_progress_tooltip(operation: RemoteOperationKind) -> &'static str {
        match operation {
            RemoteOperationKind::Fetch => "Fetch in Progress…",
            RemoteOperationKind::Pull => "Pull in Progress…",
            RemoteOperationKind::Push => "Push in Progress…",
        }
    }

    pub(super) fn render_git_action_menu(
        id: impl Into<ElementId>,
        keybinding_target: FocusHandle,
        menu_key_context: Option<KeyContext>,
        menu_handle: PopoverMenuHandle<ContextMenu>,
    ) -> impl IntoElement {
        let menu_open = menu_handle.is_deployed();

        PopoverMenu::new(id.into())
            .trigger(crate::render_split_button_chevron_trigger(
                "split-button-right",
                menu_open,
            ))
            .with_handle(menu_handle)
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |context_menu, _, _| {
                    context_menu
                        .when_some(menu_key_context.clone(), |menu, menu_key_context| {
                            menu.parent_key_context(menu_key_context)
                        })
                        .context(keybinding_target.clone())
                        .action("Fetch", git::Fetch.boxed_clone())
                        .action("Fetch From", git::FetchFrom.boxed_clone())
                        .action("Pull", git::Pull.boxed_clone())
                        .action("Pull (Rebase)", git::PullRebase.boxed_clone())
                        .separator()
                        .action("Push", git::Push.boxed_clone())
                        .action("Push To", git::PushTo.boxed_clone())
                        .action("Force Push", git::ForcePush.boxed_clone())
                }))
            })
            .anchor(Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.),
                y: px(2.),
            })
    }

    fn split_button(
        id: SharedString,
        left_label: impl Into<SharedString>,
        ahead_count: usize,
        behind_count: usize,
        left_icon: Option<IconName>,
        in_progress_operation: Option<RemoteOperationKind>,
        right: AnyElement,
        left_on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) -> SplitButton {
        fn count(count: usize) -> impl IntoElement {
            h_flex()
                .ml_neg_px()
                .h(rems(0.875))
                .overflow_hidden()
                .px_0p5()
                .child(
                    Label::new(count.to_string())
                        .size(LabelSize::XSmall)
                        .line_height_style(LineHeightStyle::UiLabel),
                )
        }

        let should_render_counts = left_icon.is_none() && (ahead_count > 0 || behind_count > 0);
        let is_in_progress = in_progress_operation.is_some();

        let left = ButtonLike::new_rounded_left(format!("split-button-left-{}", id))
            .layer(ElevationIndex::ModalSurface)
            .size(ButtonSize::Compact)
            .disabled(is_in_progress)
            .when(should_render_counts, |this| {
                this.child(
                    h_flex()
                        .ml_neg_0p5()
                        .when(behind_count > 0, |this| {
                            this.child(Icon::new(IconName::ArrowDown).size(IconSize::XSmall))
                                .child(count(behind_count))
                        })
                        .when(ahead_count > 0, |this| {
                            this.child(Icon::new(IconName::ArrowUp).size(IconSize::XSmall))
                                .child(count(ahead_count))
                        }),
                )
            })
            .when_some(left_icon, |this, left_icon| {
                this.map(|this| {
                    if is_in_progress {
                        this.child(
                            Icon::new(IconName::LoadCircle)
                                .size(IconSize::XSmall)
                                .color(Color::Disabled)
                                .with_rotate_animation(2),
                        )
                    } else {
                        this.child(Icon::new(left_icon).size(IconSize::XSmall))
                    }
                })
            })
            .child(
                Label::new(left_label)
                    .size(LabelSize::Small)
                    .when(is_in_progress, |this| this.color(Color::Disabled))
                    .mr_0p5(),
            )
            .on_click(left_on_click)
            .tooltip(move |window, cx| {
                if let Some(operation) = in_progress_operation {
                    Tooltip::simple(in_progress_tooltip(operation), cx)
                } else {
                    tooltip(window, cx)
                }
            });

        SplitButton::new(left, right)
    }
}

pub(crate) fn render_split_button_chevron_trigger(
    id: impl Into<ElementId>,
    menu_open: bool,
) -> ButtonLike {
    let chevron_button_size = rems_from_px(20_f32);
    let chevron_icon = if menu_open {
        IconName::ChevronUp
    } else {
        IconName::ChevronDown
    };

    ButtonLike::new_rounded_right(id)
        .layer(ElevationIndex::ModalSurface)
        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
        .width(chevron_button_size)
        .height(chevron_button_size.into())
        .child(Icon::new(chevron_icon).size(IconSize::XSmall))
}

/// A visual representation of a file's Git status.
#[derive(IntoElement, RegisterComponent)]
pub struct GitStatusIcon {
    status: FileStatus,
}

impl GitStatusIcon {
    pub fn new(status: FileStatus) -> Self {
        Self { status }
    }
}

impl RenderOnce for GitStatusIcon {
    fn render(self, _window: &mut ui::Window, cx: &mut App) -> impl IntoElement {
        let status = self.status;

        let (icon_name, color) = if status.is_conflicted() {
            (
                IconName::Warning,
                cx.theme().colors().version_control_conflict,
            )
        } else if status.is_deleted() {
            (
                IconName::SquareMinus,
                cx.theme().colors().version_control_deleted,
            )
        } else if status.is_modified() {
            (
                IconName::SquareDot,
                cx.theme().colors().version_control_modified,
            )
        } else {
            (
                IconName::SquarePlus,
                cx.theme().colors().version_control_added,
            )
        };

        Icon::new(icon_name).color(Color::Custom(color))
    }
}

// View this component preview using `workspace: open component-preview`
impl Component for GitStatusIcon {
    fn scope() -> ComponentScope {
        ComponentScope::VersionControl
    }

    fn description() -> &'static str {
        "An icon that visually represents the git status of a file, \
        using a distinct glyph and color for modified, added, deleted, and conflicted states."
    }

    fn preview(_window: &mut Window, _cx: &mut App) -> AnyElement {
        fn tracked_file_status(code: StatusCode) -> FileStatus {
            FileStatus::Tracked(git::status::TrackedStatus {
                index_status: code,
                worktree_status: code,
            })
        }

        let modified = tracked_file_status(StatusCode::Modified);
        let added = tracked_file_status(StatusCode::Added);
        let deleted = tracked_file_status(StatusCode::Deleted);
        let conflict = UnmergedStatus {
            first_head: UnmergedStatusCode::Updated,
            second_head: UnmergedStatusCode::Updated,
        }
        .into();

        v_flex()
            .gap_6()
            .children(vec![example_group(vec![
                single_example("Modified", GitStatusIcon::new(modified).into_any_element()),
                single_example("Added", GitStatusIcon::new(added).into_any_element()),
                single_example("Deleted", GitStatusIcon::new(deleted).into_any_element()),
                single_example(
                    "Conflicted",
                    GitStatusIcon::new(conflict).into_any_element(),
                ),
            ])])
            .into_any_element()
    }
}

const REPOSITORY_SEARCH_DEBOUNCE: Duration = Duration::from_millis(500);

struct GitCloneModal {
    picker: Entity<Picker<GitCloneDelegate>>,
}

impl GitCloneModal {
    fn show(
        panel: Entity<GitPanel>,
        http_client: Arc<dyn HttpClient>,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let providers = GitHostingProviderRegistry::default_global(cx)
            .list_hosting_providers()
            .into_iter()
            .filter(|provider| provider.supports_repository_search())
            .unique_by(|provider| provider.base_url())
            .collect();
        let workspace = panel.read(cx).workspace.upgrade();
        let provider_menu_handle = PopoverMenuHandle::default();
        let delegate = GitCloneDelegate {
            modal: cx.entity().downgrade(),
            panel,
            http_client,
            fs,
            providers,
            provider_menu_handle: provider_menu_handle.clone(),
            provider_updates: cx.new(|_| HashMap::new()),
            suggestions: Vec::new(),
            cached_searches: HashMap::default(),
            search_errors: Vec::new(),
            search_state: RepositorySearchState::Idle,
            has_searched_providers: false,
            pending_searches: HashMap::default(),
            input: String::new(),
            selection: None,
            selection_pending_draw: false,
            pressed_repo: None,
        };
        let picker = cx.new(|cx| {
            let picker = Picker::uniform_list(delegate, window, cx)
                .with_actions_menu_handle(provider_menu_handle)
                .max_height(rems(18.))
                .show_scrollbar(true);
            let resume_search = |picker: &mut Picker<GitCloneDelegate>,
                                 window: &mut Window,
                                 cx: &mut Context<_>| {
                if picker.delegate.search_state == RepositorySearchState::Interrupted
                    && GitCloneDelegate::picker_is_active(picker, window, cx)
                {
                    picker.refresh(window, cx);
                }
            };
            cx.on_focus(&picker.focus_handle(cx), window, resume_search)
                .detach();
            cx.observe_window_activation(window, resume_search).detach();
            // Reopening a stashed picker in the same frame may not change focus.
            if let Some(workspace) = workspace {
                cx.subscribe_in(
                    &workspace,
                    window,
                    move |picker, _, event: &workspace::Event, window, cx| {
                        if matches!(event, workspace::Event::ModalOpened) {
                            resume_search(picker, window, cx);
                        }
                    },
                )
                .detach();
            }
            cx.observe_in(
                &picker.delegate.provider_updates,
                window,
                |picker, _, window, cx| {
                    picker.refresh(window, cx);
                },
            )
            .detach();
            let mut previous = GitCloneDelegate::search_providers(cx).to_vec();
            cx.observe_global_in::<SettingsStore>(window, move |picker, window, cx| {
                let current = GitCloneDelegate::search_providers(cx);
                if current != previous {
                    current.clone_into(&mut previous);
                    picker.refresh(window, cx);
                }
            })
            .detach();
            picker
        });
        window.focus(&picker.focus_handle(cx), cx);
        Self { picker }
    }
}

impl Focusable for GitCloneModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for GitCloneModal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.picker.clone()
    }
}

impl EventEmitter<DismissEvent> for GitCloneModal {}
impl ModalView for GitCloneModal {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        self.picker.update(cx, |picker, cx| {
            let delegate = &mut picker.delegate;
            delegate.provider_menu_handle.hide(cx);
            delegate.pressed_repo = None;
            if delegate.search_state == RepositorySearchState::Searching {
                delegate.pending_searches.clear();
                delegate.search_state = RepositorySearchState::Interrupted;
            }
        });
        workspace::DismissDecision::Dismiss(true)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RepositorySearchState {
    Idle,
    Searching,
    Interrupted,
}

struct GitCloneDelegate {
    modal: WeakEntity<GitCloneModal>,
    panel: Entity<GitPanel>,
    http_client: Arc<dyn HttpClient>,
    fs: Arc<dyn Fs>,
    providers: Vec<Arc<dyn GitHostingProvider + Send + Sync + 'static>>,
    provider_menu_handle: PopoverMenuHandle<ContextMenu>,
    provider_updates: Entity<HashMap<String, (bool, Task<()>)>>,
    suggestions: Vec<clone_suggestions::CloneSuggestion>,
    cached_searches: HashMap<String, clone_suggestions::SearchCache>,
    search_errors: Vec<SharedString>,
    search_state: RepositorySearchState,
    has_searched_providers: bool,
    pending_searches: HashMap<String, Task<()>>,
    input: String,
    selection: Option<clone_suggestions::CloneSuggestion>,
    selection_pending_draw: bool,
    pressed_repo: Option<(gpui::MouseButton, usize, SharedString)>,
}

impl GitCloneDelegate {
    fn picker_is_active(picker: &Picker<Self>, window: &Window, cx: &App) -> bool {
        window.is_window_active()
            && (picker.focus_handle(cx).is_focused(window)
                || picker.delegate.provider_menu_handle.is_deployed())
            && picker
                .delegate
                .panel
                .read(cx)
                .workspace
                .upgrade()
                .and_then(|workspace| workspace.read(cx).active_modal::<GitCloneModal>(cx))
                .is_some_and(|modal| modal.entity_id() == picker.delegate.modal.entity_id())
    }

    fn search_providers(cx: &App) -> &[String] {
        if cx.global::<SettingsStore>().is_previewing_profile() {
            return &[];
        }
        &ProjectSettings::get_global(cx)
            .git
            .repository_search_providers
    }

    fn enabled_providers<'a>(
        &'a self,
        cx: &'a App,
    ) -> impl Iterator<Item = &'a Arc<dyn GitHostingProvider + Send + Sync>> {
        self.providers
            .iter()
            .filter(move |provider| self.provider_enabled(provider.base_url().as_str(), cx))
    }

    fn provider_enabled(&self, url: &str, cx: &App) -> bool {
        !self.provider_updates.read(cx).contains_key(url)
            && repository_search_enabled(Self::search_providers(cx), url)
    }

    fn toggle_provider(&self, url: &str, was_checked: bool, cx: &mut App) {
        // Multiple clicks can reach the same rendered checkbox before the next frame.
        let was_checked = self
            .provider_updates
            .read(cx)
            .get(url)
            .map_or(was_checked, |(checked, _)| *checked);
        let provider_url = url.to_owned();
        let write =
            update_settings_file_with_completion(self.fs.clone(), cx, move |settings, cx| {
                toggle_repository_search_provider(settings, &provider_url, was_checked, cx);
            });
        let workspace = self.panel.read(cx).workspace.clone();
        // The most recent choice belongs to the picker, even after the popover closes.
        self.provider_updates.update(cx, |updates, cx| {
            let key = url.to_owned();
            let task = cx.spawn(async move |updates, cx| {
                if let Err(error) = write.await.unwrap_or_else(|err| Err(err.into())) {
                    let mut message =
                        format!("Couldn't save repository search settings for {key}. {error}");
                    if was_checked {
                        message.push_str(" Search stays off for this provider in this picker.");
                    }
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.show_toast(
                                Toast::new(NotificationId::unique::<GitCloneModal>(), message),
                                cx,
                            );
                        })
                        .log_err();
                    if was_checked {
                        // A failed opt-out must not silently re-enable this provider.
                        return;
                    }
                }
                updates
                    .update(cx, |updates, cx| {
                        updates.remove(&key);
                        cx.notify();
                    })
                    .log_err();
            });
            updates.insert(url.to_owned(), (!was_checked, task));
            cx.notify();
        });
    }

    fn url_at(&self, index: usize) -> Option<&SharedString> {
        self.suggestions.get(index).map(|item| &item.repo.clone_url)
    }

    fn selected_url(&self) -> Option<&SharedString> {
        self.url_at(self.selected_index())
    }

    fn refresh_suggestions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Vec<Arc<dyn GitHostingProvider + Send + Sync>> {
        let mut suggestions = clone_suggestions::for_input(&self.input);
        let query = self.input.trim();
        let mut providers_to_search = Vec::new();
        if clone_suggestions::is_search_query(query) {
            let can_request = clone_suggestions::should_search_providers(query);
            for provider in self.enabled_providers(cx) {
                let provider_url = provider.base_url();
                let cached = self.cached_searches.get(provider_url.as_str());
                let complete =
                    cached.is_some_and(|cache| cache.append_matches(query, &mut suggestions));
                // A retry can replace an incomplete page without the selected repository.
                if let Some(item) = &self.selection
                    && let Some(source) = &item.provider
                    && source.url.as_ref() == provider_url.as_str()
                {
                    clone_suggestions::append_unique(&mut suggestions, [item.clone()]);
                }
                if can_request && !complete {
                    providers_to_search.push(provider.clone());
                }
            }
            clone_suggestions::rank(
                &mut suggestions,
                query,
                self.selection.as_ref().map(|item| &item.repo.clone_url),
            );
        }
        let previous = self.selected_url().cloned();
        self.suggestions = suggestions;
        // Enter must not confirm a replacement that hasn't been displayed yet.
        if previous.is_some() && previous.as_ref() != self.selected_url() {
            self.selection_pending_draw = true;
            cx.on_next_frame(window, |picker, _, _| {
                picker.delegate.selection_pending_draw = false;
            });
        }
        providers_to_search
    }

    fn apply_search_result(
        &mut self,
        provider_url: String,
        provider_name: &str,
        result: anyhow::Result<git::RepositorySearchResults>,
    ) {
        self.pending_searches.remove(&provider_url);
        if self.pending_searches.is_empty() {
            self.search_state = RepositorySearchState::Idle;
        }
        match result {
            Ok(results) => {
                self.cached_searches
                    .entry(provider_url)
                    .or_insert_with_key(|url| {
                        clone_suggestions::SearchCache::new(provider_name, url)
                    })
                    .insert(self.input.trim(), results);
            }
            Err(error) => {
                // Error chains from HTTP clients may include the query URL.
                let message = format!("{provider_name} search failed: {error}");
                log::debug!("{message}");
                self.search_errors.push(message.into());
            }
        }
    }
}

impl PickerDelegate for GitCloneDelegate {
    type ListItem = gpui::Div;

    fn name() -> &'static str {
        "git clone"
    }

    fn match_count(&self) -> usize {
        self.suggestions.len()
    }

    fn selected_index(&self) -> usize {
        // Follow the best match until the user selects a specific repository.
        self.selection
            .as_ref()
            .and_then(|selected| {
                self.suggestions
                    .iter()
                    .position(|item| item.repo.clone_url == selected.repo.clone_url)
            })
            .unwrap_or(0)
    }

    fn set_selected_index(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        self.selection = self.suggestions.get(index).cloned();
        self.selection_pending_draw = false;
        cx.notify();
    }

    fn select_on_hover(&self) -> bool {
        // Results can scroll under a stationary pointer. Only select on mouse movement.
        false
    }

    fn accept_mouse_click(&mut self, index: usize, button: gpui::MouseButton) -> bool {
        let Some((pressed_button, pressed_index, url)) = self.pressed_repo.take() else {
            return false;
        };
        button == pressed_button && index == pressed_index && self.url_at(index) == Some(&url)
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Enter a repository URL or local path...".into()
    }

    fn searchbar_trailer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        if self.providers.is_empty() {
            return None;
        }

        let picker = cx.weak_entity();
        let updates = self.provider_updates.clone();
        let providers = self.providers.clone();
        let has_enabled_provider = self.enabled_providers(cx).next().is_some();

        Some(
            PopoverMenu::new("repository-search-providers")
                .with_handle(self.provider_menu_handle.clone())
                .trigger_with_tooltip(
                    IconButton::new("repository-search-providers-trigger", IconName::Settings)
                        .icon_size(IconSize::Small)
                        .toggle_state(has_enabled_provider)
                        .when(has_enabled_provider, |button| {
                            button.indicator(Indicator::dot().color(Color::Info))
                        }),
                    Tooltip::for_action_title(
                        "Configure Repository Search Providers",
                        &picker::ToggleActionsMenu,
                    ),
                )
                .anchor(gpui::Anchor::TopRight)
                .menu(move |window, cx| {
                    let picker = picker.clone();
                    let providers = providers.clone();
                    let pending = updates.clone();
                    let menu =
                        ContextMenu::build_persistent(window, cx, move |mut menu, _window, cx| {
                            menu = menu.header("Search Providers");
                            let override_source = repository_search_override(cx);
                            // Show saved choices even while Git suppresses all requests.
                            let settings = cx.global::<SettingsStore>().merged_settings();
                            let enabled = repository_search_providers(settings).unwrap_or_default();

                            for provider in &providers {
                                let url = provider.base_url().to_string();
                                let checked = pending
                                    .read(cx)
                                    .get(&url)
                                    .filter(|_| override_source.is_none())
                                    .map(|(checked, _)| *checked)
                                    .unwrap_or_else(|| repository_search_enabled(enabled, &url));
                                let picker = picker.clone();
                                menu = menu.toggleable_entry_disabled_when(
                                    provider.name(),
                                    checked,
                                    override_source.is_some(),
                                    IconPosition::End,
                                    None,
                                    move |_, cx| {
                                        picker
                                            .update(cx, |picker, cx| {
                                                picker.delegate.toggle_provider(&url, checked, cx);
                                            })
                                            .log_err();
                                    },
                                );
                            }

                            // Rebuilding the menu preserves the selection by index.
                            if let Some(source) = override_source {
                                menu = menu.label(format!("Set by {source}"));
                            }
                            if settings
                                .git
                                .as_ref()
                                .and_then(|git| git.enabled)
                                .is_some_and(|git| !git.is_git_enabled())
                            {
                                menu = menu.label("Git is disabled");
                            }
                            menu
                        });
                    menu.update(cx, |_, cx| {
                        cx.observe_in(&updates, window, |menu, _, window, cx| {
                            menu.rebuild(window, cx)
                        })
                        .detach();
                        cx.observe_global_in::<SettingsStore>(window, |menu, window, cx| {
                            menu.rebuild(window, cx);
                        })
                        .detach();
                    });
                    Some(menu)
                })
                .into_any_element(),
        )
    }

    fn update_matches(
        &mut self,
        input: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        if self.input != input {
            if self.input.trim().to_lowercase() != input.trim().to_lowercase() {
                self.pending_searches.clear();
            }
            self.input = input;
            self.selection = None;
            self.selection_pending_draw = false;
            self.suggestions.clear();
        }
        self.search_errors.clear();

        let providers = self.refresh_suggestions(window, cx);
        // A settings refresh or whitespace edit can leave some searches unchanged.
        // Dropping a task cancels just that provider's request.
        self.pending_searches.retain(|url, _| {
            providers
                .iter()
                .any(|provider| provider.base_url().as_str() == url)
        });
        if providers.is_empty() {
            self.search_state = RepositorySearchState::Idle;
            return Task::ready(());
        }
        if !window.is_window_active() {
            self.pending_searches.clear();
            self.search_state = RepositorySearchState::Interrupted;
            return Task::ready(());
        }

        self.search_state = RepositorySearchState::Searching;
        let should_debounce = self.has_searched_providers;
        self.has_searched_providers = true;
        for provider in providers {
            let provider_url = provider.base_url().to_string();
            let Entry::Vacant(entry) = self.pending_searches.entry(provider_url.clone()) else {
                continue;
            };
            let query = self.input.trim().to_owned();
            let http_client = self.http_client.clone();
            let task = cx.spawn_in(window, async move |picker, cx| {
                if should_debounce {
                    cx.background_executor()
                        .timer(REPOSITORY_SEARCH_DEBOUNCE)
                        .await;
                }
                // Another window may have queued an opt-out while this search was waiting.
                if SettingsStore::wait_for_file_updates(cx)
                    .await
                    .log_err()
                    .is_none()
                {
                    return;
                }
                let can_search = picker.update_in(cx, |picker, window, cx| {
                    if !Self::picker_is_active(picker, window, cx) {
                        picker.delegate.pending_searches.clear();
                        picker.delegate.search_state = RepositorySearchState::Interrupted;
                        cx.notify();
                        return false;
                    }
                    if !picker.delegate.provider_enabled(&provider_url, cx) {
                        picker.refresh(window, cx);
                        return false;
                    }
                    true
                });
                if !can_search.unwrap_or(false) {
                    return;
                }
                let provider_name = provider.name();
                let result = cx
                    .background_spawn(async move {
                        provider.search_repositories(&query, http_client).await
                    })
                    .await;

                picker
                    .update_in(cx, |picker, window, cx| {
                        let delegate = &mut picker.delegate;
                        delegate.apply_search_result(provider_url, &provider_name, result);
                        delegate.refresh_suggestions(window, cx);
                        picker.scroll_to_item_index(picker.delegate.selected_index());
                        cx.notify();
                    })
                    .log_err();
            });
            entry.insert(task);
        }
        Task::ready(())
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let status = if self.search_state == RepositorySearchState::Searching {
            h_flex()
                .gap_1()
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::XSmall)
                        .color(Color::Muted)
                        .with_rotate_animation(2),
                )
                .child(Label::new("Searching repositories").size(LabelSize::Small))
                .into_any_element()
        } else if !self.search_errors.is_empty() {
            Label::new(
                self.search_errors
                    .iter()
                    .map(SharedString::as_ref)
                    .collect::<Vec<_>>()
                    .join("; "),
            )
            .color(Color::Error)
            .size(LabelSize::Small)
            .into_any_element()
        } else {
            let status = if self.enabled_providers(cx).next().is_none() {
                "Repository search is off."
            } else {
                "Clone a repository from a URL or an enabled provider."
            };
            Label::new(status)
                .color(Color::Muted)
                .size(LabelSize::Small)
                .into_any_element()
        };

        Some(
            h_flex()
                .debug_selector(|| "clone-footer".into())
                .w_full()
                .px_2()
                .py_1p5()
                .gap_2()
                .justify_between()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(status)
                .child(
                    Button::new("learn-more", "Learn More")
                        .label_size(LabelSize::Small)
                        .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                        .on_click(|_, _, cx| {
                            cx.open_url("https://github.com/git-guides/git-clone");
                        }),
                )
                .into_any_element(),
        )
    }

    fn finalize_update_matches(
        &mut self,
        _query: String,
        _duration: Duration,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> bool {
        true
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.selection_pending_draw {
            return;
        }
        let Some(repo_url) = self.selected_url() else {
            return;
        };
        self.panel.update(cx, |panel, cx| {
            panel.git_clone(repo_url.to_string(), window, cx);
        });
        self.dismissed(window, cx);
    }

    fn confirm_input(
        &mut self,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        if let Some(index) = self
            .suggestions
            .iter()
            .position(|item| item.provider.is_none())
        {
            self.set_selected_index(index, window, cx);
            self.confirm(secondary, window, cx);
        }
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        None
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let suggestion = self.suggestions.get(index)?;
        let repo_url = suggestion.repo.clone_url.clone();
        let item = ListItem::new(("clone-suggestion", index))
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child(Label::new(suggestion.repo.name.clone()).truncate())
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .when_some(suggestion.provider.clone(), |this, provider| {
                                this.child(
                                    Label::new(provider.name)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(Label::new("·").size(LabelSize::Small).color(Color::Muted))
                            })
                            .child(
                                Label::new(suggestion.repo.detail.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                    ),
            );

        Some(
            div()
                .debug_selector(move || format!("clone-suggestion-{index}"))
                .when(!selected || self.selection.is_none(), |this| {
                    let repo_url = repo_url.clone();
                    this.on_mouse_move(cx.listener(
                        move |picker, event: &gpui::MouseMoveEvent, window, cx| {
                            if event.pressed_button.is_none()
                                && !cx.has_active_drag()
                                && picker.delegate.url_at(index) == Some(&repo_url)
                            {
                                picker.set_hovered_index(index, window, cx);
                            }
                        },
                    ))
                })
                .on_mouse_down_out(cx.listener(|picker, _, _, _| {
                    picker.delegate.pressed_repo = None;
                }))
                .on_any_mouse_down(cx.listener(
                    move |picker, event: &gpui::MouseDownEvent, _, _| {
                        picker.delegate.pressed_repo =
                            Some((event.button, index, repo_url.clone()));
                    },
                ))
                .child(item),
        )
    }
}

#[cfg(test)]
mod view_commit_tests {
    use super::*;
    use gpui::{
        Modifiers, MouseButton, TestAppContext, UpdateGlobal as _, VisualTestContext, WindowHandle,
    };
    use http_client::{AsyncBody, FakeHttpClient, Response};
    use language::language_settings::AllLanguageSettings;
    use project::project_settings::ProjectSettings;
    use project::{FakeFs, Project, WorktreeSettings};
    use serde_json::{Value, json};
    use settings::{SettingsStore, update_settings_file};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use theme::LoadThemes;
    use util::path;
    use workspace::WorkspaceSettings;

    fn init_test(cx: &mut TestAppContext) {
        zlog::init_test();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(LoadThemes::JustBase, cx);
            AllLanguageSettings::register(cx);
            editor::init(cx);
            ProjectSettings::register(cx);
            WorktreeSettings::register(cx);
            WorkspaceSettings::register(cx);
        });
    }

    async fn setup_git_repo(cx: &mut TestAppContext) -> Arc<FakeFs> {
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                }
            }),
        )
        .await;
        fs
    }

    async fn create_test_workspace(
        fs: Arc<FakeFs>,
        cx: &mut TestAppContext,
    ) -> (Entity<Project>, WindowHandle<Workspace>) {
        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let workspace =
            cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        cx.read(|cx| {
            project
                .read(cx)
                .worktrees(cx)
                .next()
                .unwrap()
                .read(cx)
                .as_local()
                .unwrap()
                .scan_complete()
        })
        .await;
        (project, workspace)
    }

    async fn setup_clone_picker(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<Picker<GitCloneDelegate>>,
        Arc<AtomicUsize>,
        &mut VisualTestContext,
    ) {
        use git_hosting_providers::Github;

        init_test(cx);
        cx.update(language_model::init);
        cx.update(|cx| {
            let registry = GitHostingProviderRegistry::default_global(cx);
            registry.register_hosting_provider(Arc::new(Github::public_instance()));
            registry.set_setting_providers([Arc::new(Github::public_instance()) as _]);
            set_user_settings(
                json!({"git": {"repository_search_providers": ["https://github.com"]}}),
                cx,
            );
        });
        add_clone_picker(cx).await
    }

    async fn add_clone_picker(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<Picker<GitCloneDelegate>>,
        Arc<AtomicUsize>,
        &mut VisualTestContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let (window, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let workspace = window.read_with(cx, |window, _| window.workspace().clone());
        let requests = Arc::new(AtomicUsize::new(0));
        let client = FakeHttpClient::create({
            let requests = requests.clone();
            move |_| {
                requests.fetch_add(1, Ordering::Relaxed);
                async {
                    json_response(json!({
                        "items": [github_repo("studio/canvas-kit"), github_repo("studio/canvas")]
                    }))
                }
            }
        });
        let picker = workspace.update_in(cx, |workspace, window, cx| {
            let panel = GitPanel::new_test(workspace, window, cx);
            workspace.toggle_modal(window, cx, |window, cx| {
                GitCloneModal::show(panel, client, fs, window, cx)
            });
            workspace
                .active_modal::<GitCloneModal>(cx)
                .unwrap()
                .read(cx)
                .picker
                .clone()
        });
        cx.run_until_parked();
        (workspace, picker, requests, cx)
    }

    fn set_clone_query(
        picker: &Entity<Picker<GitCloneDelegate>>,
        query: &str,
        cx: &mut VisualTestContext,
    ) {
        picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
        cx.run_until_parked();
    }

    fn advance_search_debounce(cx: &mut VisualTestContext) {
        cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
        cx.run_until_parked();
    }

    fn github_repo(name: &str) -> Value {
        json!({
            "full_name": name,
            "clone_url": format!("https://github.com/{name}.git"),
            "private": false,
        })
    }

    fn gitlab_repo(name: &str) -> Value {
        json!({
            "path_with_namespace": name,
            "http_url_to_repo": format!("https://gitlab.com/{name}.git"),
            "visibility": "public",
        })
    }

    fn json_response(body: Value) -> anyhow::Result<Response<AsyncBody>> {
        Ok(Response::builder().body(AsyncBody::from(body.to_string()))?)
    }

    fn delay_provider(
        host: &'static str,
        github: Vec<Value>,
        gitlab: Vec<Value>,
        requests: Arc<AtomicUsize>,
    ) -> (Arc<dyn HttpClient>, futures::channel::oneshot::Sender<()>) {
        use futures::FutureExt as _;

        let (finish, wait) = futures::channel::oneshot::channel::<()>();
        let wait = wait.map(|_| ()).shared();
        let client = FakeHttpClient::create(move |request| {
            let provider = request.uri().host();
            let delay = (provider == Some(host)).then(|| (wait.clone(), requests.clone()));
            let body = if provider == Some("gitlab.com") {
                json!(gitlab)
            } else {
                json!({"items": github})
            };
            async move {
                if let Some((wait, requests)) = delay {
                    requests.fetch_add(1, Ordering::Relaxed);
                    wait.await;
                }
                json_response(body)
            }
        });
        (client, finish)
    }

    fn set_user_settings(settings: Value, cx: &mut App) {
        SettingsStore::update_global(cx, |store, cx| {
            store.set_user_settings(&settings.to_string(), cx).unwrap();
        });
    }

    fn enable_gitlab_search(picker: &mut Picker<GitCloneDelegate>, cx: &mut App) {
        picker
            .delegate
            .providers
            .push(Arc::new(git_hosting_providers::Gitlab::public_instance()));
        set_user_settings(
            json!({"git": {
                "repository_search_providers": ["https://github.com", "https://gitlab.com"]
            }}),
            cx,
        );
    }

    #[gpui::test]
    async fn test_clone_picker_selects_best_match_for_fresh_and_cached_results(
        cx: &mut TestAppContext,
    ) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for (query, request_count) in [
            ("studio/", 1),
            ("studio/c", 2),
            ("studio/ca", 3),
            ("studio/canvas", 4),
            ("studio/ca", 4),
            ("studio/c", 4),
        ] {
            set_clone_query(&picker, query, cx);
            // Verify what is visible before the network request even starts.
            picker.read_with(cx, |picker, _| {
                let delegate = &picker.delegate;
                assert_eq!(
                    delegate.suggestions[0].repo.name, "studio/canvas",
                    "{query}"
                );
                assert_eq!(
                    delegate.suggestions[1].repo.name, "studio/canvas-kit",
                    "{query}"
                );
                if requests.load(Ordering::Relaxed) < request_count {
                    assert_eq!(delegate.search_state, RepositorySearchState::Searching);
                } else {
                    assert_eq!(delegate.search_state, RepositorySearchState::Idle);
                }
            });
            advance_search_debounce(cx);
            picker.read_with(cx, |picker, _| {
                let delegate = &picker.delegate;
                assert_eq!(delegate.selected_index(), 0);
                assert_eq!(
                    delegate.suggestions[0].repo.clone_url,
                    "https://github.com/studio/canvas.git"
                );
                assert_eq!(delegate.suggestions[1].repo.name, "studio/canvas-kit");
                assert_eq!(delegate.suggestions[2].repo.clone_url, query);
            });
            assert_eq!(requests.load(Ordering::Relaxed), request_count, "{query}");
        }
    }

    #[gpui::test]
    async fn test_clone_picker_filters_cached_results_during_rapid_typing(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for query in ["studio/", "studio/c", "studio/ca", "studio/can"] {
            set_clone_query(&picker, query, cx);
            picker.read_with(cx, |picker, _| {
                assert_eq!(
                    picker.delegate.suggestions[0].repo.name, "studio/canvas",
                    "{query}"
                );
            });
            assert_eq!(requests.load(Ordering::Relaxed), 1);
        }
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 2);

        for query in ["studio/x", "other/c", "./studio/c"] {
            set_clone_query(&picker, query, cx);
            picker.read_with(cx, |picker, _| {
                assert_eq!(picker.delegate.suggestions.len(), 1);
                assert_eq!(picker.delegate.suggestions[0].repo.clone_url, query);
            });
        }
    }

    #[gpui::test]
    async fn test_clone_picker_keeps_cached_matches_below_request_threshold(
        cx: &mut TestAppContext,
    ) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for query in ["canvas", "ca", "c"] {
            set_clone_query(&picker, query, cx);
            picker.read_with(cx, |picker, _| {
                assert_eq!(
                    picker.delegate.suggestions[0].repo.name, "studio/canvas",
                    "{query}"
                );
                assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
            });
        }
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        set_clone_query(&picker, "", cx);
        picker.read_with(cx, |picker, _| {
            assert!(picker.delegate.suggestions.is_empty())
        });
    }

    #[gpui::test]
    async fn test_clone_picker_shares_throttling_but_keeps_cached_and_other_provider_results(
        cx: &mut TestAppContext,
    ) {
        let (workspace, picker, _, cx) = setup_clone_picker(cx).await;
        set_clone_query(&picker, "studio/", cx);

        let github_calls = Arc::new(AtomicUsize::new(0));
        let client = FakeHttpClient::create({
            let calls = github_calls.clone();
            move |request| {
                let calls = calls.clone();
                async move {
                    if request.uri().host() == Some("gitlab.com") {
                        return json_response(json!([gitlab_repo("studio/catalog")]));
                    }
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok(Response::builder().status(429).body(AsyncBody::default())?)
                }
            }
        });
        picker.update_in(cx, |picker, _, cx| {
            picker.delegate.http_client = client.clone();
            enable_gitlab_search(picker, cx);
        });
        for query in ["studio/c", "studio/ca"] {
            set_clone_query(&picker, query, cx);
            advance_search_debounce(cx);
            picker.read_with(cx, |picker, _| {
                let items = &picker.delegate.suggestions;
                assert!(items.iter().any(|item| item.repo.name == "studio/canvas"));
                assert!(items.iter().any(|item| item.repo.name == "studio/catalog"));
                assert!(picker.delegate.search_errors[0].contains("Rate limited"));
            });
        }
        let next = workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.hide_modal(window, cx));
            let delegate = &picker.read(cx).delegate;
            let panel = delegate.panel.clone();
            let fs = delegate.fs.clone();
            workspace.toggle_modal(window, cx, |window, cx| {
                GitCloneModal::show(panel, client, fs, window, cx)
            });
            let modal = workspace.active_modal::<GitCloneModal>(cx).unwrap();
            modal.read(cx).picker.clone()
        });
        cx.run_until_parked();
        set_clone_query(&next, "another", cx);
        next.read_with(cx, |picker, _| {
            assert!(picker.delegate.search_errors[0].contains("Rate limited"))
        });
        assert_eq!(github_calls.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    async fn test_clone_picker_hides_search_terms_in_transport_errors(cx: &mut TestAppContext) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.http_client = FakeHttpClient::create(|request| async move {
                anyhow::bail!("timeout at {}", request.uri())
            });
            picker.set_query("private-query", window, cx);
        });
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_errors.len(), 1);
            assert!(!delegate.search_errors[0].contains("private-query"));
            assert_eq!(delegate.suggestions[0].repo.clone_url, "private-query");
        });
    }

    #[gpui::test]
    async fn test_clone_picker_reuses_pending_provider_search(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        let (client, finish_github) = delay_provider(
            "api.github.com",
            vec![github_repo("studio/canvas")],
            vec![gitlab_repo("studio/tools")],
            requests.clone(),
        );
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.http_client = client;
            picker.set_query("studio/", window, cx);
        });
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query(" Studio/ ", window, cx);
            enable_gitlab_search(picker, cx);
        });
        cx.run_until_parked();
        advance_search_debounce(cx);
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.suggestions[0].repo.name, "studio/tools");
            assert_eq!(
                picker.delegate.search_state,
                RepositorySearchState::Searching
            );
        });
        finish_github.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        picker.read_with(cx, |picker, _| {
            let items = &picker.delegate.suggestions;
            assert!(items.iter().any(|item| item.repo.name == "studio/canvas"));
            assert_eq!(items.last().unwrap().repo.clone_url, " Studio/ ");
            assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
        });
    }

    #[track_caller]
    fn cancel_destination_prompt(cx: &mut VisualTestContext) {
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|_| None);
    }

    #[gpui::test]
    async fn test_clone_picker_waits_for_replacement_to_be_drawn(cx: &mut TestAppContext) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        set_clone_query(&picker, "studio/canvas", cx);
        cx.dispatch_action(menu::Confirm);
        assert!(!cx.did_prompt_for_paths());

        // Refresh the ranking while the old first row is still under the pointer.
        swap_suggestions(&picker, cx);
        let row = cx.debug_bounds("clone-suggestion-0").unwrap().center();
        cx.update(|window, cx| {
            window.simulate_next_frame(cx);
            picker.update(cx, |picker, cx| {
                picker.delegate.refresh_suggestions(window, cx);
                cx.notify();
            });
            window.simulate_mouse_move(row, cx);
            window.dispatch_action(Box::new(menu::Confirm), cx);
        });
        cx.run_until_parked();
        assert!(!cx.did_prompt_for_paths());

        cx.update(|window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        });
        cx.dispatch_action(menu::Confirm);
        cancel_destination_prompt(cx);
    }

    #[gpui::test]
    async fn test_clone_picker_confirms_literal_input(cx: &mut TestAppContext) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        cx.dispatch_action(picker::ConfirmInput::default());
        assert!(!cx.did_prompt_for_paths());
        let input = " studio/canvas ";
        set_clone_query(&picker, input, cx);
        picker.read_with(cx, |picker, _| {
            assert!(picker.delegate.suggestions[0].provider.is_some());
        });
        cx.dispatch_action(picker::ConfirmInput::default());
        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker.delegate.selected_url().map(SharedString::as_ref),
                Some(input)
            );
        });
        cancel_destination_prompt(cx);
    }

    #[gpui::test]
    async fn test_clone_picker_retries_incomplete_github_results(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        picker.update_in(cx, |picker, _, _| {
            let requests = requests.clone();
            picker.delegate.http_client = FakeHttpClient::create(move |_| {
                let attempt = requests.fetch_add(1, Ordering::Relaxed);
                async move {
                    let items = match attempt {
                        0 => vec![],
                        1 => vec![github_repo("studio/canvas-kit")],
                        _ => vec![github_repo("studio/canvas")],
                    };
                    json_response(json!({"incomplete_results": attempt < 2, "items": items}))
                }
            });
        });

        for (expected_requests, cached) in [
            (1, None),
            (2, None),
            (3, Some("studio/canvas-kit")),
            (3, Some("studio/canvas")),
        ] {
            set_clone_query(&picker, "canvas", cx);
            if let Some(title) = cached {
                picker.update_in(cx, |picker, window, cx| {
                    assert_eq!(picker.delegate.suggestions[0].repo.name, title);
                    assert_eq!(picker.delegate.suggestions.len(), 2);
                    picker.delegate.set_selected_index(0, window, cx);
                });
            }
            advance_search_debounce(cx);
            if let Some(title) = cached {
                picker.update_in(cx, |picker, window, cx| picker.refresh(window, cx));
                cx.run_until_parked();
                picker.read_with(cx, |picker, _| {
                    let delegate = &picker.delegate;
                    assert_eq!(delegate.suggestions[0].repo.name, "studio/canvas");
                    assert_eq!(
                        delegate.suggestions[delegate.selected_index()].repo.name,
                        title
                    );
                });
            }
            assert_eq!(requests.load(Ordering::Relaxed), expected_requests);
            set_clone_query(&picker, "", cx);
        }
    }

    #[gpui::test]
    async fn test_clone_picker_shows_each_provider_as_it_finishes(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        let (client, finish_gitlab) = delay_provider(
            "gitlab.com",
            vec![github_repo("studio/canvas-kit")],
            vec![gitlab_repo("studio/canvas")],
            requests,
        );
        picker.update_in(cx, |picker, _, cx| {
            picker.delegate.http_client = client;
            enable_gitlab_search(picker, cx);
        });
        cx.run_until_parked();
        set_clone_query(&picker, "canvas", cx);
        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker.delegate.suggestions[0].repo.name,
                "studio/canvas-kit"
            );
            assert_eq!(
                picker.delegate.search_state,
                RepositorySearchState::Searching
            );
        });
        let position = cx.debug_bounds("clone-suggestion-0").unwrap().center();
        cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
        finish_gitlab.send(()).unwrap();
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.suggestions[0].repo.name, "studio/canvas");
            assert_eq!(
                picker.delegate.suggestions[1].repo.name,
                "studio/canvas-kit"
            );
            assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
        });
        cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert!(!cx.did_prompt_for_paths(), "the pressed repository moved");

        // A new click on the updated row should still open the destination prompt.
        cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cancel_destination_prompt(cx);
    }

    fn swap_suggestions(picker: &Entity<Picker<GitCloneDelegate>>, cx: &mut VisualTestContext) {
        picker.update_in(cx, |picker, _, cx| {
            picker.delegate.suggestions.swap(0, 1);
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_clone_picker_cancels_click_after_another_button_press(cx: &mut TestAppContext) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        set_clone_query(&picker, "canvas", cx);

        let row = cx.debug_bounds("clone-suggestion-0").unwrap().center();
        let footer = cx.debug_bounds("clone-footer").unwrap().center();
        for button in [MouseButton::Middle, MouseButton::Right] {
            cx.simulate_mouse_down(row, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_down(footer, button, Modifiers::none());
            swap_suggestions(&picker, cx);
            cx.simulate_mouse_up(row, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(footer, button, Modifiers::none());
            assert!(!cx.did_prompt_for_paths());
        }

        cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(row, MouseButton::Right, Modifiers::none());
        cancel_destination_prompt(cx);
    }

    #[gpui::test]
    async fn test_clone_picker_releases_query_drag_over_suggestion(cx: &mut TestAppContext) {
        use editor::EditorSettings;
        use gpui::EntityInputHandler as _;
        use std::{cell::RefCell, rc::Rc};

        let editors = Rc::new(RefCell::new(Vec::new()));
        let _observe = cx.update(|cx| {
            let editors = editors.clone();
            cx.observe_new::<Editor>(move |_, _, cx| {
                editors.borrow_mut().push(cx.weak_entity());
            })
        });
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        let query = "studio/canvas";
        set_clone_query(&picker, query, cx);

        picker.update_in(cx, |picker, _, cx| {
            for ix in 0..12 {
                picker
                    .delegate
                    .suggestions
                    .extend(clone_suggestions::for_input(&format!("/repo-{ix}")));
            }
            cx.notify();
        });
        cx.run_until_parked();

        let editor = cx.update(|window, cx| {
            let mut settings = EditorSettings::get_global(cx).clone();
            settings.drag_and_drop_selection.enabled = true;
            settings.drag_and_drop_selection.delay.0 = 0;
            EditorSettings::override_global(settings, cx);
            editors
                .borrow()
                .iter()
                .filter_map(WeakEntity::upgrade)
                .find(|editor| editor.focus_handle(cx).is_focused(window))
                .expect("focused query editor")
        });
        let (start, end) = editor.update_in(cx, |editor, window, cx| {
            let bounds = *editor.last_bounds().unwrap();
            let mut at = |offset| {
                editor
                    .bounds_for_range(offset..offset, bounds, window, cx)
                    .unwrap()
                    .center()
            };
            (at(2), at(query.len()))
        });
        let row = cx.debug_bounds("clone-suggestion-0").unwrap().center();
        let other_row = cx.debug_bounds("clone-suggestion-1").unwrap().center();
        for previous_press in [None, Some(other_row)] {
            if let Some(position) = previous_press {
                cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
                cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
            }
            editor.update_in(cx, |editor, window, cx| {
                editor::test::select_ranges(editor, "«studioˇ»/canvas", window, cx);
            });
            cx.run_until_parked();
            cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_move(row, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(row, MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
            assert!(!cx.did_prompt_for_paths());

            // The next click must not drop the previously dragged text into the query.
            cx.simulate_click(end, Modifiers::none());
            cx.run_until_parked();
            picker.read_with(cx, |picker, cx| assert_eq!(picker.query(cx), query));
        }

        // Releasing on a different row must clear the original row's press.
        // A later selection in the query can end there without a GPUI drag.
        for (pressed, released) in [(other_row, row), (row, other_row)] {
            cx.simulate_mouse_down(pressed, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(released, MouseButton::Left, Modifiers::none());
            assert!(!cx.did_prompt_for_paths());

            cx.simulate_mouse_down(end, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(pressed, MouseButton::Left, Modifiers::none());
            assert!(!cx.did_prompt_for_paths());
        }

        // A row scrolled out of view misses the original release.
        let scroll_to = |index, cx: &mut VisualTestContext| {
            picker.update_in(cx, |picker, _, cx| {
                picker.scroll_to_item_index(index);
                cx.notify();
            });
            cx.run_until_parked();
        };
        cx.simulate_mouse_down(row, MouseButton::Left, Modifiers::none());
        scroll_to(12, cx);
        assert!(cx.debug_bounds("clone-suggestion-0").is_none());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        scroll_to(0, cx);
        let row = cx.debug_bounds("clone-suggestion-0").unwrap().center();
        cx.simulate_mouse_down(end, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(row, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(row, MouseButton::Left, Modifiers::none());
        assert!(!cx.did_prompt_for_paths());

        // A right release is handled directly by the picker, even on a new row.
        cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::none());
        swap_suggestions(&picker, cx);
        cx.simulate_mouse_up(other_row, MouseButton::Right, Modifiers::none());
        assert!(!cx.did_prompt_for_paths());

        cx.simulate_click(row, Modifiers::none());
        cancel_destination_prompt(cx);
    }

    #[gpui::test]
    async fn test_clone_picker_cancels_click_when_entered_repository_moves(
        cx: &mut TestAppContext,
    ) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        set_clone_query(&picker, "first", cx);

        for (query, button) in [("canvas", MouseButton::Left), ("kit", MouseButton::Right)] {
            set_clone_query(&picker, query, cx);
            picker.read_with(cx, |picker, _| {
                assert_eq!(picker.delegate.suggestions[0].repo.clone_url, query);
            });
            let position = cx.debug_bounds("clone-suggestion-0").unwrap().center();
            // The picker also handles right-button releases without a preceding click.
            cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::none());
            cx.run_until_parked();
            assert!(!cx.did_prompt_for_paths());
            cx.simulate_mouse_down(position, button, Modifiers::none());
            advance_search_debounce(cx);
            picker.read_with(cx, |picker, _| {
                assert!(picker.delegate.suggestions[0].provider.is_some());
            });
            cx.simulate_mouse_up(position, button, Modifiers::none());
            cx.run_until_parked();
            assert!(!cx.did_prompt_for_paths(), "{query}");
        }
    }

    #[gpui::test]
    async fn test_clone_picker_reserves_a_slot_for_a_selected_cached_repository(
        cx: &mut TestAppContext,
    ) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        set_clone_query(&picker, "studio/", cx);
        let github = (0..8)
            .map(|i| github_repo(&format!("studio/ca{i}")))
            .collect();
        let (client, finish_gitlab) = delay_provider("gitlab.com", github, vec![], requests);
        picker.update_in(cx, |picker, window, cx| {
            enable_gitlab_search(picker, cx);
            picker.delegate.http_client = client;
            picker.set_query("studio/ca", window, cx);
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::SelectNext);
        cx.run_until_parked();
        // Leave the pointer still as new results move the selection and scroll the list.
        let row = cx.debug_bounds("clone-suggestion-1").unwrap().center();
        cx.simulate_mouse_move(row, None, Modifiers::none());
        let selected = picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_state, RepositorySearchState::Searching);
            let item = &delegate.suggestions[delegate.selected_index()];
            assert_eq!(item.repo.name, "studio/canvas-kit");
            item.repo.clone_url.clone()
        });
        advance_search_debounce(cx);
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_state, RepositorySearchState::Searching);
            assert_eq!(delegate.suggestions[0].repo.name, "studio/ca0");
            assert_eq!(delegate.suggestions.len(), 9);
            assert_eq!(delegate.selected_index(), 7);
            assert_eq!(
                delegate.suggestions[delegate.selected_index()]
                    .repo
                    .clone_url,
                selected
            );
        });
        assert!(cx.debug_bounds("clone-suggestion-7").is_some());
        finish_gitlab.send(()).unwrap();
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
            assert_eq!(
                picker.delegate.suggestions[picker.delegate.selected_index()]
                    .repo
                    .clone_url,
                selected
            );
        });
        let row = cx.debug_bounds("clone-suggestion-6").unwrap().center();
        cx.simulate_mouse_move(row, None, Modifiers::none());
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.selected_index(), 6)
        });
    }

    #[gpui::test]
    async fn test_clone_picker_preserves_explicit_selection_when_results_arrive(
        cx: &mut TestAppContext,
    ) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        set_clone_query(&picker, "studio/canvas", cx);
        set_clone_query(&picker, "canvas", cx);
        cx.dispatch_action(menu::SelectNext);
        cx.run_until_parked();
        advance_search_debounce(cx);
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.suggestions[0].repo.name, "studio/canvas");
            assert_eq!(
                delegate.suggestions[delegate.selected_index()]
                    .repo
                    .clone_url,
                "canvas"
            );
        });
    }

    #[gpui::test]
    async fn test_clone_picker_defers_search_in_inactive_window(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        cx.update(|_, cx| {
            settings_profile_selector::init(cx);
            SettingsStore::observe_active_settings_profile_name(cx).detach();
            set_user_settings(
                json!({"profiles": {"Work": {"settings": {
                    "git": {"repository_search_providers": ["https://github.com"]}
                }}}}),
                cx,
            );
        });
        set_clone_query(&picker, "studio/canvas", cx);
        let project = Project::test(FakeFs::new(other_app.executor()), [], &mut other_app).await;
        let (_, other) = other_app
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        for cancel in [true, false] {
            other.update(|window, _| window.activate_window());
            other.run_until_parked();
            other.dispatch_action(zed_actions::settings_profile_selector::Toggle);
            other.dispatch_action(menu::SelectNext);
            other.dispatch_action(picker::TogglePreview);
            cx.update(|window, cx| {
                assert!(!window.is_window_active());
                assert!(picker.read(cx).focus_handle(cx).is_focused(window));
                assert_eq!(cx.global::<settings::ActiveSettingsProfileName>().0, "Work");
            });
            advance_search_debounce(cx);
            assert_eq!(requests.load(Ordering::Relaxed), 0);

            if cancel {
                other.dispatch_action(menu::Cancel);
            } else {
                // Returning to the clone picker does not confirm the other window's preview.
                cx.update(|window, _| window.activate_window());
                cx.run_until_parked();
                advance_search_debounce(cx);
                assert_eq!(requests.load(Ordering::Relaxed), 0);
                set_clone_query(&picker, "studio/other", cx);
                advance_search_debounce(cx);
                assert_eq!(requests.load(Ordering::Relaxed), 0);

                other.update(|window, _| window.activate_window());
                other.run_until_parked();
                other.dispatch_action(menu::Confirm);
            }
            cx.update(|window, _| window.activate_window());
            cx.run_until_parked();
            advance_search_debounce(cx);
            assert_eq!(requests.load(Ordering::Relaxed), usize::from(!cancel));
        }

        set_clone_query(&picker, "other", cx);
        cx.deactivate_window();
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 2);
    }

    fn draw_frames(count: usize, cx: &mut VisualTestContext) {
        for _ in 0..count {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
            });
            cx.run_until_parked();
        }
    }

    fn show_provider_menu(picker: &Entity<Picker<GitCloneDelegate>>, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/specific-overrides.json",
                cx,
            )
            .unwrap();
            cx.bind_keys(bindings);
        });
        cx.simulate_keystrokes("ctrl-shift-a");
        // PopoverMenu defers keyboard focus until the second frame.
        draw_frames(3, cx);
        picker.update_in(cx, |picker, window, cx| {
            assert!(picker.delegate.provider_menu_handle.is_focused(window, cx));
        });
    }

    #[gpui::test]
    async fn test_clone_picker_disables_provider_already_removed_on_disk(cx: &mut TestAppContext) {
        use git_hosting_providers::GITLAB_PUBLIC_BASE_URL;

        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        show_provider_menu(&picker, cx);
        cx.dispatch_action(menu::SelectFirst);
        cx.update(|window, cx| {
            // GitHub is still checked when we confirm, but an earlier write removes it first.
            let fs = picker.read(cx).delegate.fs.clone();
            update_settings_file(fs, cx, |settings, _| {
                let git = settings.git.get_or_insert_default();
                git.repository_search_providers = Some(vec![GITLAB_PUBLIC_BASE_URL.into()]);
            });
            window.dispatch_action(Box::new(menu::Confirm), cx);
        });
        cx.run_until_parked();
        picker.read_with(cx, |_, cx| {
            let git = &ProjectSettings::get_global(cx).git;
            assert_eq!(git.repository_search_providers, [GITLAB_PUBLIC_BASE_URL]);
        });
    }

    #[gpui::test]
    async fn test_clone_picker_respects_queued_opt_out_after_menu_closes(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        let resume_writes = cx.update(|_, cx| cx.global::<SettingsStore>().pause_file_updates());
        set_clone_query(&picker, "studio/canvas", cx);

        // Let the query finish waiting for earlier writes while the opt-out is still queued.
        let save_opt_out = cx.update(|_, cx| cx.global::<SettingsStore>().pause_file_updates());
        show_provider_menu(&picker, cx);
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::Confirm);
        cx.dispatch_action(menu::Cancel);
        picker.update_in(cx, |picker, window, cx| {
            assert!(!picker.delegate.provider_menu_handle.is_deployed());
            assert!(picker.focus_handle(cx).is_focused(window));
        });

        resume_writes.send(()).expect("settings queue closed");
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 0);

        save_opt_out.send(()).expect("settings queue closed");
        cx.run_until_parked();
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        cx.update(|_, cx| assert!(GitCloneDelegate::search_providers(cx).is_empty()));
    }

    #[gpui::test]
    async fn test_clone_picker_waits_for_opt_out_in_another_window(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, picker, requests, first) = setup_clone_picker(cx).await;
        let resume = first.read(|cx| cx.global::<SettingsStore>().pause_file_updates());
        set_clone_query(&picker, "studio/canvas", first);
        let save = first.read(|cx| cx.global::<SettingsStore>().pause_file_updates());

        let (_, other_picker, _, second) = add_clone_picker(&mut other_app).await;
        show_provider_menu(&other_picker, second);
        second.dispatch_action(menu::SelectFirst);
        second.dispatch_action(menu::Confirm);
        second.dispatch_action(menu::Cancel);
        first.update(|window, _| window.activate_window());
        first.run_until_parked();

        // The first window's wait marker precedes the second window's opt-out.
        resume.send(()).expect("settings queue closed");
        advance_search_debounce(first);
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        save.send(()).expect("settings queue closed");
        first.run_until_parked();
        advance_search_debounce(first);
        first.read(|cx| assert!(GitCloneDelegate::search_providers(cx).is_empty()));
        assert_eq!(requests.load(Ordering::Relaxed), 0);
    }

    #[gpui::test]
    async fn test_clone_picker_failed_opt_out_stays_off(cx: &mut TestAppContext) {
        let (workspace, picker, requests, cx) = setup_clone_picker(cx).await;
        let fs = picker.read_with(cx, |picker, _| picker.delegate.fs.clone());
        // A directory at the settings file path makes this write fail.
        fs.create_dir(paths::settings_file())
            .await
            .expect("failed to obstruct the settings file");
        let resume = cx.update(|_, cx| cx.global::<SettingsStore>().pause_file_updates());
        show_provider_menu(&picker, cx);
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::Confirm);
        cx.dispatch_action(menu::Cancel);
        resume.send(()).expect("settings queue closed");
        cx.run_until_parked();
        set_clone_query(&picker, "studio/canvas", cx);
        advance_search_debounce(cx);
        let notified = workspace.read_with(cx, |workspace, _| {
            workspace.has_notification(&NotificationId::unique::<GitCloneModal>())
        });
        assert_eq!((notified, requests.load(Ordering::Relaxed)), (true, 0));
    }

    #[gpui::test]
    async fn test_clone_picker_two_provider_clicks_before_redraw(cx: &mut TestAppContext) {
        use gpui::{MouseDownEvent, MouseUpEvent, PlatformInput};

        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        cx.update(|_, cx| set_user_settings(json!({}), cx));
        let resume = cx.read(|cx| cx.global::<SettingsStore>().pause_file_updates());
        set_clone_query(&picker, "studio/canvas", cx);
        show_provider_menu(&picker, cx);
        let position = cx
            .debug_bounds("MENU_ITEM-GitHub")
            .expect("GitHub row")
            .center();
        // Both clicks hit the same rendered checkbox before the menu redraws.
        cx.update(|window, cx| {
            for click_count in 1..=2 {
                let down = MouseDownEvent {
                    position,
                    click_count,
                    ..Default::default()
                };
                let up = MouseUpEvent {
                    position,
                    click_count,
                    ..Default::default()
                };
                window.dispatch_event(PlatformInput::MouseDown(down), cx);
                window.dispatch_event(PlatformInput::MouseUp(up), cx);
            }
        });
        resume.send(()).expect("settings queue closed");
        cx.run_until_parked();
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        cx.read(|cx| {
            let settings = cx
                .global::<SettingsStore>()
                .raw_user_settings()
                .expect("user settings");
            assert!(matches!(
                repository_search_providers(&settings.content),
                Some([])
            ));
        });
    }

    #[gpui::test]
    async fn test_clone_picker_queues_each_provider_toggle(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        cx.update(|_, cx| set_user_settings(json!({}), cx));
        set_clone_query(&picker, "studio/canvas", cx);
        show_provider_menu(&picker, cx);
        cx.dispatch_action(menu::SelectFirst);
        for initially_enabled in [false, true] {
            cx.update(|window, cx| {
                window.dispatch_action(Box::new(menu::Confirm), cx);
                window.dispatch_action(Box::new(menu::Confirm), cx);
            });
            cx.run_until_parked();
            advance_search_debounce(cx);
            assert_eq!(
                requests.load(Ordering::Relaxed),
                usize::from(initially_enabled)
            );
            cx.update(|_, cx| {
                let settings = cx.global::<SettingsStore>().raw_user_settings().unwrap();
                let git = settings.content.git.as_ref().unwrap();
                let providers = git.repository_search_providers.as_ref().unwrap();
                assert_eq!(providers.len(), usize::from(initially_enabled));
            });
            cx.dispatch_action(menu::Confirm);
            picker.read_with(cx, |picker, cx| {
                assert_eq!(
                    picker.delegate.enabled_providers(cx).count(),
                    usize::from(!initially_enabled)
                )
            });
        }
    }

    #[gpui::test]
    async fn test_clone_picker_keeps_menu_selection_when_git_is_disabled(cx: &mut TestAppContext) {
        use git_hosting_providers::{GITLAB_PUBLIC_BASE_URL, Gitlab};

        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        let fs = picker.update_in(cx, |picker, _, cx| {
            picker
                .delegate
                .providers
                .push(Arc::new(Gitlab::public_instance()));
            cx.notify();
            picker.delegate.fs.clone()
        });
        cx.run_until_parked();
        show_provider_menu(&picker, cx);
        cx.dispatch_action(menu::SelectLast);
        cx.update(|_, cx| {
            update_settings_file(fs, cx, |settings, _| {
                let git = settings.git.get_or_insert_default();
                git.enabled.get_or_insert_default().disable_git = Some(true);
            });
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.update(|_, cx| {
            let settings = cx.global::<SettingsStore>().merged_settings();
            let git = settings.git.as_ref().unwrap();
            assert_eq!(git.enabled.as_ref().unwrap().disable_git, Some(true));
            assert_eq!(
                git.repository_search_providers.as_ref().unwrap(),
                &[GITLAB_PUBLIC_BASE_URL]
            );
        });
    }

    #[gpui::test]
    async fn test_clone_picker_suppresses_search_while_git_is_disabled(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for query in ["studio/", "studio/c"] {
            set_clone_query(&picker, query, cx);
        }
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        for disabled in [true, false] {
            cx.update(|_, cx| {
                set_user_settings(
                    json!({"git": {
                        "disable_git": disabled, "enable_status": false, "enable_diff": false,
                        "repository_search_providers": ["https://github.com"]
                    }}),
                    cx,
                );
                let settings = cx.global::<SettingsStore>().merged_settings();
                let git = settings.git.as_ref().unwrap();
                assert_eq!(
                    git.repository_search_providers.as_ref().unwrap(),
                    &["https://github.com"]
                );
            });
            cx.run_until_parked();
            advance_search_debounce(cx);
            assert_eq!(
                requests.load(Ordering::Relaxed),
                if disabled { 1 } else { 2 }
            );
            picker.read_with(cx, |picker, _| {
                assert_eq!(
                    picker.delegate.suggestions[0].repo.clone_url,
                    if disabled {
                        "studio/c"
                    } else {
                        "https://github.com/studio/canvas.git"
                    }
                );
            });
        }
    }

    #[gpui::test]
    async fn test_clone_picker_keeps_local_components_private(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for input in [
            "src/../repo",
            "src/./repo",
            "src/.",
            "src/..",
            "src//repo",
            "src///repo",
        ] {
            set_clone_query(&picker, input, cx);
            advance_search_debounce(cx);
            assert_eq!(requests.load(Ordering::Relaxed), 0, "{input}");
            picker.read_with(cx, |picker, _| {
                assert_eq!(picker.delegate.suggestions[0].repo.clone_url, input);
            });
        }
    }

    #[gpui::test]
    async fn test_clone_picker_trims_only_the_search_query(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for input in ["./repo ", " studio/canvas ", "studio/canvas"] {
            set_clone_query(&picker, input, cx);
            picker.read_with(cx, |picker, _| {
                let suggestions = &picker.delegate.suggestions;
                assert_eq!(suggestions.last().unwrap().repo.clone_url, input);
                if input.starts_with('.') {
                    assert_eq!(requests.load(Ordering::Relaxed), 0);
                } else {
                    assert_eq!(suggestions[0].repo.name, "studio/canvas");
                    assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
                    assert_eq!(requests.load(Ordering::Relaxed), 1);
                }
            });
        }
    }

    #[gpui::test]
    async fn test_clone_suggestions_skip_partial_ssh_destinations(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for input in [
            "git@",
            "git@internal.example.com",
            "git@internal.example.com:",
            "internal.example.com:",
            "g:team/repo.git",
        ] {
            set_clone_query(&picker, input, cx);
            advance_search_debounce(cx);
            assert_eq!(requests.load(Ordering::Relaxed), 0, "{input}");
            picker.read_with(cx, |picker, _| {
                assert_eq!(
                    picker.delegate.suggestions[0].repo.clone_url.as_ref(),
                    input
                );
            });
        }
        set_clone_query(&picker, "zed-industries/zed", cx);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    async fn test_clone_suggestions_respect_provider_overrides(cx: &mut TestAppContext) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        cx.update(|_, cx| assert_eq!(repository_search_override(cx), None));
        let github = ["https://github.com"];
        for (user, platform) in [(&[][..], &github[..]), (&github[..], &[][..])] {
            let settings = json!({
                "git": {"repository_search_providers": user},
                (std::env::consts::OS): {"git": {"repository_search_providers": platform}}
            });
            cx.update(|_, cx| {
                set_user_settings(settings, cx);
                assert_eq!(repository_search_override(cx), Some(std::env::consts::OS));
                assert_eq!(
                    picker.read(cx).delegate.enabled_providers(cx).count(),
                    platform.len()
                );
            });
        }
    }

    #[gpui::test]
    async fn test_clone_picker_resumes_when_reopened_before_redraw(cx: &mut TestAppContext) {
        let (workspace, picker, requests, cx) = setup_clone_picker(cx).await;
        set_clone_query(&picker, "studio/", cx);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        set_clone_query(&picker, "studio/c", cx);
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.hide_modal(window, cx));
            window.dispatch_action(Box::new(workspace::ReopenLastPicker), cx);
        });
        cx.run_until_parked();
        advance_search_debounce(cx);
        workspace.read_with(cx, |workspace, cx| {
            let modal = workspace.active_modal::<GitCloneModal>(cx).unwrap();
            assert_eq!(modal.read(cx).picker, picker);
            assert_eq!(
                picker.read(cx).delegate.search_state,
                RepositorySearchState::Idle
            );
        });
        assert_eq!(requests.load(Ordering::Relaxed), 2);
    }

    #[gpui::test]
    async fn test_clone_picker_closes_provider_menu_when_stashed(cx: &mut TestAppContext) {
        let (workspace, picker, requests, cx) = setup_clone_picker(cx).await;
        cx.update(|_, cx| set_user_settings(json!({}), cx));
        set_clone_query(&picker, "studio/c", cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let menu = picker.read(cx).delegate.provider_menu_handle.clone();
            menu.show(window, cx);
            assert!(workspace.hide_modal(window, cx));
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            set_user_settings(
                json!({"git": {"repository_search_providers": ["https://github.com"]}}),
                cx,
            );
        });
        cx.run_until_parked();
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        picker.read_with(cx, |picker, _| {
            assert!(!picker.delegate.provider_menu_handle.is_deployed());
        });
        cx.dispatch_action(workspace::ReopenLastPicker);
        draw_frames(2, cx);
        advance_search_debounce(cx);
        picker.update_in(cx, |picker, window, cx| {
            assert!(picker.focus_handle(cx).is_focused(window));
        });
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    async fn test_clone_picker_cancels_in_flight_search_on_dismiss(cx: &mut TestAppContext) {
        let (workspace, picker, requests, cx) = setup_clone_picker(cx).await;
        let active = Arc::new(AtomicUsize::new(0));
        picker.update_in(cx, |picker, window, cx| {
            let requests = requests.clone();
            let active = active.clone();
            picker.delegate.http_client = FakeHttpClient::create(move |_| {
                let active = active.clone();
                let requests = requests.clone();
                async move {
                    requests.fetch_add(1, Ordering::Relaxed);
                    active.fetch_add(1, Ordering::Relaxed);
                    let _guard = util::defer(move || {
                        active.fetch_sub(1, Ordering::Relaxed);
                    });
                    futures::future::pending().await
                }
            });
            picker.set_query("studio/canvas", window, cx);
        });
        cx.run_until_parked();

        for attempt in 1..=3 {
            assert_eq!(requests.load(Ordering::Relaxed), attempt);
            assert_eq!(active.load(Ordering::Relaxed), 1);
            match attempt {
                1 => cx.dispatch_action(menu::Cancel),
                2 => workspace.update_in(cx, |workspace, window, cx| {
                    assert!(workspace.hide_modal(window, cx));
                }),
                _ => {
                    let row = cx.debug_bounds("clone-suggestion-0").unwrap().center();
                    cx.simulate_click(row, Modifiers::none());
                    cancel_destination_prompt(cx);
                }
            }
            cx.run_until_parked();
            assert_eq!(active.load(Ordering::Relaxed), 0);
            if attempt < 3 {
                cx.dispatch_action(workspace::ReopenLastPicker);
                advance_search_debounce(cx);
            }
        }
    }

    #[gpui::test]
    async fn test_clone_suggestions_resume_after_canceling_destination(cx: &mut TestAppContext) {
        let (workspace, picker, requests, cx) = setup_clone_picker(cx).await;
        set_clone_query(&picker, "studio/", cx);
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        set_clone_query(&picker, "studio/c", cx);
        cx.dispatch_action(menu::SelectNext);
        cx.run_until_parked();
        let selected = picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_state, RepositorySearchState::Searching);
            let selected = &delegate.suggestions[delegate.selected_index()];
            assert_eq!(selected.repo.name, "studio/canvas-kit");
            selected.repo.clone_url.clone()
        });
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        cancel_destination_prompt(cx);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<GitCloneModal>(cx).is_none());
            assert_eq!(
                picker.read(cx).delegate.search_state,
                RepositorySearchState::Interrupted
            );
        });
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.run_until_parked();
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.query(cx), "studio/c");
            assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
            let delegate = &picker.delegate;
            assert_eq!(
                delegate.suggestions[delegate.selected_index()]
                    .repo
                    .clone_url,
                selected
            );
        });
        // Enabling a provider refreshes the same query, just like reopening.
        picker.update_in(cx, |picker, _, cx| {
            enable_gitlab_search(picker, cx);
        });
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_state, RepositorySearchState::Searching);
            assert_eq!(
                delegate.suggestions[delegate.selected_index()]
                    .repo
                    .clone_url,
                selected
            );
        });
        set_clone_query(&picker, "studio/ca", cx);
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.selected_index(), 0);
        });
    }

    #[gpui::test]
    async fn test_clone_suggestions_respect_provider_changes(cx: &mut TestAppContext) {
        let (workspace, picker, requests, cx) = setup_clone_picker(cx).await;

        picker.update_in(cx, |picker, window, cx| {
            assert_eq!(picker.delegate.providers.len(), 1);
            assert_eq!(picker.delegate.enabled_providers(cx).count(), 1);
            assert!(picker.focus_handle(cx).is_focused(window));
            picker.set_query("first", window, cx);
        });
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        set_clone_query(&picker, "pending", cx);
        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker.delegate.search_state,
                RepositorySearchState::Searching
            );
        });
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.hide_modal(window, cx));
        });
        cx.update(|_, cx| set_user_settings(json!({}), cx));
        cx.run_until_parked();
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<GitCloneModal>(cx).is_some());
        });
        picker.update_in(cx, |picker, window, cx| {
            assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
            assert_eq!(picker.delegate.enabled_providers(cx).count(), 0);
            picker.set_query("after opt-out", window, cx);
        });
        cx.run_until_parked();
        advance_search_debounce(cx);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    async fn test_show_ref_picker_with_repository(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = setup_git_repo(cx).await;

        fs.set_status_for_repo(
            Path::new("/root/project/.git"),
            &[("src/main.rs", git::status::StatusCode::Modified.worktree())],
        );

        let (_project, workspace) = create_test_workspace(fs, cx).await;
        let cx = &mut VisualTestContext::from_window(*workspace, cx);

        let initial_modal_state = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<RefPickerModal>(cx).is_some()
            })
            .unwrap_or(false);

        let _ = workspace.update(cx, |workspace, window, cx| {
            show_ref_picker(workspace, &git::ViewCommit, window, cx);
        });

        let final_modal_state = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<RefPickerModal>(cx).is_some()
            })
            .unwrap_or(false);

        assert!(!initial_modal_state);
        assert!(final_modal_state);
    }

    #[gpui::test]
    async fn test_closing_window_with_ref_picker_releases_project(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = setup_git_repo(cx).await;
        fs.set_status_for_repo(
            Path::new("/root/project/.git"),
            &[("src/main.rs", git::status::StatusCode::Modified.worktree())],
        );
        let (project, workspace) = create_test_workspace(fs, cx).await;
        let cx = &mut VisualTestContext::from_window(*workspace, cx);
        let weak_project = project.downgrade();
        drop(project);

        workspace
            .update(cx, |workspace, window, cx| {
                show_ref_picker(workspace, &git::ViewCommit, window, cx);
                assert!(workspace.active_modal::<RefPickerModal>(cx).is_some());
                window.remove_window();
            })
            .unwrap();
        cx.run_until_parked();

        assert!(weak_project.upgrade().is_none());
    }

    #[gpui::test]
    async fn test_create_tag_at_head(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = setup_git_repo(cx).await;
        let commit = Oid::try_from("abcdef1234567890abcdef1234567890abcdef12")
            .expect("commit SHA should be valid");
        fs.set_head_for_repo(Path::new("/root/project/.git"), &[], commit.to_string());
        let (_project, workspace) = create_test_workspace(fs.clone(), cx).await;
        let cx = &mut VisualTestContext::from_window(*workspace, cx);
        cx.executor().run_until_parked();

        workspace
            .update(cx, |workspace, window, cx| {
                create_tag_at_head(workspace, window, cx);
            })
            .expect("workspace should exist");

        let modal = workspace
            .update(cx, |workspace, _, cx| {
                workspace.active_modal::<CreateTagModal>(cx)
            })
            .expect("workspace should exist")
            .expect("create tag modal should be open");
        assert_eq!(modal.read_with(cx, |modal, _| modal.commit), commit);
        assert!(modal.read_with(cx, |modal, _| modal.at_head));

        modal.update_in(cx, |modal, window, cx| {
            modal.editor.update(cx, |editor, cx| {
                editor.set_text("v1.0.0", window, cx);
            });
            modal.confirm(&Confirm, window, cx);
        });
        cx.run_until_parked();

        let tagged_commit = fs
            .with_git_state(Path::new("/root/project/.git"), false, |state| {
                state.refs.get("refs/tags/v1.0.0").cloned()
            })
            .expect("fake git state should exist");
        assert_eq!(tagged_commit, Some(commit.to_string()));
    }

    #[gpui::test]
    async fn test_create_tag_from_commit_context_menu(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = setup_git_repo(cx).await;
        let head = Oid::try_from("abcdef1234567890abcdef1234567890abcdef12")
            .expect("HEAD SHA should be valid");
        let selected_commit = Oid::try_from("1234567890abcdef1234567890abcdef12345678")
            .expect("selected commit SHA should be valid");
        fs.set_head_for_repo(Path::new("/root/project/.git"), &[], head.to_string());
        let (_project, workspace) = create_test_workspace(fs.clone(), cx).await;
        let cx = &mut VisualTestContext::from_window(*workspace, cx);
        cx.executor().run_until_parked();

        let (repository, focus_handle, workspace_handle) = workspace
            .update(cx, |workspace, _, cx| {
                let repository = workspace
                    .project()
                    .read(cx)
                    .active_repository(cx)
                    .expect("active repository should exist");
                (repository, workspace.focus_handle(cx), cx.weak_entity())
            })
            .expect("workspace should exist");
        let context_menu = cx.update(|window, cx| {
            commit_context_menu::commit_context_menu(
                commit_context_menu::CommitContextMenuData {
                    sha: selected_commit,
                    tag_names: Vec::new(),
                },
                commit_context_menu::CommitContextMenuSource::GitPanel,
                None,
                focus_handle,
                None,
                Some(repository.downgrade()),
                workspace_handle,
                window,
                cx,
            )
        });

        context_menu.update_in(cx, |menu, window, cx| {
            menu.select_first(&menu::SelectFirst, window, cx);
            menu.select_next(&menu::SelectNext, window, cx);
            menu.select_next(&menu::SelectNext, window, cx);
            menu.confirm(&Confirm, window, cx);
        });

        let modal = workspace
            .update(cx, |workspace, _, cx| {
                workspace.active_modal::<CreateTagModal>(cx)
            })
            .expect("workspace should exist")
            .expect("create tag modal should be open");
        assert_eq!(
            modal.read_with(cx, |modal, _| modal.commit),
            selected_commit
        );
        assert!(!modal.read_with(cx, |modal, _| modal.at_head));

        modal.update_in(cx, |modal, window, cx| {
            modal.editor.update(cx, |editor, cx| {
                editor.set_text("v1.0.0", window, cx);
            });
            modal.confirm(&Confirm, window, cx);
        });
        cx.run_until_parked();

        let tagged_commit = fs
            .with_git_state(Path::new("/root/project/.git"), false, |state| {
                state.refs.get("refs/tags/v1.0.0").cloned()
            })
            .expect("fake git state should exist");
        assert_eq!(tagged_commit, Some(selected_commit.to_string()));
    }
}
