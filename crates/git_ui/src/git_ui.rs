use anyhow::anyhow;
use commit_modal::CommitModal;
use editor::{Editor, actions::DiffClipboardWithSelectionData};
use futures::{StreamExt as _, stream::FuturesUnordered};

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
    repository_search_enabled, repository_search_override, set_repository_search_enabled,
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
use settings::{Settings as _, SettingsStore, update_settings_file};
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

use std::{collections::HashMap, sync::Arc, time::Duration};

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
        let delegate = GitCloneDelegate {
            modal: cx.entity().downgrade(),
            panel,
            http_client,
            fs,
            providers,
            provider_menu_handle: PopoverMenuHandle::default(),
            suggestions: Vec::new(),
            cached_searches: HashMap::default(),
            search_errors: Vec::new(),
            search_state: RepositorySearchState::Idle,
            has_searched_providers: false,
            search_generation: 0,
            input: String::new(),
            selected_repo_url: None,
            pressed_repo: None,
        };
        let picker = cx.new(|cx| {
            let picker = Picker::uniform_list(delegate, window, cx)
                .max_height(rems(18.))
                .show_scrollbar(true);
            cx.on_focus(&picker.focus_handle(cx), window, |picker, window, cx| {
                if picker.delegate.search_state == RepositorySearchState::Interrupted {
                    picker.refresh(window, cx);
                }
            })
            .detach();
            let mut previous = ProjectSettings::get_global(cx)
                .git
                .repository_search_providers
                .clone();
            cx.observe_global_in::<SettingsStore>(window, move |picker, window, cx| {
                let current = &ProjectSettings::get_global(cx)
                    .git
                    .repository_search_providers;
                if *current != previous {
                    previous.clone_from(current);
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
        // Confirm can drop the pending search task before it clears the loading indicator.
        self.picker.update(cx, |picker, _| {
            let delegate = &mut picker.delegate;
            if delegate.search_state == RepositorySearchState::Searching {
                delegate.search_generation = delegate.search_generation.wrapping_add(1);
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
    suggestions: Vec<clone_suggestions::CloneSuggestion>,
    cached_searches: HashMap<String, clone_suggestions::SearchCache>,
    search_errors: Vec<SharedString>,
    search_state: RepositorySearchState,
    has_searched_providers: bool,
    search_generation: usize,
    input: String,
    selected_repo_url: Option<SharedString>,
    pressed_repo: Option<(gpui::MouseButton, SharedString)>,
}

impl GitCloneDelegate {
    fn enabled_providers<'a>(
        &'a self,
        cx: &'a App,
    ) -> impl Iterator<Item = &'a Arc<dyn GitHostingProvider + Send + Sync>> {
        let enabled = &ProjectSettings::get_global(cx)
            .git
            .repository_search_providers;
        self.providers.iter().filter(move |provider| {
            repository_search_enabled(enabled, provider.base_url().as_str())
        })
    }

    fn refresh_suggestions(&mut self, cx: &App) -> Vec<Arc<dyn GitHostingProvider + Send + Sync>> {
        let mut suggestions = clone_suggestions::for_input(&self.input);
        let query = self.input.trim();
        let mut providers_to_search = Vec::new();
        if clone_suggestions::is_search_query(query) {
            let can_request = clone_suggestions::should_search_providers(query);
            for provider in self.enabled_providers(cx) {
                let cached = self.cached_searches.get(provider.base_url().as_str());
                let exact =
                    cached.is_some_and(|cache| cache.append_matches(query, &mut suggestions));
                if can_request && !exact {
                    providers_to_search.push(provider.clone());
                }
            }
            clone_suggestions::rank(&mut suggestions, query, self.selected_repo_url.as_ref());
        }
        self.suggestions = suggestions;
        providers_to_search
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
        self.selected_repo_url
            .as_ref()
            .and_then(|url| {
                self.suggestions
                    .iter()
                    .position(|item| &item.repo_url == url)
            })
            .unwrap_or(0)
    }

    fn set_selected_index(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_repo_url = self
            .suggestions
            .get(index)
            .map(|item| item.repo_url.clone());
        cx.notify();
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

        let fs = self.fs.clone();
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
                    Tooltip::text("Configure Repository Search Providers"),
                )
                .anchor(gpui::Anchor::TopRight)
                .menu(move |window, cx| {
                    let fs = fs.clone();
                    let providers = providers.clone();
                    let menu =
                        ContextMenu::build_persistent(window, cx, move |mut menu, _window, cx| {
                            menu = menu.header("Search Providers");
                            let override_source = repository_search_override(cx);
                            if let Some(source) = override_source {
                                menu = menu.label(format!("Set by {source}"));
                            }
                            // Show saved choices even while Git suppresses all requests.
                            let git = cx
                                .global::<SettingsStore>()
                                .merged_settings()
                                .git
                                .as_ref()
                                .unwrap();
                            if git.enabled.as_ref().unwrap().disable_git.unwrap_or(false) {
                                menu = menu.label("Git is disabled");
                            }
                            let enabled = git
                                .repository_search_providers
                                .as_deref()
                                .unwrap_or_default();

                            for provider in &providers {
                                let provider_name = provider.name();
                                let provider_url = provider.base_url().to_string();
                                let is_enabled = repository_search_enabled(enabled, &provider_url);
                                let fs = fs.clone();
                                menu = menu.toggleable_entry_disabled_when(
                                    provider_name,
                                    is_enabled,
                                    override_source.is_some(),
                                    IconPosition::End,
                                    None,
                                    move |_, cx| {
                                        let provider_url = provider_url.clone();
                                        update_settings_file(
                                            fs.clone(),
                                            cx,
                                            move |settings, cx| {
                                                set_repository_search_enabled(
                                                    settings,
                                                    &provider_url,
                                                    !is_enabled,
                                                    cx,
                                                );
                                            },
                                        );
                                    },
                                );
                            }

                            menu
                        });
                    menu.update(cx, |_, cx| {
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

    fn has_another_open_menu(&self, window: &Window, cx: &App) -> bool {
        self.provider_menu_handle.is_deployed() || self.provider_menu_handle.is_focused(window, cx)
    }

    fn update_matches(
        &mut self,
        input: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.search_generation = self.search_generation.wrapping_add(1);
        let search_generation = self.search_generation;
        if self.input != input {
            self.input = input;
            self.selected_repo_url = None;
        }
        self.search_errors.clear();
        self.search_state = RepositorySearchState::Idle;

        let mut providers_to_search = self.refresh_suggestions(cx);
        if providers_to_search.is_empty() {
            return Task::ready(());
        }

        let query = self.input.trim().to_owned();
        self.search_state = RepositorySearchState::Searching;
        let should_debounce = self.has_searched_providers;
        self.has_searched_providers = true;
        cx.notify();
        let http_client = self.http_client.clone();
        cx.spawn_in(window, async move |picker, cx| {
            if should_debounce {
                cx.background_executor()
                    .timer(REPOSITORY_SEARCH_DEBOUNCE)
                    .await;
            }
            // A dismissed picker can stay alive for Reopen Last Picker.
            let can_search = picker.update_in(cx, |picker, window, cx| {
                if picker.delegate.search_generation != search_generation {
                    return false;
                }
                if !picker.focus_handle(cx).is_focused(window)
                    && !picker.delegate.has_another_open_menu(window, cx)
                {
                    picker.delegate.search_state = RepositorySearchState::Interrupted;
                    cx.notify();
                    return false;
                }
                let enabled = &ProjectSettings::get_global(cx)
                    .git
                    .repository_search_providers;
                providers_to_search.retain(|provider| {
                    repository_search_enabled(enabled, provider.base_url().as_str())
                });
                if providers_to_search.is_empty() {
                    picker.delegate.search_state = RepositorySearchState::Idle;
                    cx.notify();
                    return false;
                }
                true
            });
            if !can_search.unwrap_or(false) {
                return;
            }
            let mut searches = FuturesUnordered::new();
            for provider in providers_to_search {
                let http_client = http_client.clone();
                let search_query = query.clone();
                searches.push(cx.background_spawn(async move {
                    let result = provider
                        .search_repositories(&search_query, http_client)
                        .await;
                    (provider.name(), provider.base_url().to_string(), result)
                }));
            }

            while let Some((provider_name, provider_url, search_result)) = searches.next().await {
                let current = picker.update(cx, |picker, cx| {
                    if picker.delegate.search_generation != search_generation {
                        return false;
                    }
                    match search_result {
                        Ok(results) => {
                            let search_suggestions = results
                                .into_iter()
                                .map(|result| {
                                    clone_suggestions::CloneSuggestion::from_search_result(
                                        result,
                                        &provider_name,
                                    )
                                })
                                .collect::<Vec<_>>();
                            picker
                                .delegate
                                .cached_searches
                                .entry(provider_url)
                                .or_default()
                                .insert(&query, search_suggestions);
                        }
                        Err(error) => {
                            log::debug!(
                                "failed to fetch {provider_name} clone suggestions: {error:#}"
                            );
                            picker
                                .delegate
                                .search_errors
                                .push(format!("{provider_name} search failed: {error:#}").into());
                        }
                    }
                    picker.delegate.refresh_suggestions(cx);
                    if searches.is_empty() {
                        picker.delegate.search_state = RepositorySearchState::Idle;
                    }
                    cx.notify();
                    true
                });
                if !current.unwrap_or(false) {
                    break;
                }
            }
        })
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
        let Some(suggestion) = self.suggestions.get(self.selected_index()) else {
            return;
        };
        self.panel.update(cx, |panel, cx| {
            panel.git_clone(suggestion.repo_url.to_string(), window, cx);
        });
        self.dismissed(window, cx);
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
        let repo_url = suggestion.repo_url.clone();
        let item = ListItem::new(("clone-suggestion", index))
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child(Label::new(suggestion.title.clone()).truncate())
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .when_some(suggestion.provider.clone(), |this, provider| {
                                this.child(
                                    Label::new(provider)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(Label::new("·").size(LabelSize::Small).color(Color::Muted))
                            })
                            .child(
                                Label::new(suggestion.detail.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                    ),
            );

        // Picker confirms by index on mouse up. A provider may have replaced
        // that row since the press, including the literal clone source.
        Some(
            div()
                .debug_selector(move || format!("clone-suggestion-{index}"))
                // Discard a previous press that was released outside the list.
                // This runs during capture, before the pressed row's handler below.
                .on_mouse_down_out(cx.listener(|picker, _, _, _| {
                    picker.delegate.pressed_repo = None;
                }))
                .on_any_mouse_down(cx.listener(
                    move |picker, event: &gpui::MouseDownEvent, _, _| {
                        picker.delegate.pressed_repo = Some((event.button, repo_url.clone()));
                    },
                ))
                .capture_any_mouse_up(cx.listener(
                    move |picker, event: &gpui::MouseUpEvent, _, cx| {
                        let cancel = match picker.delegate.pressed_repo.take() {
                            Some((button, url)) => {
                                button != event.button
                                    || picker
                                        .delegate
                                        .suggestions
                                        .get(index)
                                        .is_none_or(|item| item.repo_url != url)
                            }
                            // Only a right-button release can confirm without a press.
                            // Let the query editor finish its own drags.
                            None => event.button == gpui::MouseButton::Right,
                        };
                        if cancel {
                            cx.stop_propagation();
                        }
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
    use language::language_settings::AllLanguageSettings;
    use project::project_settings::ProjectSettings;
    use project::{FakeFs, Project, WorktreeSettings};
    use serde_json::json;
    use settings::SettingsStore;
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
        use http_client::{AsyncBody, FakeHttpClient, Response};

        init_test(cx);
        cx.update(language_model::init);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let (window, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = window.read_with(cx, |window, _| window.workspace().clone());
        let requests = Arc::new(AtomicUsize::new(0));
        let client = FakeHttpClient::create({
            let requests = requests.clone();
            move |_| {
                requests.fetch_add(1, Ordering::Relaxed);
                async {
                    Ok(Response::builder().body(AsyncBody::from(r#"{"items":[
                        {"full_name":"studio/canvas-kit","clone_url":"https://github.com/studio/canvas-kit.git","private":false},
                        {"full_name":"studio/canvas","clone_url":"https://github.com/studio/canvas.git","private":false}
                    ]}"#))?)
                }
            }
        });
        let picker = workspace.update_in(cx, |workspace, window, cx| {
            let registry = GitHostingProviderRegistry::default_global(cx);
            registry.register_hosting_provider(Arc::new(Github::public_instance()));
            registry.set_setting_providers([Arc::new(Github::public_instance()) as _]);
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{"git":{"repository_search_providers":["https://github.com"]}}"#,
                        cx,
                    )
                    .unwrap();
            });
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
            picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
            cx.run_until_parked();
            // Verify what is visible before the network request even starts.
            picker.read_with(cx, |picker, _| {
                let delegate = &picker.delegate;
                assert_eq!(delegate.suggestions[0].title, "studio/canvas", "{query}");
                assert_eq!(
                    delegate.suggestions[1].title, "studio/canvas-kit",
                    "{query}"
                );
                if requests.load(Ordering::Relaxed) < request_count {
                    assert_eq!(delegate.search_state, RepositorySearchState::Searching);
                } else {
                    assert_eq!(delegate.search_state, RepositorySearchState::Idle);
                }
            });
            cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| {
                let delegate = &picker.delegate;
                assert_eq!(delegate.selected_index(), 0);
                assert_eq!(
                    delegate.suggestions[0].repo_url,
                    "https://github.com/studio/canvas.git"
                );
                assert_eq!(delegate.suggestions[1].title, "studio/canvas-kit");
                assert_eq!(delegate.suggestions[2].repo_url, query);
            });
            assert_eq!(requests.load(Ordering::Relaxed), request_count, "{query}");
        }
    }

    #[gpui::test]
    async fn test_clone_picker_filters_cached_results_during_rapid_typing(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for query in ["studio/", "studio/c", "studio/ca", "studio/can"] {
            picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| {
                assert_eq!(
                    picker.delegate.suggestions[0].title, "studio/canvas",
                    "{query}"
                );
            });
            assert_eq!(requests.load(Ordering::Relaxed), 1);
        }
        cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 2);

        for query in ["studio/x", "other/c", "./studio/c"] {
            picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| {
                assert_eq!(picker.delegate.suggestions.len(), 1);
                assert_eq!(picker.delegate.suggestions[0].repo_url, query);
            });
        }
    }

    #[gpui::test]
    async fn test_clone_picker_keeps_cached_matches_below_request_threshold(
        cx: &mut TestAppContext,
    ) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for query in ["canvas", "ca", "c"] {
            picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| {
                assert_eq!(
                    picker.delegate.suggestions[0].title, "studio/canvas",
                    "{query}"
                );
                assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
            });
        }
        cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        picker.update_in(cx, |picker, window, cx| picker.set_query("", window, cx));
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert!(picker.delegate.suggestions.is_empty())
        });
    }

    #[gpui::test]
    async fn test_clone_picker_shows_each_provider_as_it_finishes(cx: &mut TestAppContext) {
        use futures::FutureExt as _;
        use git_hosting_providers::Gitlab;
        use http_client::{AsyncBody, FakeHttpClient, Response};

        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        let (finish_gitlab, wait) = futures::channel::oneshot::channel::<()>();
        let wait = wait.map(|_| ()).shared();
        let client = FakeHttpClient::create(move |request| {
            let wait = wait.clone();
            async move {
                let body = if request.uri().host() == Some("gitlab.com") {
                    wait.await;
                    r#"[{"path_with_namespace":"studio/canvas","http_url_to_repo":"https://gitlab.com/studio/canvas.git","visibility":"public"}]"#
                } else {
                    r#"{"items":[{"full_name":"studio/canvas-kit","clone_url":"https://github.com/studio/canvas-kit.git","private":false}]}"#
                };
                Ok(Response::builder().body(AsyncBody::from(body))?)
            }
        });
        picker.update_in(cx, |picker, _, _| {
            picker.delegate.http_client = client;
            picker
                .delegate
                .providers
                .push(Arc::new(Gitlab::public_instance()));
        });
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(
                    r#"{"git":{"repository_search_providers":["https://github.com","https://gitlab.com"]}}"#,
                    cx,
                ).unwrap();
            });
        });
        cx.run_until_parked();
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("canvas", window, cx)
        });
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.suggestions[0].title, "studio/canvas-kit");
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
            assert_eq!(picker.delegate.suggestions[0].title, "studio/canvas");
            assert_eq!(picker.delegate.suggestions[1].title, "studio/canvas-kit");
            assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
        });
        cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert!(!cx.did_prompt_for_paths(), "the pressed repository moved");

        // A new click on the updated row should still open the destination prompt.
        cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|_| None);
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
        picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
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
    }

    #[gpui::test]
    async fn test_clone_picker_cancels_click_when_entered_repository_moves(
        cx: &mut TestAppContext,
    ) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("first", window, cx)
        });
        cx.run_until_parked();

        for (query, button) in [("canvas", MouseButton::Left), ("kit", MouseButton::Right)] {
            picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| {
                assert_eq!(picker.delegate.suggestions[0].repo_url, query);
            });
            let position = cx.debug_bounds("clone-suggestion-0").unwrap().center();
            // The picker also handles right-button releases without a preceding click.
            cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::none());
            cx.run_until_parked();
            assert!(!cx.did_prompt_for_paths());
            cx.simulate_mouse_down(position, button, Modifiers::none());
            cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
            cx.run_until_parked();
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
        use http_client::{AsyncBody, FakeHttpClient, Response};

        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("studio/", window, cx)
        });
        cx.run_until_parked();
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.http_client = FakeHttpClient::create(|_| async {
                let items = (0..8)
                    .map(|i| {
                        json!({
                            "full_name": format!("studio/ca{i}"),
                            "clone_url": format!("https://github.com/studio/ca{i}.git"),
                            "private": false,
                        })
                    })
                    .collect::<Vec<_>>();
                Ok(Response::builder()
                    .body(AsyncBody::from(json!({"items": items}).to_string()))?)
            });
            picker.set_query("studio/ca", window, cx);
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::SelectNext);
        cx.run_until_parked();
        let selected = picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_state, RepositorySearchState::Searching);
            let item = &delegate.suggestions[delegate.selected_index()];
            assert_eq!(item.title, "studio/canvas-kit");
            item.repo_url.clone()
        });
        cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_state, RepositorySearchState::Idle);
            assert_eq!(delegate.suggestions[0].title, "studio/ca0");
            assert_eq!(delegate.suggestions.len(), 9);
            assert_eq!(
                delegate.suggestions[delegate.selected_index()].repo_url,
                selected
            );
        });
    }

    #[gpui::test]
    async fn test_clone_picker_preserves_explicit_selection_when_results_arrive(
        cx: &mut TestAppContext,
    ) {
        let (_, picker, _, cx) = setup_clone_picker(cx).await;
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("studio/canvas", window, cx)
        });
        cx.run_until_parked();
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("canvas", window, cx)
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::SelectNext);
        cx.run_until_parked();
        cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.suggestions[0].title, "studio/canvas");
            assert_eq!(
                delegate.suggestions[delegate.selected_index()].repo_url,
                "canvas"
            );
        });
    }

    #[gpui::test]
    async fn test_clone_picker_suppresses_search_while_git_is_disabled(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for query in ["studio/", "studio/c"] {
            picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
            cx.run_until_parked();
        }
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        for disabled in [true, false] {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    let settings = json!({"git": {
                        "disable_git": disabled, "enable_status": false, "enable_diff": false,
                        "repository_search_providers": ["https://github.com"]
                    }});
                    store.set_user_settings(&settings.to_string(), cx).unwrap();
                    assert_eq!(
                        store
                            .merged_settings()
                            .git
                            .as_ref()
                            .unwrap()
                            .repository_search_providers
                            .as_ref()
                            .unwrap(),
                        &["https://github.com"]
                    );
                });
            });
            cx.run_until_parked();
            cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
            cx.run_until_parked();
            assert_eq!(
                requests.load(Ordering::Relaxed),
                if disabled { 1 } else { 2 }
            );
            picker.read_with(cx, |picker, _| {
                assert_eq!(
                    picker.delegate.suggestions[0].repo_url,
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
            picker.update_in(cx, |picker, window, cx| picker.set_query(input, window, cx));
            cx.run_until_parked();
            cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
            cx.run_until_parked();
            assert_eq!(requests.load(Ordering::Relaxed), 0, "{input}");
            picker.read_with(cx, |picker, _| {
                assert_eq!(picker.delegate.suggestions[0].repo_url, input);
            });
        }
    }

    #[gpui::test]
    async fn test_clone_picker_trims_only_the_search_query(cx: &mut TestAppContext) {
        let (_, picker, requests, cx) = setup_clone_picker(cx).await;
        for input in ["./repo ", " studio/canvas ", "studio/canvas"] {
            picker.update_in(cx, |picker, window, cx| picker.set_query(input, window, cx));
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| {
                let suggestions = &picker.delegate.suggestions;
                assert_eq!(suggestions.last().unwrap().repo_url, input);
                if input.starts_with('.') {
                    assert_eq!(requests.load(Ordering::Relaxed), 0);
                } else {
                    assert_eq!(suggestions[0].title, "studio/canvas");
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
            picker.update_in(cx, |picker, window, cx| picker.set_query(input, window, cx));
            cx.run_until_parked();
            cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
            cx.run_until_parked();
            assert_eq!(requests.load(Ordering::Relaxed), 0, "{input}");
            picker.read_with(cx, |picker, _| {
                assert_eq!(picker.delegate.suggestions[0].repo_url.as_ref(), input);
            });
        }
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("zed-industries/zed", window, cx)
        });
        cx.run_until_parked();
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
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(&settings.to_string(), cx).unwrap();
                });
                assert_eq!(repository_search_override(cx), Some(std::env::consts::OS));
                assert_eq!(
                    picker.read(cx).delegate.enabled_providers(cx).count(),
                    platform.len()
                );
            });
        }
    }

    #[gpui::test]
    async fn test_clone_suggestions_resume_after_canceling_destination(cx: &mut TestAppContext) {
        let (workspace, picker, requests, cx) = setup_clone_picker(cx).await;
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("studio/", window, cx)
        });
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("studio/c", window, cx)
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::SelectNext);
        cx.run_until_parked();
        let selected = picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_state, RepositorySearchState::Searching);
            let selected = &delegate.suggestions[delegate.selected_index()];
            assert_eq!(selected.title, "studio/canvas-kit");
            selected.repo_url.clone()
        });
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|_| None);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<GitCloneModal>(cx).is_none());
            assert_eq!(
                picker.read(cx).delegate.search_state,
                RepositorySearchState::Interrupted
            );
        });
        cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.run_until_parked();
        cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.query(cx), "studio/c");
            assert_eq!(picker.delegate.search_state, RepositorySearchState::Idle);
            let delegate = &picker.delegate;
            assert_eq!(
                delegate.suggestions[delegate.selected_index()].repo_url,
                selected
            );
        });
        // Enabling a provider refreshes the same query, just like reopening.
        picker.update_in(cx, |picker, _, cx| {
            picker.delegate.providers.push(Arc::new(git_hosting_providers::Gitlab::public_instance()));
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(
                    r#"{"git":{"repository_search_providers":["https://github.com","https://gitlab.com"]}}"#,
                    cx,
                ).unwrap();
            });
        });
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.search_state, RepositorySearchState::Searching);
            assert_eq!(
                delegate.suggestions[delegate.selected_index()].repo_url,
                selected
            );
        });
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("studio/ca", window, cx)
        });
        cx.run_until_parked();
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

        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("pending", window, cx)
        });
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker.delegate.search_state,
                RepositorySearchState::Searching
            );
        });
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.hide_modal(window, cx));
        });
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings("{}", cx).unwrap();
            });
        });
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
        cx.executor().advance_clock(2 * REPOSITORY_SEARCH_DEBOUNCE);
        cx.run_until_parked();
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
