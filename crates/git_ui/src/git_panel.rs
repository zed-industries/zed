mod branch_mode;
pub(crate) mod commit_editor_history;
use commit_editor_history::{CommitEditorHistory, loading_commit_messages};

use git_ui_core::askpass_modal::AskPassModal;
pub(crate) use git_ui_core::notifications::{open_output, show_error_toast};
use language_model_selector::{LanguageModelSelector, language_model_picker, toggle_in_settings};

use crate::branch_diff::BranchDiff;
use crate::commit_context_menu::{
    CommitContextMenuData, CommitContextMenuSource, commit_context_menu,
};
use crate::commit_modal::CommitModal;
use crate::commit_tooltip::{CommitAvatar, CommitTooltip};
use crate::commit_view::CommitView;
use crate::git_panel_settings::GitPanelScrollbarAccessor;
use crate::project_diff::{Diff, ProjectDiff};
use crate::remote_output::{self, RemoteAction, SuccessMessage};
use crate::solo_diff_view::SoloDiffView;
use crate::staged_diff::StagedDiff;
use crate::unstaged_diff::UnstagedDiff;
use crate::{branch_picker, picker_prompt, render_remote_button};
use crate::{
    git_panel_settings::GitPanelSettings, git_status_icon, repository_selector::RepositorySelector,
};
use agent_settings::{AgentSettings, UserAgentsMd};
use anyhow::Context as _;
use askpass::AskPassDelegate;
use branch_mode::{BranchBase, ChangesMode};
use client::zed_urls;
use collections::{BTreeMap, HashMap, HashSet};
use db::kvp::KeyValueStore;
use editor::{Editor, EditorElement, EditorMode, MultiBuffer, MultiBufferOffset, SizingBehavior};
use editor::{EditorStyle, RewrapOptions};
use file_icons::FileIcons;
use futures::StreamExt as _;
use git::Oid;
use git::commit::ParsedCommitMessage;
use git::repository::{
    Branch, CommitData, CommitDetails, CommitOptions, CommitSummary, DiffType, FetchOptions,
    GitAccess, GitCommitTemplate, GitCommitter, InitialGraphCommitData, LogOrder, LogSource,
    PushOptions, Remote, RemoteCommandOutput, ResetMode, Upstream, UpstreamTracking,
    UpstreamTrackingStatus, get_git_committer,
};
use git::stash::GitStash;
use git::status::{DiffStat, StageStatus};
use git::{
    Amend, Commit, RestoreFile, Signoff, SkipHooks, ToggleStaged, repository::RepoPath,
    status::FileStatus,
};
use git::{
    ExpandCommitEditor, GitHostingProviderRegistry, GitRemote, RestoreTrackedFiles, StageAll,
    StashAll, StashApply, StashPop, StashStaged, StashTracked, ToggleCommitEditor,
    ToggleFillCommitEditor, TrashUntrackedFiles, UnstageAll, ViewFile, parse_git_remote_url,
};
use gpui::{
    AbsoluteLength, Action, Anchor, AnyElement, AsyncApp, AsyncWindowContext, ClickEvent,
    ClipboardItem, DismissEvent, Empty, Entity, EventEmitter, FocusHandle, Focusable, KeyContext,
    MouseButton, MouseDownEvent, Pixels, Point, PromptLevel, ReadGlobal, ScrollStrategy,
    Subscription, Task, TaskExt, TextStyle, UniformListScrollHandle, WeakEntity, actions, anchored,
    deferred, uniform_list,
};
use itertools::Itertools;
use language::{Buffer, BufferEvent, File};
use language_model::{
    CompletionIntent, Event as LanguageModelEvent, LanguageModelRegistry, LanguageModelRequest,
    LanguageModelRequestMessage, Role,
};
use menu;
use multi_buffer::ExcerptBoundaryInfo;
use notifications::status_toast::StatusToast;
use project::{
    Fs, Project, ProjectPath,
    git_store::{
        CommitDataState, GitStore, GitStoreEvent, Repository, RepositoryEvent, RepositoryId,
        diff_buffer_list::{BranchDiffEvent, DiffBase, DiffBufferList},
        pending_op,
    },
    project_settings::{GitPathStyle, ProjectSettings},
};
use prompt_store::RULES_FILE_NAMES;
use url::Url;

use serde::{Deserialize, Serialize};
use settings::{
    GitPanelClickBehavior, GitPanelCommitEditor, GitPanelGroupBy, GitPanelSortBy, Settings,
    SettingsStore, StatusStyle, update_settings_file,
};
use smallvec::SmallVec;
use std::cell::Cell;
use std::future::Future;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{sync::Arc, time::Duration};
use strum::{IntoEnumIterator, VariantNames};
use theme_settings::ThemeSettings;
use time::OffsetDateTime;
use ui::{
    ButtonLike, Checkbox, Chip, ContextMenu, ContextMenuEntry, Divider, DocumentationSide,
    ElevationIndex, IndentGuideColors, KeyBinding, PopoverMenu, PopoverMenuHandle,
    ProjectEmptyState, ScrollAxes, Scrollbars, SplitButton, Tab, TintColor, Tooltip, WithScrollbar,
    prelude::*,
};
use util::paths::PathStyle;
use util::{ResultExt, TryFutureExt, markdown::MarkdownInlineCode, maybe, rel_path::RelPath};
use workspace::SERIALIZATION_THROTTLE_TIME;
use workspace::{
    DraggedSelection, Item, ModalView, SelectedEntry, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    notifications::{DetachAndPromptErr, NotificationId, NotifyTaskExt},
};
use zed_actions::{
    DecreaseBufferFontSize, IncreaseBufferFontSize, ResetBufferFontSize,
    git_panel::ToggleFocus,
    workspace::{CopyPath, CopyRelativePath},
};

const GIT_PANEL_KEY: &str = "GitPanel";
const UPDATE_DEBOUNCE: Duration = Duration::from_millis(50);
const RECENT_COMMIT_COUNT: usize = 3;
// TODO: We should revise this part. It seems the indentation width is not aligned with the one in project panel
const TREE_INDENT: f32 = 16.0;
const MAX_HISTORY_TAG_CHIPS: usize = 3;
// Horizontal offset that aligns the tree indent guides with the row icon column.
const INDENT_GUIDE_LEFT_OFFSET: gpui::Pixels = gpui::px(19.);

actions!(
    git_panel,
    [
        /// Closes the git panel.
        Close,
        /// Toggles the git panel.
        Toggle,
        /// Focuses on the commit message editor.
        FocusEditor,
        /// Focuses on the changes list.
        FocusChanges,
        /// Select next git panel menu item, and show it in the diff view
        NextEntry,
        /// Select previous git panel menu item, and show it in the diff view
        PreviousEntry,
        /// Select first git panel menu item, and show it in the diff view
        FirstEntry,
        /// Select last git panel menu item, and show it in the diff view
        LastEntry,
        /// Toggles automatic co-author suggestions.
        ToggleFillCoAuthors,
        /// Sorts entries by path.
        SetSortByPath,
        /// Sorts entries by name.
        SetSortByName,
        /// Disables grouping entries by status.
        SetGroupByNone,
        /// Groups entries by status.
        SetGroupByStatus,
        /// Groups entries by staging state.
        SetGroupByStaging,
        /// Toggles showing entries in tree vs flat view.
        ToggleTreeView,
        /// Expands the selected entry to show its children.
        ExpandSelectedEntry,
        /// Recalls an older commit message in the commit editor.
        PrevCommitEditorHistoryEntry,
        /// Recalls a newer commit message in the commit editor.
        NextCommitEditorHistoryEntry,
        /// Collapses the selected entry to hide its children.
        CollapseSelectedEntry,
        /// View unstaged changes
        ViewUnstagedChanges,
        /// View staged changes
        ViewStagedChanges,
        /// Activates the Changes tab.
        ActivateChangesTab,
        /// Activates the History tab.
        ActivateHistoryTab,
        /// Shows the files changed on the current branch since its base branch.
        ShowBranchChanges,
        /// Shows the uncommitted changes.
        ShowUncommittedChanges,
        /// Picks a base branch and shows the files changed since it.
        CompareAgainstBase,
    ]
);

actions!(
    dev,
    [
        /// Shows the current git job queue debug state for the active repository.
        ShowGitJobQueue,
    ]
);

fn prompt<T>(
    msg: &str,
    detail: Option<&str>,
    window: &mut Window,
    cx: &mut App,
) -> Task<anyhow::Result<T>>
where
    T: IntoEnumIterator + VariantNames + 'static,
{
    let rx = window.prompt(PromptLevel::Info, msg, detail, T::VARIANTS, cx);
    cx.spawn(async move |_| Ok(T::iter().nth(rx.await?).unwrap()))
}

#[derive(strum::EnumIter, strum::VariantNames)]
#[strum(serialize_all = "title_case")]
enum TrashCancel {
    Trash,
    Cancel,
}

#[derive(Clone, Copy)]
struct GitPanelViewOptionsMenuState {
    sort_by: GitPanelSortBy,
    group_by: GitPanelGroupBy,
    tree_view: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StashKind {
    All,
    Tracked,
    Staged,
}

impl StashKind {
    fn title(self) -> &'static str {
        match self {
            StashKind::All => "Stash All",
            StashKind::Tracked => "Stash Tracked",
            StashKind::Staged => "Stash Staged",
        }
    }

    fn error_action(self) -> &'static str {
        match self {
            StashKind::All => "stash",
            StashKind::Tracked => "stash tracked",
            StashKind::Staged => "stash staged",
        }
    }
}

/// Prompts for an optional stash name. Confirming with an empty editor stashes
/// without `--message`, letting git generate its usual "WIP on ..." description.
struct StashMessageModal {
    editor: Entity<Editor>,
    panel: WeakEntity<GitPanel>,
    kind: StashKind,
}

impl StashMessageModal {
    fn new(
        panel: WeakEntity<GitPanel>,
        kind: StashKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Optionally provide a stash message", window, cx);
            editor
        });
        Self {
            editor,
            panel,
            kind,
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        let message = self.editor.read(cx).text(cx).trim().to_owned();
        let message = (!message.is_empty()).then_some(message);
        let kind = self.kind;
        self.panel
            .update(cx, |panel, cx| panel.perform_stash(kind, message, cx))
            .ok();
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for StashMessageModal {}
impl ModalView for StashMessageModal {}
impl Focusable for StashMessageModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for StashMessageModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("StashMessageModal")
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
                    .child(Headline::new(self.kind.title()).size(HeadlineSize::XSmall)),
            )
            .child(div().px_3().pb_3().w_full().child(self.editor.clone()))
    }
}

struct DraggedGitEntryView {
    icon: Option<SharedString>,
    filename: SharedString,
    entry_count: usize,
    click_offset: Point<Pixels>,
}

impl Render for DraggedGitEntryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = ThemeSettings::get_global(cx).ui_font.clone();
        h_flex()
            .font(ui_font)
            .pl(self.click_offset.x + px(12.))
            .pt(self.click_offset.y + px(12.))
            .child(
                h_flex()
                    .gap_1()
                    .py_1()
                    .px_2()
                    .rounded_lg()
                    .bg(cx.theme().colors().background)
                    .map(|this| {
                        if self.entry_count > 1 {
                            this.child(Label::new(format!("{} entries", self.entry_count)))
                        } else {
                            this.when_some(self.icon.clone(), |this, icon| {
                                this.child(Icon::from_path(icon))
                            })
                            .child(Label::new(self.filename.clone()))
                        }
                    }),
            )
    }
}

fn git_panel_context_menu(
    has_tracked_changes: bool,
    has_staged_tracked_changes: bool,
    has_staged_changes: bool,
    has_unstaged_changes: bool,
    has_new_changes: bool,
    has_untracked_files: bool,
    has_stash_items: bool,
    group_by: GitPanelGroupBy,
    include_copy_paths: bool,
    focus_handle: FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, |context_menu, _, cx| {
        context_menu
            .parent_key_context(GitPanel::list_key_context(GitPanelTab::Changes, cx))
            .context(focus_handle.clone())
            .action_disabled_when(!has_unstaged_changes, "Stage All", StageAll.boxed_clone())
            .action_disabled_when(!has_staged_changes, "Unstage All", UnstageAll.boxed_clone())
            .action_disabled_when(
                !has_staged_tracked_changes,
                "Restore All Changes",
                RestoreTrackedFiles.boxed_clone(),
            )
            .separator()
            .action_disabled_when(
                !(has_new_changes || has_tracked_changes),
                "Stash All",
                StashAll.boxed_clone(),
            )
            // Offer the stash variant that matches how the list is currently grouped,
            // so the menu mirrors the sections the user can actually see.
            .when(group_by == GitPanelGroupBy::Status, |context_menu| {
                context_menu.action_disabled_when(
                    !has_tracked_changes,
                    "Stash Tracked",
                    StashTracked.boxed_clone(),
                )
            })
            .when(group_by == GitPanelGroupBy::Staging, |context_menu| {
                context_menu.action_disabled_when(
                    !has_staged_changes,
                    "Stash Staged",
                    StashStaged.boxed_clone(),
                )
            })
            .action_disabled_when(!has_stash_items, "Stash Pop", StashPop.boxed_clone())
            .action("View Stash", zed_actions::git::ViewStash.boxed_clone())
            .when(include_copy_paths, |context_menu| {
                context_menu
                    .separator()
                    .action("Copy Path", CopyPath.boxed_clone())
                    .action("Copy Relative Path", CopyRelativePath.boxed_clone())
            })
            .separator()
            .action_disabled_when(
                !has_staged_tracked_changes,
                "Discard Tracked Changes",
                RestoreTrackedFiles.boxed_clone(),
            )
            .action_disabled_when(
                !has_untracked_files,
                "Trash Untracked Files",
                TrashUntrackedFiles.boxed_clone(),
            )
    })
}

fn git_panel_view_options_menu(
    focus_handle: FocusHandle,
    show_group_by: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    let view_options_menu_state = Rc::new(Cell::new(GitPanelViewOptionsMenuState {
        sort_by: GitPanelSettings::get_global(cx).sort_by,
        group_by: GitPanelSettings::get_global(cx).group_by,
        tree_view: GitPanelSettings::get_global(cx).tree_view,
    }));

    ContextMenu::build_persistent(window, cx, move |context_menu, _, cx| {
        let state = view_options_menu_state.get();

        context_menu
            .parent_key_context(GitPanel::list_key_context(GitPanelTab::Changes, cx))
            .context(focus_handle.clone())
            .header("View")
            .item({
                let view_options_menu_state = view_options_menu_state.clone();
                ContextMenuEntry::new("List")
                    .toggle(IconPosition::End, !state.tree_view)
                    .handler(move |window, cx| {
                        if state.tree_view {
                            view_options_menu_state.set(GitPanelViewOptionsMenuState {
                                tree_view: false,
                                ..state
                            });
                            window.dispatch_action(Box::new(ToggleTreeView), cx);
                        }
                    })
            })
            .item({
                let view_options_menu_state = view_options_menu_state.clone();
                ContextMenuEntry::new("Tree")
                    .toggle(IconPosition::End, state.tree_view)
                    .handler(move |window, cx| {
                        if !state.tree_view {
                            view_options_menu_state.set(GitPanelViewOptionsMenuState {
                                tree_view: true,
                                ..state
                            });
                            window.dispatch_action(Box::new(ToggleTreeView), cx);
                        }
                    })
            })
            .when(!state.tree_view, |this| {
                this.separator()
                    .header("Sort By")
                    .item({
                        let view_options_menu_state = view_options_menu_state.clone();
                        ContextMenuEntry::new("Path")
                            .toggle(IconPosition::End, state.sort_by == GitPanelSortBy::Path)
                            .handler(move |window, cx| {
                                if !state.tree_view {
                                    view_options_menu_state.set(GitPanelViewOptionsMenuState {
                                        sort_by: GitPanelSortBy::Path,
                                        ..state
                                    });
                                    window.dispatch_action(Box::new(SetSortByPath), cx);
                                }
                            })
                    })
                    .item({
                        let view_options_menu_state = view_options_menu_state.clone();
                        ContextMenuEntry::new("Name")
                            .toggle(IconPosition::End, state.sort_by == GitPanelSortBy::Name)
                            .handler(move |window, cx| {
                                if !state.tree_view {
                                    view_options_menu_state.set(GitPanelViewOptionsMenuState {
                                        sort_by: GitPanelSortBy::Name,
                                        ..state
                                    });
                                    window.dispatch_action(Box::new(SetSortByName), cx);
                                }
                            })
                    })
            })
            .when(show_group_by, |this| {
                this.separator()
                    .header("Group By")
                    .item({
                        let view_options_menu_state = view_options_menu_state.clone();
                        ContextMenuEntry::new("None")
                            .toggle(IconPosition::End, state.group_by == GitPanelGroupBy::None)
                            .handler(move |window, cx| {
                                if state.group_by != GitPanelGroupBy::None {
                                    view_options_menu_state.set(GitPanelViewOptionsMenuState {
                                        group_by: GitPanelGroupBy::None,
                                        ..state
                                    });
                                    window.dispatch_action(Box::new(SetGroupByNone), cx);
                                }
                            })
                    })
                    .item({
                        let view_options_menu_state = view_options_menu_state.clone();
                        ContextMenuEntry::new("Tracked & Untracked")
                            .toggle(IconPosition::End, state.group_by == GitPanelGroupBy::Status)
                            .handler(move |window, cx| {
                                if state.group_by != GitPanelGroupBy::Status {
                                    view_options_menu_state.set(GitPanelViewOptionsMenuState {
                                        group_by: GitPanelGroupBy::Status,
                                        ..state
                                    });
                                    window.dispatch_action(Box::new(SetGroupByStatus), cx);
                                }
                            })
                    })
                    .item({
                        let view_options_menu_state = view_options_menu_state.clone();
                        ContextMenuEntry::new("Staged & Unstaged")
                            .toggle(
                                IconPosition::End,
                                state.group_by == GitPanelGroupBy::Staging,
                            )
                            .handler(move |window, cx| {
                                if state.group_by != GitPanelGroupBy::Staging {
                                    view_options_menu_state.set(GitPanelViewOptionsMenuState {
                                        group_by: GitPanelGroupBy::Staging,
                                        ..state
                                    });
                                    window.dispatch_action(Box::new(SetGroupByStaging), cx);
                                }
                            })
                    })
            })
    })
}

// We only allow a single remote operation at a time to avoid concurrent
// credential prompts and competing ref/working-tree updates.
#[derive(Clone, Copy)]
pub(crate) enum RemoteOperationKind {
    Fetch,
    Pull,
    Push,
}

pub fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<GitPanel>(window, cx);
    });
    workspace.register_action(|workspace, _: &FocusEditor, window, cx| {
        if let Some(panel) = workspace.focus_panel::<GitPanel>(window, cx) {
            panel.update(cx, |panel, cx| panel.focus_editor(&FocusEditor, window, cx));
        }
    });
    workspace.register_action(|workspace, _: &Toggle, window, cx| {
        if !workspace.toggle_panel_focus::<GitPanel>(window, cx) {
            workspace.close_panel::<GitPanel>(window, cx);
        }
    });
    workspace.register_action(|workspace, _: &ExpandCommitEditor, window, cx| {
        CommitModal::toggle(workspace, None, window, cx)
    });
    workspace.register_action(|workspace, _: &ToggleFillCommitEditor, window, cx| {
        if let Some(panel) = workspace.panel::<GitPanel>(cx) {
            panel.update(cx, |panel, cx| {
                panel.toggle_fill_commit_editor(&Default::default(), window, cx)
            });
        }
    });
    workspace.register_action(|workspace, _: &ToggleCommitEditor, window, cx| {
        if let Some(panel) = workspace.panel::<GitPanel>(cx) {
            panel.update(cx, |panel, cx| {
                panel.toggle_commit_editor(&Default::default(), window, cx)
            });
        }
    });
    workspace.register_action(|workspace, action: &ShowBranchChanges, window, cx| {
        if let Some(panel) = workspace.focus_panel::<GitPanel>(window, cx) {
            panel.update(cx, |panel, cx| {
                panel.show_branch_changes(action, window, cx)
            });
        }
    });
    workspace.register_action(|workspace, action: &ShowUncommittedChanges, window, cx| {
        if let Some(panel) = workspace.focus_panel::<GitPanel>(window, cx) {
            panel.update(cx, |panel, cx| {
                panel.show_uncommitted_changes(action, window, cx)
            });
        }
    });
    workspace.register_action(|workspace, _: &CompareAgainstBase, window, cx| {
        if let Some(panel) = workspace.focus_panel::<GitPanel>(window, cx) {
            panel.update(cx, |panel, cx| panel.choose_branch_base(window, cx));
        }
    });
    workspace.register_action(|workspace, _: &git::Init, window, cx| {
        if let Some(panel) = workspace.panel::<GitPanel>(cx) {
            panel.update(cx, |panel, cx| panel.git_init(window, cx));
        }
    });
    workspace.register_action(|workspace, _: &ShowGitJobQueue, window, cx| {
        if let Some(panel) = workspace.panel::<GitPanel>(cx) {
            panel.update(cx, |panel, cx| {
                panel.show_git_job_queue(window, cx);
            });
        }
    });
}

#[derive(Debug, Clone)]
pub enum Event {
    Focus,
}

#[derive(Default, Serialize, Deserialize)]
struct SerializedGitPanel {
    #[serde(default)]
    signoff_enabled: bool,
    #[serde(default)]
    commit_messages: BTreeMap<String, SerializedCommitMessage>,
    /// `None` means the user never toggled it, so the setting decides.
    #[serde(default)]
    commit_editor_collapsed: Option<bool>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SerializedCommitMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_message: Option<String>,
    #[serde(default)]
    amend_pending: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum GitPanelTab {
    Changes,
    History,
}

#[derive(Debug, PartialEq, Eq, Clone)]
enum CommitHistory {
    Loading,
    /// A non-empty list can still grow on later fetches.
    /// An empty list means the repository has no commits.
    Loaded(Rc<[CommitHistoryEntry]>),
    Error(SharedString),
}

/// Discarding only unstaged changes leaves the index alone, so such an op says
/// nothing about whether the file is staged.
fn last_op_keeps_staged_changes(ops: &pending_op::PendingOps) -> bool {
    ops.ops
        .last()
        .is_some_and(|op| op.git_status == pending_op::GitStatus::RevertedUnstaged)
}

fn commit_history_from_response(
    entries: Rc<[CommitHistoryEntry]>,
    is_loading: bool,
    error: Option<SharedString>,
) -> CommitHistory {
    if !entries.is_empty() {
        CommitHistory::Loaded(entries)
    } else if let Some(error) = error {
        CommitHistory::Error(error)
    } else if is_loading {
        CommitHistory::Loading
    } else {
        CommitHistory::Loaded(Rc::from([]))
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Hash)]
enum Section {
    Conflict,
    Tracked,
    New,
    Staged,
    Unstaged,
    Branch,
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct GitHeaderEntry {
    header: Section,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct ProjectedChangeEntry {
    section: Section,
    index: usize,
}

/// Which changes discarding a file removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscardScope {
    /// Unstage and restore from `HEAD`, dropping staged and unstaged changes.
    All,
    /// Restore the working tree from the index, keeping staged changes.
    Unstaged,
}

/// A file to discard and which of its changes to drop.
#[derive(Debug, Clone)]
struct DiscardTarget {
    entry: GitStatusEntry,
    scope: DiscardScope,
}

impl DiscardTarget {
    fn new(entry: GitStatusEntry, scope: DiscardScope) -> Self {
        Self { entry, scope }
    }

    fn keeps_staged_changes(&self) -> bool {
        self.scope == DiscardScope::Unstaged && self.entry.status.staging().has_staged()
    }

    /// Whether discarding leaves nothing to restore, so the file is trashed.
    /// A newly added file still has its staged version when only unstaged
    /// changes are discarded.
    fn is_trashed(&self) -> bool {
        self.entry.status.is_created() && !self.keeps_staged_changes()
    }
}

/// What clicking a staging control should do.
///
/// In the "staged & unstaged" grouping, a partially staged file appears in both the
/// "Staged" and "Unstaged" sections at once, so a row's meaning comes from
/// the section it is rendered in rather than from the file's own state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageIntent {
    Stage,
    Unstage,
    Toggle,
}

impl StageIntent {
    fn for_section(section: Section) -> Self {
        match section {
            Section::Staged => StageIntent::Unstage,
            Section::Unstaged => StageIntent::Stage,
            _ => StageIntent::Toggle,
        }
    }

    /// Resolves to a concrete direction (`true` = stage), consulting the
    /// current stage status only when no section dictates one.
    fn resolve_with(self, stage_status: impl FnOnce() -> StageStatus) -> bool {
        match self {
            StageIntent::Stage => true,
            StageIntent::Unstage => false,
            StageIntent::Toggle => match stage_status() {
                StageStatus::Staged => false,
                StageStatus::Unstaged | StageStatus::PartiallyStaged => true,
            },
        }
    }

    fn checkbox_state(self, entry_state: impl FnOnce() -> ToggleState) -> ToggleState {
        match self {
            StageIntent::Stage => ToggleState::Unselected,
            StageIntent::Unstage => ToggleState::Selected,
            StageIntent::Toggle => entry_state(),
        }
    }

    fn label(self, stage_status: impl FnOnce() -> StageStatus) -> &'static str {
        if self.resolve_with(stage_status) {
            "Stage"
        } else {
            "Unstage"
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffTarget {
    Uncommitted,
    Staged,
    Unstaged,
}

impl GitHeaderEntry {
    pub fn contains(&self, status_entry: &GitStatusEntry, repo: &Repository) -> bool {
        let this = &self.header;
        let status = status_entry.status;
        match this {
            Section::Conflict => {
                repo.had_conflict_on_last_merge_head_change(&status_entry.repo_path)
            }
            Section::Tracked => !status.is_created(),
            Section::New => status.is_created(),
            // Conflicted files render only under the Conflict section, so the
            // Staged/Unstaged bulk operations must not sweep them up: "Unstage
            // All" would silently un-resolve conflicts, and "Stage All" would
            // silently mark them resolved.
            Section::Staged => {
                !repo.had_conflict_on_last_merge_head_change(&status_entry.repo_path)
                    && GitPanel::stage_status_for_entry(status_entry, repo).has_staged()
            }
            Section::Unstaged => {
                !repo.had_conflict_on_last_merge_head_change(&status_entry.repo_path)
                    && GitPanel::stage_status_for_entry(status_entry, repo).has_unstaged()
            }
            Section::Branch => false,
        }
    }
    pub fn title(&self) -> &'static str {
        match self.header {
            Section::Conflict => "Conflicts",
            Section::Tracked => "Tracked",
            Section::New => "Untracked",
            Section::Staged => "Staged",
            Section::Unstaged => "Unstaged",
            Section::Branch => "Branch Changes",
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
enum GitListEntry {
    Status(GitStatusEntry),
    TreeStatus(GitTreeStatusEntry),
    Directory(GitTreeDirEntry),
    Header(GitHeaderEntry),
    EmptySection(Section),
}

impl GitListEntry {
    fn status_entry(&self) -> Option<&GitStatusEntry> {
        match self {
            GitListEntry::Status(entry) => Some(entry),
            GitListEntry::TreeStatus(entry) => Some(&entry.entry),
            _ => None,
        }
    }

    fn directory_entry(&self) -> Option<&GitTreeDirEntry> {
        match self {
            GitListEntry::Directory(entry) => Some(entry),
            _ => None,
        }
    }

    /// Returns the tree indentation depth for this entry.
    fn depth(&self) -> usize {
        match self {
            GitListEntry::Directory(dir) => dir.depth,
            GitListEntry::TreeStatus(status) => status.depth,
            _ => 0,
        }
    }

    fn is_selectable(&self) -> bool {
        matches!(
            self,
            GitListEntry::Status(_) | GitListEntry::TreeStatus(_) | GitListEntry::Directory(_)
        )
    }

    fn repo_path(&self) -> Option<&RepoPath> {
        match self {
            GitListEntry::Status(entry) => Some(&entry.repo_path),
            GitListEntry::TreeStatus(entry) => Some(&entry.entry.repo_path),
            GitListEntry::Directory(entry) => Some(&entry.key.path),
            GitListEntry::Header(_) | GitListEntry::EmptySection(_) => None,
        }
    }
}

/// The identity a row contributes to the multi-selection: files select their
/// own row, directories select as a unit covering their descendants.
enum RowMark {
    File(TreeKey),
    Directory(TreeKey),
}

/// Identifies whether the current operation targets one file, one directory, or
/// multiple marked entries.
#[derive(Copy, Clone, PartialEq)]
enum SelectionTargetKind {
    File,
    Directory,
    Multiple,
}

/// A live shift-range gesture. Marks are recomputed as the base set plus
/// everything between the anchor and the cursor on every extension, so
/// reversing direction shrinks the range instead of growing it.
struct MarkRangeGesture {
    anchor_ix: usize,
    base_files: HashSet<TreeKey>,
    base_directories: HashSet<TreeKey>,
}

/// Tracks, while walking `entries` in display order, whether the current row
/// sits inside a directory that is part of the multi-selection.
#[derive(Default)]
struct MarkedDirectoryCoverage {
    covering_depth: Option<usize>,
}

impl MarkedDirectoryCoverage {
    /// Feeds the next row in display order; returns whether that row is
    /// inside a marked directory.
    fn observe(&mut self, entry: &GitListEntry, marked_directories: &HashSet<TreeKey>) -> bool {
        let depth = match entry {
            GitListEntry::Header(_) => {
                self.covering_depth = None;
                return false;
            }
            GitListEntry::Directory(directory) => {
                if self.covers(directory.depth) {
                    return true;
                }
                self.covering_depth = marked_directories
                    .contains(&directory.key)
                    .then_some(directory.depth);
                return false;
            }
            // Flat view has no directory rows.
            GitListEntry::Status(_) => return false,
            GitListEntry::TreeStatus(status) => status.depth,
            GitListEntry::EmptySection(_) => return false,
        };
        if self.covers(depth) {
            true
        } else {
            self.covering_depth = None;
            false
        }
    }

    fn covers(&self, depth: usize) -> bool {
        self.covering_depth
            .is_some_and(|covering_depth| depth > covering_depth)
    }
}

enum GitPanelViewMode {
    Flat,
    Tree(TreeViewState),
}

impl GitPanelViewMode {
    fn from_settings(cx: &App) -> Self {
        if GitPanelSettings::get_global(cx).tree_view {
            GitPanelViewMode::Tree(TreeViewState::default())
        } else {
            GitPanelViewMode::Flat
        }
    }

    fn tree_state(&self) -> Option<&TreeViewState> {
        match self {
            GitPanelViewMode::Tree(state) => Some(state),
            GitPanelViewMode::Flat => None,
        }
    }

    fn tree_state_mut(&mut self) -> Option<&mut TreeViewState> {
        match self {
            GitPanelViewMode::Tree(state) => Some(state),
            GitPanelViewMode::Flat => None,
        }
    }
}

#[derive(Default)]
struct TreeViewState {
    // Maps visible index to actual entry index.
    // Length equals the number of visible entries.
    // This is needed because some entries (like collapsed directories) may be hidden.
    logical_indices: Vec<usize>,
    expanded_dirs: HashMap<TreeKey, bool>,
    directory_descendants: HashMap<TreeKey, Vec<GitStatusEntry>>,
}

impl TreeViewState {
    fn build_tree_entries(
        &mut self,
        section: Section,
        mut entries: Vec<GitStatusEntry>,
        seen_directories: &mut HashSet<TreeKey>,
    ) -> Vec<(GitListEntry, bool)> {
        if entries.is_empty() {
            return Vec::new();
        }

        entries.sort_by(|a, b| a.repo_path.cmp(&b.repo_path));

        let mut root = TreeNode::default();
        for entry in entries {
            let components: Vec<&str> = entry.repo_path.components().collect();
            if components.is_empty() {
                root.files.push(entry);
                continue;
            }

            let mut current = &mut root;
            let mut current_path = String::new();

            for (ix, component) in components.iter().enumerate() {
                if ix == components.len() - 1 {
                    current.files.push(entry.clone());
                } else {
                    if !current_path.is_empty() {
                        current_path.push('/');
                    }
                    current_path.push_str(component);
                    let dir_path = RepoPath::new(&current_path)
                        .expect("repo path from status entry component");

                    let component = SharedString::from(component.to_string());

                    current = current
                        .children
                        .entry(component.clone())
                        .or_insert_with(|| TreeNode {
                            name: component,
                            path: Some(dir_path),
                            ..Default::default()
                        });
                }
            }
        }

        let (flattened, _) = self.flatten_tree(&root, section, 0, seen_directories);
        flattened
    }

    fn flatten_tree(
        &mut self,
        node: &TreeNode,
        section: Section,
        depth: usize,
        seen_directories: &mut HashSet<TreeKey>,
    ) -> (Vec<(GitListEntry, bool)>, Vec<GitStatusEntry>) {
        let mut all_statuses = Vec::new();
        let mut flattened = Vec::new();

        for child in node.children.values() {
            let (terminal, name) = Self::compact_directory_chain(child);
            let Some(path) = terminal.path.clone().or_else(|| child.path.clone()) else {
                continue;
            };
            let (child_flattened, mut child_statuses) =
                self.flatten_tree(terminal, section, depth + 1, seen_directories);
            let key = TreeKey { section, path };
            let expanded = *self.expanded_dirs.get(&key).unwrap_or(&true);
            self.expanded_dirs.entry(key.clone()).or_insert(true);
            seen_directories.insert(key.clone());

            self.directory_descendants
                .insert(key.clone(), child_statuses.clone());

            flattened.push((
                GitListEntry::Directory(GitTreeDirEntry {
                    key,
                    name,
                    depth,
                    expanded,
                }),
                true,
            ));

            if expanded {
                flattened.extend(child_flattened);
            } else {
                flattened.extend(child_flattened.into_iter().map(|(child, _)| (child, false)));
            }

            all_statuses.append(&mut child_statuses);
        }

        for file in &node.files {
            all_statuses.push(file.clone());
            flattened.push((
                GitListEntry::TreeStatus(GitTreeStatusEntry {
                    entry: file.clone(),
                    depth,
                }),
                true,
            ));
        }

        (flattened, all_statuses)
    }

    fn compact_directory_chain(mut node: &TreeNode) -> (&TreeNode, SharedString) {
        let mut parts = vec![node.name.clone()];
        while node.files.is_empty() && node.children.len() == 1 {
            let Some(child) = node.children.values().next() else {
                continue;
            };
            if child.path.is_none() {
                break;
            }
            parts.push(child.name.clone());
            node = child;
        }
        let name = parts.join("/");
        (node, SharedString::from(name))
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct GitTreeStatusEntry {
    entry: GitStatusEntry,
    depth: usize,
}

/// Identifies a row by section and path. A partially staged file has a row in
/// both the "Staged" and "Unstaged" sections, so marks are keyed by both.
#[derive(Debug, PartialEq, Eq, Clone, Hash)]
struct TreeKey {
    section: Section,
    path: RepoPath,
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct GitTreeDirEntry {
    key: TreeKey,
    name: SharedString,
    depth: usize,
    // staged_state: ToggleState,
    expanded: bool,
}

#[derive(Default)]
struct TreeNode {
    name: SharedString,
    path: Option<RepoPath>,
    children: BTreeMap<SharedString, TreeNode>,
    files: Vec<GitStatusEntry>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct GitStatusEntry {
    pub(crate) repo_path: RepoPath,
    pub(crate) status: FileStatus,
    pub(crate) staging: StageStatus,
    pub(crate) diff_stat: Option<DiffStat>,
}

impl GitStatusEntry {
    fn display_name(&self, path_style: PathStyle) -> String {
        self.repo_path
            .file_name()
            .map(|name| name.to_owned())
            .unwrap_or_else(|| self.repo_path.display(path_style).to_string())
    }

    fn parent_dir(&self, path_style: PathStyle) -> Option<String> {
        self.repo_path
            .parent()
            .map(|parent| parent.display(path_style).to_string())
    }
}

struct TruncatedPatch {
    header: String,
    hunks: Vec<String>,
    hunks_to_keep: usize,
}

impl TruncatedPatch {
    fn from_unified_diff(patch_str: &str) -> Option<Self> {
        let lines: Vec<&str> = patch_str.lines().collect();
        if lines.len() < 2 {
            return None;
        }
        let header = format!("{}\n{}\n", lines[0], lines[1]);
        let mut hunks = Vec::new();
        let mut current_hunk = String::new();
        for line in &lines[2..] {
            if line.starts_with("@@") {
                if !current_hunk.is_empty() {
                    hunks.push(current_hunk);
                }
                current_hunk = format!("{}\n", line);
            } else if !current_hunk.is_empty() {
                current_hunk.push_str(line);
                current_hunk.push('\n');
            }
        }
        if !current_hunk.is_empty() {
            hunks.push(current_hunk);
        }
        if hunks.is_empty() {
            return None;
        }
        let hunks_to_keep = hunks.len();
        Some(TruncatedPatch {
            header,
            hunks,
            hunks_to_keep,
        })
    }
    fn calculate_size(&self) -> usize {
        let mut size = self.header.len();
        for (i, hunk) in self.hunks.iter().enumerate() {
            if i < self.hunks_to_keep {
                size += hunk.len();
            }
        }
        size
    }
    fn to_string(&self) -> String {
        let mut out = self.header.clone();
        for (i, hunk) in self.hunks.iter().enumerate() {
            if i < self.hunks_to_keep {
                out.push_str(hunk);
            }
        }
        let skipped_hunks = self.hunks.len() - self.hunks_to_keep;
        if skipped_hunks > 0 {
            out.push_str(&format!("[...skipped {} hunks...]\n", skipped_hunks));
        }
        out
    }
}

struct EntryMenuTitles {
    copy_path: &'static str,
    copy_relative_path: &'static str,
    open_diff: &'static str,
    open_file_diff: &'static str,
    view_file: &'static str,
    view_file_history: &'static str,
}

impl EntryMenuTitles {
    fn new(file_count: usize) -> Self {
        let plural = file_count > 1;
        Self {
            copy_path: if plural { "Copy Paths" } else { "Copy Path" },
            copy_relative_path: if plural {
                "Copy Relative Paths"
            } else {
                "Copy Relative Path"
            },
            open_diff: if plural { "Open Diffs" } else { "Open Diff" },
            open_file_diff: if plural {
                "Open File Diffs"
            } else {
                "Open File Diff"
            },
            view_file: if plural { "View Files" } else { "View File" },
            view_file_history: if plural {
                "View File Histories"
            } else {
                "View File History"
            },
        }
    }
}

struct GitPanelContextMenu {
    menu: Entity<ContextMenu>,
    position: Point<Pixels>,
    target_entry_index: Option<usize>,
    _subscription: Subscription,
}

/// The label for `repository`, disambiguated against every other repository in
/// the project.
fn repository_display_name(
    repository: Option<&Entity<Repository>>,
    project: &Entity<Project>,
    cx: &App,
) -> SharedString {
    let Some(repository) = repository else {
        return SharedString::default();
    };
    let id = repository.read(cx).id;
    project
        .read(cx)
        .git_store()
        .read(cx)
        .display_names(cx)
        .remove(&id)
        .unwrap_or_else(|| repository.read(cx).display_name())
}

pub struct GitPanel {
    pub(crate) active_repository: Option<Entity<Repository>>,
    pub(crate) commit_editor: Entity<Editor>,
    editor_history: CommitEditorHistory,
    commit_editor_layout: CommitEditorLayout,
    /// Whether the commit editor should fill the vertical height of the panel.
    commit_editor_expanded: bool,
    /// Whether the commit editor is hidden, leaving only the commit button row.
    commit_editor_collapsed: bool,
    /// Set once the user toggles the editor here, so an untouched workspace keeps
    /// following `git_panel.commit_editor` instead of pinning its first value.
    commit_editor_toggled: bool,
    conflicted_count: usize,
    conflicted_staged_count: usize,
    add_coauthors: bool,
    generate_commit_message_task: Option<Task<Option<()>>>,
    entries: Vec<GitListEntry>,
    collapsed_sections: HashSet<Section>,
    view_mode: GitPanelViewMode,
    tree_expanded_dirs: HashMap<TreeKey, bool>,
    projected_entries_by_path: HashMap<RepoPath, SmallVec<[ProjectedChangeEntry; 2]>>,
    single_staged_entry: Option<GitStatusEntry>,
    single_tracked_entry: Option<GitStatusEntry>,
    focus_handle: FocusHandle,
    list_focus_handle: FocusHandle,
    fs: Arc<dyn Fs>,
    new_count: usize,
    entry_count: usize,
    changes_count: usize,
    diff_stat_total: DiffStat,
    new_staged_count: usize,
    pending_commit: Option<Task<()>>,
    pending_remote_operation: Option<RemoteOperationKind>,
    amend_pending: bool,
    original_commit_message: Option<String>,
    pending_commit_message_restores: BTreeMap<String, SerializedCommitMessage>,
    signoff_enabled: bool,
    skip_hooks_enabled: bool,
    pending_serialization: Task<()>,
    pub(crate) project: Entity<Project>,
    scroll_handle: UniformListScrollHandle,
    max_width_item_index: Option<usize>,
    selected_entry: Option<usize>,
    marked_entries: HashSet<TreeKey>,
    marked_directories: HashSet<TreeKey>,
    mark_range_gesture: Option<MarkRangeGesture>,
    tracked_count: usize,
    tracked_staged_count: usize,
    section_file_counts: HashMap<Section, usize>,
    update_visible_entries_task: Task<()>,
    reopen_commit_buffer_task: Task<()>,
    pub(crate) workspace: WeakEntity<Workspace>,
    context_menu: Option<GitPanelContextMenu>,
    modal_open: bool,
    show_placeholders: bool,
    // Only read to compute collaborative co-authors, which requires the `call` feature.
    #[cfg_attr(not(feature = "call"), allow(dead_code))]
    local_committer: Option<GitCommitter>,
    local_committer_task: Option<Task<()>>,
    commit_template: Option<GitCommitTemplate>,
    bulk_staging: Option<BulkStaging>,
    stash_entries: GitStash,
    active_tab: GitPanelTab,
    commit_history_scroll_handle: UniformListScrollHandle,
    commit_history: CommitHistory,
    focused_history_entry: Option<usize>,
    active_history_sha: Option<Oid>,
    history_keyboard_nav: bool,
    _commit_message_buffer_subscription: Option<Subscription>,
    _repo_subscriptions: Vec<Subscription>,
    _settings_subscription: Subscription,
    git_access: Option<Result<GitAccess, SharedString>>,
    git_access_task: Option<Task<()>>,
    commit_menu_handle: PopoverMenuHandle<ContextMenu>,
    changes_actions_menu_handle: PopoverMenuHandle<ContextMenu>,
    commit_message_model_selector: Entity<LanguageModelSelector>,
    remote_action_menu_handle: PopoverMenuHandle<ContextMenu>,
    changes_mode: ChangesMode,
    changes_mode_menu_handle: PopoverMenuHandle<ContextMenu>,
    branch_base: BranchBase,
    /// Uncommitted files, one per path. Staging, discarding and committing
    /// act on these regardless of which mode `entries` shows.
    change_entries: Vec<GitStatusEntry>,
    /// Diff editors look up a file's entry for every header they draw.
    change_entry_indices: HashMap<RepoPath, usize>,
}

/// The layout of the commit editor within the Git panel
#[derive(Debug, PartialEq)]
enum CommitEditorLayout {
    Embedded,
    Expanded,
    Collapsed,
}

impl CommitEditorLayout {
    fn is_expanded(&self) -> bool {
        matches!(self, CommitEditorLayout::Expanded)
    }

    fn is_collapsed(&self) -> bool {
        matches!(self, CommitEditorLayout::Collapsed)
    }

    fn editor_mode(&self) -> EditorMode {
        match self {
            CommitEditorLayout::Expanded => EditorMode::Full {
                scale_ui_elements_with_buffer_font_size: false,
                show_active_line_background: false,
                sizing_behavior: SizingBehavior::ExcludeOverscrollMargin,
            },
            CommitEditorLayout::Embedded | CommitEditorLayout::Collapsed => {
                EditorMode::AutoHeight {
                    min_lines: MAX_PANEL_EDITOR_LINES,
                    max_lines: Some(MAX_PANEL_EDITOR_LINES),
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BulkStaging {
    repo_id: RepositoryId,
    anchor: RepoPath,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommitHistoryEntry {
    sha: Oid,
    tag_names: Vec<SharedString>,
}

impl From<&Arc<InitialGraphCommitData>> for CommitHistoryEntry {
    fn from(commit: &Arc<InitialGraphCommitData>) -> Self {
        Self {
            sha: commit.sha,
            tag_names: commit
                .tag_names()
                .into_iter()
                .map(|tag_name| SharedString::from(tag_name.to_string()))
                .collect(),
        }
    }
}

const MAX_PANEL_EDITOR_LINES: usize = 6;

pub(crate) fn commit_message_editor(
    commit_message_buffer: Entity<Buffer>,
    placeholder: Option<SharedString>,
    project: Entity<Project>,
    in_panel: bool,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> Editor {
    let buffer = cx.new(|cx| MultiBuffer::singleton(commit_message_buffer, cx));
    let max_lines = if in_panel { MAX_PANEL_EDITOR_LINES } else { 18 };
    let mut commit_editor = Editor::new(
        EditorMode::AutoHeight {
            min_lines: max_lines,
            max_lines: Some(max_lines),
        },
        buffer,
        None,
        window,
        cx,
    );
    commit_editor.set_collaboration_hub(Box::new(project));
    commit_editor.set_use_autoclose(false);
    commit_editor.set_show_gutter(false, cx);
    commit_editor.set_use_modal_editing(true);
    commit_editor.set_show_wrap_guides(false, cx);
    commit_editor.set_show_indent_guides(false, cx);
    let placeholder = placeholder.unwrap_or("Enter commit message".into());
    commit_editor.set_placeholder_text(&placeholder, window, cx);
    commit_editor.set_custom_context_menu(|editor, _point, window, cx| {
        let has_selection = editor.has_non_empty_selection(&editor.display_snapshot(cx));
        let focus_handle = editor.focus_handle(cx);

        Some(ContextMenu::build(window, cx, |menu, _, _| {
            menu.context(focus_handle)
                .action_disabled_when(!has_selection, "Cut", Box::new(editor::actions::Cut))
                .action_disabled_when(!has_selection, "Copy", Box::new(editor::actions::Copy))
                .action("Paste", Box::new(editor::actions::Paste))
        }))
    });
    commit_editor
}

impl GitPanel {
    // Only the test-support constructors call this thin wrapper now; production
    // registration goes through `new_with_serialized_panel` directly. Gate it to
    // the same cfg as `new_test` so the non-test lib build doesn't see it as dead.
    #[cfg(any(test, feature = "test-support"))]
    fn new(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        Self::new_with_serialized_panel(workspace, None, window, cx)
    }

    fn new_with_serialized_panel(
        workspace: &mut Workspace,
        serialized_panel: Option<SerializedGitPanel>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let project = workspace.project().clone();
        let app_state = workspace.app_state().clone();
        let fs = app_state.fs.clone();
        let git_store = project.read(cx).git_store().clone();
        let active_repository = project.read(cx).active_repository(cx);
        let signoff_enabled = serialized_panel
            .as_ref()
            .is_some_and(|panel| panel.signoff_enabled);
        let commit_editor_was_serialized = serialized_panel
            .as_ref()
            .is_some_and(|panel| panel.commit_editor_collapsed.is_some());
        let commit_editor_collapsed = serialized_panel
            .as_ref()
            .and_then(|panel| panel.commit_editor_collapsed)
            .unwrap_or_else(|| {
                GitPanelSettings::get_global(cx).commit_editor == GitPanelCommitEditor::Collapsed
            });
        let active_work_directory_abs_path = active_repository.as_ref().map(|repository| {
            repository
                .read(cx)
                .work_directory_abs_path
                .to_string_lossy()
                .into_owned()
        });
        let active_draft = serialized_panel.as_ref().and_then(|panel| {
            let path = active_work_directory_abs_path.as_ref()?;
            panel.commit_messages.get(path)
        });
        // Seed the placeholder editor with the restored draft when the active
        // repository already matches the serialized one, so the message is
        // present immediately on restart instead of only after the commit
        // buffer finishes loading in `reopen_commit_buffer`. Sourced from the
        // serialized draft rather than a live buffer snapshot and scoped to the
        // matching repository, so it neither replays cleared text nor leaks a
        // draft across repositories. `reopen_commit_buffer` still performs the
        // one-shot restore into the loaded buffer; applying the same draft
        // there is idempotent.
        let amend_pending = active_draft.is_some_and(|draft| draft.amend_pending);
        let original_commit_message = active_draft.and_then(|draft| draft.original_message.clone());
        let initial_commit_message = active_draft
            .and_then(|draft| draft.message.clone())
            .unwrap_or_default();
        let pending_commit_message_restores = serialized_panel
            .map(|panel| panel.commit_messages)
            .unwrap_or_default();
        let workspace_entity = cx.entity();

        cx.new(|cx| {
            let focus_handle = cx.focus_handle();
            let list_focus_handle = cx.focus_handle();
            cx.on_focus(&focus_handle, window, Self::focus_in).detach();
            cx.on_focus(&list_focus_handle, window, Self::focus_in)
                .detach();

            cx.subscribe_in(&workspace_entity, window, |this, _, event, window, cx| {
                if let workspace::Event::ActiveItemChanged = event {
                    this.update_active_history_sha(cx);
                    let previous_base = this.branch_base.effective();
                    this.follow_active_branch_diff(window, cx);
                    this.update_entries_if_base_changed(previous_base, window, cx);
                }
            })
            .detach();

            let mut was_sort_by = GitPanelSettings::get_global(cx).sort_by;
            let mut was_group_by = GitPanelSettings::get_global(cx).group_by;
            let mut was_tree_view = GitPanelSettings::get_global(cx).tree_view;
            let mut was_file_icons = GitPanelSettings::get_global(cx).file_icons;
            let mut was_folder_indicator = GitPanelSettings::get_global(cx).folder_indicator;
            let mut was_diff_stats = GitPanelSettings::get_global(cx).diff_stats;
            let mut was_commit_editor = GitPanelSettings::get_global(cx).commit_editor;
            let mut was_date_style = GitPanelSettings::get_global(cx).date_style;
            let mut was_date_format = ProjectSettings::get_global(cx).git.date_format.clone();
            cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                let settings = GitPanelSettings::get_global(cx);
                let sort_by = settings.sort_by;
                let group_by = settings.group_by;
                let tree_view = settings.tree_view;
                let file_icons = settings.file_icons;
                let folder_indicator = settings.folder_indicator;
                let diff_stats = settings.diff_stats;
                let commit_editor = settings.commit_editor;
                let date_style = settings.date_style;
                let date_format = ProjectSettings::get_global(cx).git.date_format.clone();
                // Changing the setting is an explicit request, so it wins over
                // whatever this workspace last persisted.
                if commit_editor != was_commit_editor {
                    let collapsed = commit_editor == GitPanelCommitEditor::Collapsed;
                    if collapsed != this.commit_editor_layout.is_collapsed() {
                        this.toggle_commit_editor(&Default::default(), window, cx);
                    }
                }
                if tree_view != was_tree_view {
                    match (&mut this.view_mode, tree_view) {
                        (GitPanelViewMode::Tree(state), false) => {
                            this.tree_expanded_dirs = state.expanded_dirs.clone();
                            this.view_mode = GitPanelViewMode::Flat;
                        }
                        (GitPanelViewMode::Flat, true) => {
                            this.view_mode = GitPanelViewMode::Tree(TreeViewState {
                                expanded_dirs: this.tree_expanded_dirs.clone(),
                                ..Default::default()
                            });
                        }
                        _ => {}
                    }
                }

                let mut update_entries = false;
                if sort_by != was_sort_by || group_by != was_group_by || tree_view != was_tree_view
                {
                    this.bulk_staging.take();
                    update_entries = true;
                }
                if (diff_stats != was_diff_stats) || update_entries {
                    this.update_visible_entries(window, cx);
                }
                if file_icons != was_file_icons
                    || folder_indicator != was_folder_indicator
                    || date_style != was_date_style
                    || date_format != was_date_format
                {
                    cx.notify();
                }
                was_sort_by = sort_by;
                was_group_by = group_by;
                was_tree_view = tree_view;
                was_file_icons = file_icons;
                was_folder_indicator = folder_indicator;
                was_diff_stats = diff_stats;
                was_commit_editor = commit_editor;
                was_date_style = date_style;
                was_date_format = date_format;
            })
            .detach();

            cx.observe_global::<SettingsStore>(Self::sync_commit_history_settings)
                .detach();

            cx.observe_global::<FileIcons>(|_, cx| {
                cx.notify();
            })
            .detach();

            // just to let us render a placeholder editor.
            // Once the active git repo is set, this buffer will be replaced.
            let temporary_buffer = cx.new(|cx| Buffer::local(initial_commit_message, cx));
            let commit_editor = cx.new(|cx| {
                commit_message_editor(temporary_buffer, None, project.clone(), true, window, cx)
            });

            let scroll_handle = UniformListScrollHandle::new();

            let mut was_ai_enabled = AgentSettings::get_global(cx).enabled(cx);
            let _settings_subscription = cx.observe_global::<SettingsStore>(move |_, cx| {
                let is_ai_enabled = AgentSettings::get_global(cx).enabled(cx);
                if was_ai_enabled != is_ai_enabled {
                    was_ai_enabled = is_ai_enabled;
                    cx.notify();
                }
            });

            let registry = LanguageModelRegistry::global(cx);
            cx.subscribe(&registry, |_, _, event, cx| match event {
                LanguageModelEvent::CommitMessageModelChanged
                | LanguageModelEvent::DefaultModelChanged
                | LanguageModelEvent::ProviderStateChanged(_)
                | LanguageModelEvent::AddedProvider(_)
                | LanguageModelEvent::RemovedProvider(_) => {
                    cx.notify();
                }
                _ => {}
            })
            .detach();

            cx.subscribe_in(
                &git_store,
                window,
                move |this, _git_store, event, window, cx| match event {
                    GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::HeadChanged, true) => {
                        this.invalidate_log_history(cx);
                        this.schedule_update(window, cx);
                    }
                    GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::StatusesChanged, true)
                    | GitStoreEvent::RepositoryAdded
                    | GitStoreEvent::RepositoryRemoved(_)
                    | GitStoreEvent::ActiveRepositoryChanged(_) => {
                        this.schedule_update(window, cx);
                    }
                    GitStoreEvent::GlobalConfigurationUpdated => {
                        this.reset_git_access();
                        this.schedule_update(window, cx);
                    }
                    GitStoreEvent::IndexWriteError(error) => {
                        this.workspace
                            .update(cx, |workspace, cx| {
                                workspace.show_error(format!("{error}"), cx);
                            })
                            .ok();
                    }
                    GitStoreEvent::RepositoryUpdated(
                        _,
                        RepositoryEvent::BranchListChanged,
                        true,
                    ) => {
                        this.default_branch_may_have_changed(window, cx);
                    }
                    GitStoreEvent::RepositoryUpdated(_, _, _) => {}
                    GitStoreEvent::JobsUpdated
                    | GitStoreEvent::ConflictsUpdated
                    | GitStoreEvent::DiffBaseChanged(_) => {}
                },
            )
            .detach();

            let picker = cx.new(|cx| {
                language_model_picker(
                    |cx| LanguageModelRegistry::read_global(cx).commit_message_model(cx),
                    {
                        let fs = fs.clone();

                        move |model, cx| {
                            let provider = model.provider_id().0.to_string();
                            let model_id = model.id().0.to_string();

                            update_settings_file(fs.clone(), cx, move |settings, _cx| {
                                settings
                                    .agent
                                    .get_or_insert_default()
                                    .set_commit_message_model(provider, model_id);
                            });
                        }
                    },
                    {
                        let fs = fs.clone();

                        move |model, should_be_favorite, cx| {
                            toggle_in_settings(model, should_be_favorite, fs.clone(), cx)
                        }
                    },
                    true,
                    focus_handle.clone(),
                    window,
                    cx,
                )
            });
            let model_selector =
                cx.new(|_| LanguageModelSelector::new(picker).cycle_favorite_models_enabled(false));

            let mut this = Self {
                active_repository,
                commit_editor,
                editor_history: CommitEditorHistory::default(),
                commit_editor_layout: if commit_editor_collapsed {
                    CommitEditorLayout::Collapsed
                } else {
                    CommitEditorLayout::Embedded
                },
                commit_editor_expanded: false,
                commit_editor_collapsed,
                commit_editor_toggled: commit_editor_was_serialized,
                conflicted_count: 0,
                conflicted_staged_count: 0,
                add_coauthors: true,
                generate_commit_message_task: None,
                entries: Vec::new(),
                collapsed_sections: HashSet::default(),
                view_mode: GitPanelViewMode::from_settings(cx),
                tree_expanded_dirs: HashMap::default(),
                projected_entries_by_path: HashMap::default(),
                focus_handle,
                list_focus_handle,
                fs,
                new_count: 0,
                new_staged_count: 0,
                changes_count: 0,
                diff_stat_total: DiffStat::default(),
                pending_commit: None,
                pending_remote_operation: None,
                amend_pending,
                original_commit_message,
                pending_commit_message_restores,
                signoff_enabled,
                skip_hooks_enabled: false,
                pending_serialization: Task::ready(()),
                single_staged_entry: None,
                single_tracked_entry: None,
                project,
                scroll_handle,
                max_width_item_index: None,
                selected_entry: None,
                marked_entries: HashSet::default(),
                marked_directories: HashSet::default(),
                mark_range_gesture: None,
                tracked_count: 0,
                tracked_staged_count: 0,
                section_file_counts: HashMap::default(),
                update_visible_entries_task: Task::ready(()),
                reopen_commit_buffer_task: Task::ready(()),
                show_placeholders: false,
                local_committer: None,
                local_committer_task: None,
                commit_template: None,
                context_menu: None,
                workspace: workspace.weak_handle(),
                modal_open: false,
                entry_count: 0,
                bulk_staging: None,
                stash_entries: Default::default(),
                active_tab: GitPanelTab::Changes,
                commit_history_scroll_handle: UniformListScrollHandle::new(),
                commit_history: CommitHistory::Loading,
                focused_history_entry: None,
                active_history_sha: None,
                history_keyboard_nav: false,
                _commit_message_buffer_subscription: None,
                _repo_subscriptions: Vec::new(),
                _settings_subscription,
                git_access: None,
                git_access_task: None,
                commit_menu_handle: PopoverMenuHandle::default(),
                changes_actions_menu_handle: PopoverMenuHandle::default(),
                commit_message_model_selector: model_selector,
                remote_action_menu_handle: PopoverMenuHandle::default(),
                changes_mode: ChangesMode::Uncommitted,
                changes_mode_menu_handle: PopoverMenuHandle::default(),
                branch_base: BranchBase::new(),
                change_entries: Vec::new(),
                change_entry_indices: HashMap::default(),
            };

            this.schedule_update(window, cx);
            this
        })
    }

    pub fn entry_by_path(&self, path: &RepoPath) -> Option<usize> {
        self.projected_entries_by_path
            .get(path)?
            .first()
            .map(|entry| entry.index)
    }

    fn change_entry_by_path(&self, path: &RepoPath) -> Option<&GitStatusEntry> {
        self.change_entries
            .get(*self.change_entry_indices.get(path)?)
    }

    /// Branch mode lists files added since the base as created, but once
    /// committed they have history. Only uncommitted new files don't.
    fn has_file_history(&self, entry: &GitStatusEntry) -> bool {
        !self
            .change_entry_by_path(&entry.repo_path)
            .is_some_and(|change| change.status.is_created())
    }

    fn entry_by_path_in_section(&self, path: &RepoPath, section: Section) -> Option<usize> {
        self.projected_entries_by_path
            .get(path)?
            .iter()
            .find(|entry| entry.section == section)
            .map(|entry| entry.index)
    }

    fn has_marks(&self) -> bool {
        !self.marked_entries.is_empty() || !self.marked_directories.is_empty()
    }

    fn clear_marks(&mut self) {
        self.marked_entries.clear();
        self.marked_directories.clear();
        self.mark_range_gesture = None;
    }

    fn clear_marks_and_select(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.clear_marks();
        self.selected_entry = Some(ix);
        cx.notify();
    }

    fn file_row_key(&self, ix: usize) -> Option<TreeKey> {
        let path = &self.entries.get(ix)?.status_entry()?.repo_path;
        let section = self
            .projected_entries_by_path
            .get(path)?
            .iter()
            .find(|entry| entry.index == ix)?
            .section;
        Some(TreeKey {
            section,
            path: path.clone(),
        })
    }

    fn row_mark(&self, ix: usize) -> Option<RowMark> {
        match self.entries.get(ix)? {
            GitListEntry::Status(_) | GitListEntry::TreeStatus(_) => {
                self.file_row_key(ix).map(RowMark::File)
            }
            GitListEntry::Directory(directory) => Some(RowMark::Directory(directory.key.clone())),
            GitListEntry::Header(_) => None,
            GitListEntry::EmptySection(_) => None,
        }
    }

    fn mark_row(&mut self, ix: usize) {
        match self.row_mark(ix) {
            Some(RowMark::File(key)) => {
                self.marked_entries.insert(key);
            }
            Some(RowMark::Directory(key)) => {
                self.marked_directories.insert(key);
            }
            None => {}
        }
    }

    fn toggle_mark(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.mark_range_gesture = None;
        if let Some(mark) = self.row_mark(ix) {
            if !self.has_marks()
                && let Some(previous) = self.selected_entry.filter(|&previous| previous != ix)
            {
                self.mark_row(previous);
            }
            match mark {
                RowMark::File(key) => {
                    if !self.marked_entries.remove(&key) {
                        self.marked_entries.insert(key);
                    }
                }
                RowMark::Directory(key) => {
                    if !self.marked_directories.remove(&key) {
                        self.marked_directories.insert(key);
                    }
                }
            }
        }
        self.selected_entry = Some(ix);
        cx.notify();
    }

    fn mark_range(&mut self, anchor_ix: usize, target_ix: usize) {
        let entry_indices: Vec<usize> = match &self.view_mode {
            GitPanelViewMode::Flat => {
                let (start, end) = if anchor_ix <= target_ix {
                    (anchor_ix, target_ix)
                } else {
                    (target_ix, anchor_ix)
                };
                (start..=end).collect()
            }
            GitPanelViewMode::Tree(state) => {
                let anchor_pos = state.logical_indices.iter().position(|&ix| ix == anchor_ix);
                let target_pos = state.logical_indices.iter().position(|&ix| ix == target_ix);
                match anchor_pos.zip(target_pos) {
                    Some((anchor_pos, target_pos)) => {
                        let (start, end) = if anchor_pos <= target_pos {
                            (anchor_pos, target_pos)
                        } else {
                            (target_pos, anchor_pos)
                        };
                        state.logical_indices[start..=end].to_vec()
                    }
                    None => vec![target_ix],
                }
            }
        };
        for ix in entry_indices {
            self.mark_row(ix);
        }
    }

    /// Every file row in the multi-selection, in display order, paired with the
    /// section its row is in.
    ///
    /// Not deduplicated by path, meaning that a partially staged file marked in
    /// both "Staged" and "Unstaged" yields two rows.
    fn marked_file_rows(&self) -> Vec<(GitStatusEntry, Option<Section>)> {
        let mut coverage = MarkedDirectoryCoverage::default();
        let mut section = None;
        let mut rows = Vec::new();

        for (index, entry) in self.entries.iter().enumerate() {
            if let GitListEntry::Header(header) = entry {
                section = Some(header.header);
            }

            let covered = coverage.observe(entry, &self.marked_directories);
            if let Some(status_entry) = entry.status_entry()
                && (covered || self.row_is_marked(index))
            {
                rows.push((status_entry.clone(), section));
            }
        }

        rows
    }

    /// Every file in the multi-selection, deduplicated by path, in display
    /// order.
    /// Files marked directly plus the descendants of marked directories.
    fn marked_file_entries(&self) -> Vec<GitStatusEntry> {
        self.marked_file_rows()
            .into_iter()
            .map(|(entry, _)| entry)
            .unique_by(|entry| entry.repo_path.clone())
            .collect()
    }

    fn selection_target_kind(&self) -> Option<SelectionTargetKind> {
        if self.use_selected_entry() {
            return match self.selected_entry.and_then(|ix| self.entries.get(ix)) {
                Some(GitListEntry::Status(_) | GitListEntry::TreeStatus(_)) => {
                    Some(SelectionTargetKind::File)
                }
                Some(GitListEntry::Directory(_)) => Some(SelectionTargetKind::Directory),
                _ => None,
            };
        }

        match (self.marked_entries.len(), self.marked_directories.len()) {
            (0, 0) => None,
            (0, 1) => Some(SelectionTargetKind::Directory),
            (1, 0) => Some(SelectionTargetKind::File),
            _ => Some(SelectionTargetKind::Multiple),
        }
    }

    /// Returns whether activating the staging function for the current target
    /// should unstage its affected entries.
    fn should_unstage(
        &self,
        target_kind: SelectionTargetKind,
        entries: &[GitStatusEntry],
        cx: &App,
    ) -> bool {
        if entries.is_empty() {
            return false;
        }

        let Some(repo) = self.active_repository.as_ref().map(|repo| repo.read(cx)) else {
            return false;
        };

        let Some(ix) = self.selected_entry else {
            return false;
        };

        let Some(entry) = self.entries.get(ix) else {
            return false;
        };

        let stage_status = match target_kind {
            SelectionTargetKind::Multiple => {
                let all_staged = entries
                    .iter()
                    .all(|entry| Self::stage_status_for_entry(entry, repo).is_fully_staged());

                if all_staged {
                    StageStatus::Staged
                } else {
                    StageStatus::Unstaged
                }
            }
            SelectionTargetKind::File => {
                let Some(entry) = entry.status_entry() else {
                    return false;
                };

                Self::stage_status_for_entry(entry, repo)
            }
            SelectionTargetKind::Directory => {
                let Some(entry) = entry.directory_entry() else {
                    return false;
                };

                self.stage_status_for_directory(entry, repo)
            }
        };

        let stage_intent = self.stage_intent_for_entry_index(ix);
        !stage_intent.resolve_with(|| stage_status)
    }

    /// Determines whether file operations should use the currently selected
    /// entry or the marked entries.
    fn use_selected_entry(&self) -> bool {
        let marked_count = self.marked_entries.len() + self.marked_directories.len();
        let selected_is_marked = self
            .selected_entry
            .is_some_and(|index| self.row_is_marked(index));

        match marked_count {
            0 => true,
            1 => !selected_is_marked,
            _ => false,
        }
    }

    /// Checks whether the entry at `index` is explicitly marked.
    fn row_is_marked(&self, index: usize) -> bool {
        match self.row_mark(index) {
            Some(RowMark::File(key)) => self.marked_entries.contains(&key),
            Some(RowMark::Directory(key)) => self.marked_directories.contains(&key),
            None => false,
        }
    }

    /// Builds the drag payload for the status entry at `index`, reusing the
    /// project panel's so terminals and panes accept it. A marked row drags
    /// every marked row. Deleted files have no project entry and are skipped.
    fn dragged_selection(
        &self,
        index: usize,
        entry: &GitStatusEntry,
        repo: &Repository,
        cx: &App,
    ) -> Option<DraggedSelection> {
        let project = self.project.read(cx);
        let selected_entry_for = |repo_path: &RepoPath| {
            let project_path = repo.repo_path_to_project_path(repo_path, cx)?;
            let entry_id = project.entry_for_path(&project_path, cx)?.id;
            Some(SelectedEntry {
                worktree_id: project_path.worktree_id,
                entry_id,
            })
        };
        let marked_selections = if self.row_is_marked(index) {
            self.marked_entries
                .iter()
                .chain(&self.marked_directories)
                .map(|key| &key.path)
                .unique()
                .filter_map(|repo_path| selected_entry_for(repo_path))
                .collect()
        } else {
            Arc::default()
        };
        Some(DraggedSelection {
            active_selection: selected_entry_for(&entry.repo_path)?,
            marked_selections,
        })
    }

    /// The entries a file operation should act on: the marked set when a
    /// multi-selection exists, the selected entry otherwise. A single mark on
    /// another row does not override the selection, matching the project panel.
    fn effective_status_entries(&self) -> Vec<GitStatusEntry> {
        let entry = self.selected_entry.and_then(|ix| self.entries.get(ix));

        if self.use_selected_entry() {
            if let Some(status_entry) = entry.and_then(|entry| entry.status_entry()) {
                return vec![status_entry.clone()];
            }

            // If using the selected entry and it is a directory, we'll want to
            // return the directory's descendants instead.
            if entry.and_then(GitListEntry::directory_entry).is_some() {
                return self
                    .selected_entry
                    .and_then(|ix| self.directory_descendants(ix))
                    .map(|entries| entries.to_vec())
                    .unwrap_or_default();
            }
        }

        self.marked_file_entries()
    }

    fn effective_repo_paths(&self) -> Vec<RepoPath> {
        let selected_index = self.selected_entry;
        let selected_path = self.get_selected_entry().and_then(GitListEntry::repo_path);
        if let Some(path) = selected_path {
            let selected_is_marked = selected_index
                .and_then(|index| self.row_mark(index))
                .is_some_and(|mark| match mark {
                    RowMark::File(key) => self.marked_entries.contains(&key),
                    RowMark::Directory(key) => self.marked_directories.contains(&key),
                });
            let mark_count = self.marked_entries.len() + self.marked_directories.len();
            if mark_count == 0 || mark_count == 1 && !selected_is_marked {
                return vec![path.clone()];
            }
        }

        let mut paths = Vec::new();
        let mut seen_paths = HashSet::default();
        for (index, entry) in self.entries.iter().enumerate() {
            let marked = match self.row_mark(index) {
                Some(RowMark::File(key)) => self.marked_entries.contains(&key),
                Some(RowMark::Directory(key)) => self.marked_directories.contains(&key),
                None => false,
            };
            if marked
                && let Some(path) = entry.repo_path()
                && seen_paths.insert(path.clone())
            {
                paths.push(path.clone());
            }
        }
        paths
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tab == GitPanelTab::Changes && self.has_marks() {
            self.clear_marks();
            cx.notify();
        } else {
            window.dispatch_action(Box::new(ToggleFocus), cx);
        }
    }

    /// Extends or shrinks the live shift-range: marks become the gesture's
    /// base set plus everything between the gesture's anchor and `target_ix`.
    /// `origin_ix` anchors a new gesture when none is active.
    fn apply_range_gesture(&mut self, origin_ix: usize, target_ix: usize) {
        if self.mark_range_gesture.is_none() {
            self.mark_range_gesture = Some(MarkRangeGesture {
                anchor_ix: origin_ix,
                base_files: self.marked_entries.clone(),
                base_directories: self.marked_directories.clone(),
            });
        }
        let Some(gesture) = &self.mark_range_gesture else {
            return;
        };
        let anchor_ix = gesture.anchor_ix;
        self.marked_entries = gesture.base_files.clone();
        self.marked_directories = gesture.base_directories.clone();
        self.mark_range(anchor_ix, target_ix);
    }

    pub fn select_entry_by_path(
        &mut self,
        path: ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(git_repo) = self.active_repository.as_ref() else {
            return;
        };

        let (repo_path, default_section) = {
            let repo = git_repo.read(cx);
            let Some(repo_path) = repo.project_path_to_repo_path(&path, cx) else {
                return;
            };

            // Rows know their section even inside collapsed directories, and
            // branch mode rows have no uncommitted status to derive it from.
            let listed_section = self
                .projected_entries_by_path
                .get(&repo_path)
                .and_then(|entries| entries.first())
                .map(|entry| entry.section);
            let section = listed_section.or_else(|| {
                repo.status_for_path(&repo_path)
                    .map(|status| status.status)
                    .map(|status| {
                        if GitPanelSettings::get_global(cx).group_by == GitPanelGroupBy::Staging {
                            if repo.had_conflict_on_last_merge_head_change(&repo_path) {
                                Section::Conflict
                            } else if status.staging().has_staged() {
                                Section::Staged
                            } else {
                                Section::Unstaged
                            }
                        } else if repo.had_conflict_on_last_merge_head_change(&repo_path) {
                            Section::Conflict
                        } else if status.is_created() {
                            Section::New
                        } else {
                            Section::Tracked
                        }
                    })
            });

            (repo_path, section)
        };
        let selected_section = self.selected_entry.and_then(|index| {
            let selected_entry = self.entries.get(index)?.status_entry()?;
            if selected_entry.repo_path == repo_path {
                self.section_for_entry_index(index)
            } else {
                None
            }
        });
        let section = selected_section.or(default_section);

        let mut needs_rebuild = false;
        if let (Some(section), Some(tree_state)) = (section, self.view_mode.tree_state_mut()) {
            let mut current_dir = repo_path.parent();
            while let Some(dir) = current_dir {
                let key = TreeKey {
                    section,
                    path: RepoPath::from_rel_path(dir),
                };

                if tree_state.expanded_dirs.get(&key) == Some(&false) {
                    tree_state.expanded_dirs.insert(key, true);
                    needs_rebuild = true;
                }

                current_dir = dir.parent();
            }
        }

        if needs_rebuild {
            self.update_visible_entries(window, cx);
        }

        let Some(ix) = section
            .and_then(|section| self.entry_by_path_in_section(&repo_path, section))
            .or_else(|| self.entry_by_path(&repo_path))
        else {
            return;
        };

        self.selected_entry = Some(ix);
        self.scroll_to_selected_entry(cx);
    }

    fn serialization_key(workspace: &Workspace) -> Option<String> {
        workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())
            .map(|id| format!("{}-{:?}", GIT_PANEL_KEY, id))
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        let signoff_enabled = self.signoff_enabled;
        let commit_editor_collapsed = self
            .commit_editor_toggled
            .then_some(self.commit_editor_layout.is_collapsed());
        let commit_messages = self.serialized_commit_messages(cx);
        let kvp = KeyValueStore::global(cx);

        self.pending_serialization = cx.spawn(async move |git_panel, cx| {
            cx.background_executor()
                .timer(SERIALIZATION_THROTTLE_TIME)
                .await;
            let Some(serialization_key) = git_panel
                .update(cx, |git_panel, cx| {
                    git_panel
                        .workspace
                        .read_with(cx, |workspace, _| Self::serialization_key(workspace))
                        .ok()
                        .flatten()
                })
                .ok()
                .flatten()
            else {
                return;
            };
            cx.background_spawn(
                async move {
                    kvp.write_kvp(
                        serialization_key,
                        serde_json::to_string(&SerializedGitPanel {
                            signoff_enabled,
                            commit_messages,
                            commit_editor_collapsed,
                        })?,
                    )
                    .await?;
                    anyhow::Ok(())
                }
                .log_err(),
            )
            .await;
        });
    }

    fn serialized_commit_messages(&self, cx: &App) -> BTreeMap<String, SerializedCommitMessage> {
        let active_work_directory_abs_path = self.active_repository.as_ref().map(|repository| {
            repository
                .read(cx)
                .work_directory_abs_path
                .to_string_lossy()
                .into_owned()
        });
        let git_store = self.project.read(cx).git_store().clone();
        let mut commit_messages = self.pending_commit_message_restores.clone();
        for repository in git_store.read(cx).repositories().values() {
            let repository = repository.read(cx);
            let work_directory_abs_path = repository
                .work_directory_abs_path
                .to_string_lossy()
                .into_owned();
            if active_work_directory_abs_path.as_deref() == Some(work_directory_abs_path.as_str()) {
                continue;
            }
            if let Some(buffer) = repository.commit_message_buffer() {
                let text = buffer.read(cx).text();
                if text.trim().is_empty() {
                    commit_messages.remove(&work_directory_abs_path);
                } else {
                    commit_messages.insert(
                        work_directory_abs_path,
                        SerializedCommitMessage {
                            message: Some(text),
                            original_message: None,
                            amend_pending: false,
                        },
                    );
                }
            }
        }
        if let Some(work_directory_abs_path) = active_work_directory_abs_path {
            let text = self.commit_history_draft(&self.commit_message_buffer(cx), cx);
            let trimmed_text = text.trim();
            let use_buffer_text = !trimmed_text.is_empty()
                && self
                    .commit_template
                    .as_ref()
                    .is_none_or(|commit_template| commit_template.template.trim() != trimmed_text);
            let message = use_buffer_text.then_some(text);
            let original_message = self.original_commit_message.clone();
            let amend_pending = self.amend_pending;
            if message.is_some() || original_message.is_some() || amend_pending {
                commit_messages.insert(
                    work_directory_abs_path,
                    SerializedCommitMessage {
                        message,
                        original_message,
                        amend_pending,
                    },
                );
            } else {
                commit_messages.remove(&work_directory_abs_path);
            }
        }
        commit_messages
    }

    pub(crate) fn set_modal_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.modal_open = open;
        cx.notify();
    }

    fn dispatch_context(&self, window: &mut Window, cx: &Context<Self>) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("GitPanel");

        if self.commit_editor.read(cx).is_focused(window) {
            dispatch_context.add("CommitEditor");
        } else if self.focus_handle.is_focused(window) {
            return self.list_dispatch_context(cx);
        }

        dispatch_context
    }

    fn list_key_context(tab: GitPanelTab, cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("GitPanel");
        dispatch_context.add("menu");
        match tab {
            GitPanelTab::Changes => dispatch_context.add("ChangesList"),
            GitPanelTab::History => dispatch_context.add("HistoryList"),
        }
        dispatch_context
    }

    fn list_dispatch_context(&self, cx: &App) -> KeyContext {
        Self::list_key_context(self.active_tab, cx)
    }

    fn is_list_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window) || self.list_focus_handle.is_focused(window)
    }

    fn close_panel(&mut self, _: &Close, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::Close);
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.contains_focused(window, cx) {
            cx.emit(Event::Focus);
        }
        // Clicking into the panel also focuses it, and that shouldn't show the
        // keyboard focus border.
        if self.active_tab == GitPanelTab::History
            && self.focused_history_entry.is_some()
            && window.last_input_was_keyboard()
        {
            self.history_keyboard_nav = true;
            cx.notify();
        }
    }

    fn scroll_to_selected_entry(&mut self, cx: &mut Context<Self>) {
        let Some(selected_entry) = self.selected_entry else {
            cx.notify();
            return;
        };

        let visible_index = match &self.view_mode {
            GitPanelViewMode::Flat => Some(selected_entry),
            GitPanelViewMode::Tree(state) => state
                .logical_indices
                .iter()
                .position(|&ix| ix == selected_entry),
        };

        if let Some(visible_index) = visible_index {
            self.scroll_handle
                .scroll_to_item(visible_index, ScrollStrategy::Center);
        }

        cx.notify();
    }

    fn expand_selected_entry(
        &mut self,
        _: &ExpandSelectedEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.get_selected_entry().cloned() else {
            return;
        };

        if let GitListEntry::Directory(dir_entry) = entry {
            if dir_entry.expanded {
                self.select_next(&menu::SelectNext, window, cx);
            } else {
                self.toggle_directory(&dir_entry.key, window, cx);
            }
        } else {
            self.select_next(&menu::SelectNext, window, cx);
        }
    }

    /// Finds the nearest expanded directory at or above the given path.
    fn nearest_expanded_directory_key(&self, section: Section, path: &RepoPath) -> Option<TreeKey> {
        let tree_state = self.view_mode.tree_state()?;
        let mut candidate_path = Some(path.clone());

        while let Some(path) = candidate_path {
            candidate_path = path.parent().map(RepoPath::from_rel_path);
            let key = TreeKey { section, path };

            if tree_state.expanded_dirs.get(&key).copied() == Some(true) {
                return Some(key);
            }
        }

        None
    }

    fn directory_entry_index(&self, key: &TreeKey) -> Option<usize> {
        self.entries.iter().position(|entry| {
            entry
                .directory_entry()
                .is_some_and(|directory| directory.key == *key)
        })
    }

    /// Collapses the selected directory or its nearest expanded ancestor.
    ///
    /// If a file or collapsed directory is selected, walks up the tree to find,
    /// collapse, and select the nearest expanded directory.
    /// For other entry types, selects the previous entry.
    fn collapse_selected_entry(
        &mut self,
        _: &CollapseSelectedEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected_index) = self.selected_entry else {
            return;
        };

        let directory_key = match self.entries.get(selected_index) {
            Some(GitListEntry::Directory(directory)) => {
                self.nearest_expanded_directory_key(directory.key.section, &directory.key.path)
            }
            Some(GitListEntry::TreeStatus(status)) => self
                .projected_entries_by_path
                .get(&status.entry.repo_path)
                .and_then(|entries| entries.iter().find(|entry| entry.index == selected_index))
                .and_then(|entry| {
                    self.nearest_expanded_directory_key(entry.section, &status.entry.repo_path)
                }),
            _ => None,
        };

        let Some(directory_key) = directory_key else {
            self.select_previous(&menu::SelectPrevious, window, cx);
            return;
        };

        self.toggle_directory(&directory_key, window, cx);

        if let Some(index) = self.directory_entry_index(&directory_key) {
            self.selected_entry = Some(index);
            self.scroll_to_selected_entry(cx);
        }
    }

    fn select_first(
        &mut self,
        _: &menu::SelectFirst,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_selectable = |index| {
            self.entries
                .get(index)
                .is_some_and(GitListEntry::is_selectable)
        };
        let first_entry = match &self.view_mode {
            GitPanelViewMode::Flat => self
                .visible_flat_entry_indices()
                .into_iter()
                .find(|&index| is_selectable(index)),
            GitPanelViewMode::Tree(state) => state
                .logical_indices
                .iter()
                .copied()
                .find(|&index| is_selectable(index)),
        };

        if let Some(first_entry) = first_entry {
            self.mark_range_gesture = None;
            self.selected_entry = Some(first_entry);
            self.scroll_to_selected_entry(cx);
        }
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab == GitPanelTab::History {
            self.select_previous_history_entry(cx);
            return;
        }

        let item_count = self.entries.len();
        if item_count == 0 {
            return;
        }

        let Some(selected_entry) = self.selected_entry else {
            return;
        };

        let new_index = match &self.view_mode {
            GitPanelViewMode::Flat => selected_entry.saturating_sub(1),
            GitPanelViewMode::Tree(state) => {
                let Some(current_logical_index) = state
                    .logical_indices
                    .iter()
                    .position(|&i| i == selected_entry)
                else {
                    return;
                };

                state.logical_indices[current_logical_index.saturating_sub(1)]
            }
        };

        if selected_entry == 0 && new_index == 0 {
            return;
        }

        let candidate = match &self.view_mode {
            GitPanelViewMode::Flat => {
                let mut candidate = new_index;
                loop {
                    match self.entries.get(candidate) {
                        Some(entry) if entry.is_selectable() => break Some(candidate),
                        Some(_) => {
                            if candidate == 0 {
                                break None;
                            }
                            candidate -= 1;
                        }
                        None => break None,
                    }
                }
            }
            GitPanelViewMode::Tree(state) => {
                let mut position = state.logical_indices.iter().position(|&i| i == new_index);
                loop {
                    let Some(current) = position else { break None };
                    let Some(&index) = state.logical_indices.get(current) else {
                        break None;
                    };
                    match self.entries.get(index) {
                        Some(entry) if entry.is_selectable() => break Some(index),
                        _ => position = current.checked_sub(1),
                    }
                }
            }
        };

        if window.modifiers().shift {
            let target_ix = candidate.unwrap_or(selected_entry);
            self.apply_range_gesture(selected_entry, target_ix);
        } else {
            self.mark_range_gesture = None;
        }
        let Some(candidate) = candidate else {
            return;
        };

        self.selected_entry = Some(candidate);
        self.scroll_to_selected_entry(cx);
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tab == GitPanelTab::History {
            self.select_next_history_entry(cx);
            return;
        }

        let item_count = self.entries.len();
        if item_count == 0 {
            return;
        }

        let Some(selected_entry) = self.selected_entry else {
            return;
        };

        let new_index = match &self.view_mode {
            GitPanelViewMode::Flat => {
                if selected_entry >= item_count.saturating_sub(1) {
                    return;
                }

                selected_entry.saturating_add(1)
            }
            GitPanelViewMode::Tree(state) => {
                let Some(current_logical_index) = state
                    .logical_indices
                    .iter()
                    .position(|&i| i == selected_entry)
                else {
                    return;
                };

                let Some(new_index) = state
                    .logical_indices
                    .get(current_logical_index.saturating_add(1))
                    .copied()
                else {
                    return;
                };

                new_index
            }
        };

        let candidate = match &self.view_mode {
            GitPanelViewMode::Flat => {
                let mut candidate = new_index;
                loop {
                    match self.entries.get(candidate) {
                        Some(entry) if entry.is_selectable() => break Some(candidate),
                        Some(_) => candidate += 1,
                        None => break None,
                    }
                }
            }
            GitPanelViewMode::Tree(state) => {
                let mut position = state.logical_indices.iter().position(|&i| i == new_index);
                loop {
                    let Some(current) = position else { break None };
                    let Some(&index) = state.logical_indices.get(current) else {
                        break None;
                    };
                    match self.entries.get(index) {
                        Some(entry) if entry.is_selectable() => break Some(index),
                        _ => position = Some(current + 1),
                    }
                }
            }
        };

        if window.modifiers().shift {
            let target_ix = candidate.unwrap_or(selected_entry);
            self.apply_range_gesture(selected_entry, target_ix);
        } else {
            self.mark_range_gesture = None;
        }
        let Some(candidate) = candidate else {
            return;
        };

        self.selected_entry = Some(candidate);
        self.scroll_to_selected_entry(cx);
    }

    fn select_last(&mut self, _: &menu::SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        if self.entries.last().is_some() {
            self.mark_range_gesture = None;
            self.selected_entry = Some(self.entries.len() - 1);
        }

        let last_entry = match &self.view_mode {
            GitPanelViewMode::Flat => self.entries.iter().rposition(GitListEntry::is_selectable),
            GitPanelViewMode::Tree(state) => {
                state.logical_indices.iter().rev().copied().find(|&index| {
                    self.entries
                        .get(index)
                        .is_some_and(GitListEntry::is_selectable)
                })
            }
        };

        if let Some(last_entry) = last_entry {
            self.selected_entry = Some(last_entry);
            self.scroll_to_selected_entry(cx);
        }
    }

    /// Show diff view at selected entry, only if the diff view is open
    fn move_diff_to_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_branch_mode() {
            self.move_branch_diff_to_entry(window, cx);
            return;
        }
        maybe!({
            let workspace = self.workspace.upgrade()?;
            let selected_index = self.selected_entry?;
            let entry = self.entries.get(selected_index)?.status_entry()?.clone();
            let target =
                Self::diff_target_for_section(self.section_for_entry_index(selected_index));

            match target {
                DiffTarget::Staged => {
                    if let Some(staged_diff) = workspace.read(cx).item_of_type::<StagedDiff>(cx) {
                        staged_diff.update(cx, |staged_diff, cx| {
                            staged_diff.move_to_entry(entry, window, cx);
                        });
                    }
                }
                DiffTarget::Unstaged => {
                    if let Some(unstaged_diff) = workspace.read(cx).item_of_type::<UnstagedDiff>(cx)
                    {
                        unstaged_diff.update(cx, |unstaged_diff, cx| {
                            unstaged_diff.move_to_entry(entry, window, cx);
                        });
                    }
                }
                DiffTarget::Uncommitted => {
                    if let Some(project_diff) = workspace.read(cx).item_of_type::<ProjectDiff>(cx) {
                        project_diff.update(cx, |project_diff, cx| {
                            project_diff.move_to_entry(entry, window, cx);
                        });
                    }
                }
            }

            Some(())
        });
    }

    fn first_entry(&mut self, _: &FirstEntry, window: &mut Window, cx: &mut Context<Self>) {
        self.select_first(&menu::SelectFirst, window, cx);
        self.move_diff_to_entry(window, cx);
    }

    fn last_entry(&mut self, _: &LastEntry, window: &mut Window, cx: &mut Context<Self>) {
        self.select_last(&menu::SelectLast, window, cx);
        self.move_diff_to_entry(window, cx);
    }

    fn next_entry(&mut self, _: &NextEntry, window: &mut Window, cx: &mut Context<Self>) {
        self.select_next(&menu::SelectNext, window, cx);
        self.move_diff_to_entry(window, cx);
    }

    fn previous_entry(&mut self, _: &PreviousEntry, window: &mut Window, cx: &mut Context<Self>) {
        self.select_previous(&menu::SelectPrevious, window, cx);
        self.move_diff_to_entry(window, cx);
    }

    fn focus_editor(&mut self, _: &FocusEditor, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_repository.is_none() {
            return;
        }
        self.set_active_tab(GitPanelTab::Changes, window, cx);
        if self.commit_editor_layout.is_collapsed() {
            self.toggle_commit_editor(&ToggleCommitEditor, window, cx);
        }
        self.commit_editor.update(cx, |editor, cx| {
            window.focus(&editor.focus_handle(cx), cx);
        });
        cx.notify();
    }

    fn select_first_entry_if_none(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Branch mode can list files while there are no uncommitted changes.
        if !self.entries.is_empty() && self.selected_entry.is_none() {
            self.select_first(&menu::SelectFirst, window, cx);
        }
    }

    fn select_last_entry_if_out_of_bounds(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(idx) = self.selected_entry
            && idx >= self.entries.len()
        {
            self.select_last(&menu::SelectLast, window, cx);
        }
    }

    fn focus_changes_list(
        &mut self,
        _: &FocusChanges,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_focus_handle.focus(window, cx);
        self.select_first_entry_if_none(window, cx);
    }

    fn get_selected_entry(&self) -> Option<&GitListEntry> {
        self.selected_entry.and_then(|i| self.entries.get(i))
    }

    fn has_untracked_files(&self) -> bool {
        self.change_entries
            .iter()
            .any(|entry| entry.status.is_untracked())
    }

    fn directory_descendants(&self, entry_index: usize) -> Option<&[GitStatusEntry]> {
        let GitListEntry::Directory(directory) = self.entries.get(entry_index)? else {
            return None;
        };

        self.view_mode
            .tree_state()?
            .directory_descendants
            .get(&directory.key)
            .map(Vec::as_slice)
    }

    /// Returns the list of entries that are children of the directory where the
    /// context menu is deployed, if deployed.
    fn directory_context_descendants(&self) -> Option<&[GitStatusEntry]> {
        let entry_index = self.context_menu.as_ref()?.target_entry_index?;
        self.directory_descendants(entry_index)
    }

    fn is_staged_tracked(entry: &GitStatusEntry) -> bool {
        !entry.status.is_created() && entry.staging.has_staged()
    }

    fn contains_staged_tracked_entry<'a>(
        entries: impl IntoIterator<Item = &'a GitStatusEntry>,
    ) -> bool {
        entries.into_iter().any(Self::is_staged_tracked)
    }

    fn staged_tracked_entries<'a>(
        entries: impl IntoIterator<Item = &'a GitStatusEntry>,
    ) -> Vec<GitStatusEntry> {
        entries
            .into_iter()
            .filter(|entry| Self::is_staged_tracked(entry))
            .cloned()
            .collect()
    }

    fn open_diff(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tab == GitPanelTab::History {
            self.open_selected_history_commit(window, cx);
            return;
        }
        if self.selection_target_kind() == Some(SelectionTargetKind::Directory)
            && let Some(GitListEntry::Directory(dir_entry)) = self
                .selected_entry
                .and_then(|i| self.entries.get(i))
                .cloned()
        {
            self.toggle_directory(&dir_entry.key, window, cx);
            return;
        }
        if self.is_branch_mode() {
            let entry = self
                .selected_entry
                .and_then(|index| self.entries.get(index))
                .and_then(GitListEntry::status_entry)
                .cloned();
            if let Some(entry) = entry {
                if let Some(branch_diff) = self.branch_diff_showing(&entry, cx) {
                    branch_diff.focus_handle(cx).focus(window, cx);
                    branch_diff.update(cx, |branch_diff, cx| branch_diff.autoscroll(cx));
                    return;
                }
                self.open_branch_diff(Some(entry), window, cx);
                self.list_focus_handle.focus(window, cx);
            }
            return;
        }
        maybe!({
            let selected_index = self.selected_entry?;
            let entry = self.entries.get(selected_index)?.status_entry()?;
            let workspace = self.workspace.upgrade()?;
            let git_repo = self.active_repository.as_ref()?;
            let target =
                Self::diff_target_for_section(self.section_for_entry_index(selected_index));

            if target == DiffTarget::Uncommitted
                && let Some(project_diff) = workspace.read(cx).active_item_as::<ProjectDiff>(cx)
                && let Some(project_path) = project_diff.read(cx).active_project_path(cx)
                && Some(&entry.repo_path)
                    == git_repo
                        .read(cx)
                        .project_path_to_repo_path(&project_path, cx)
                        .as_ref()
            {
                project_diff.focus_handle(cx).focus(window, cx);
                project_diff.update(cx, |project_diff, cx| project_diff.autoscroll(cx));
                return None;
            };

            self.workspace
                .update(cx, |workspace, cx| match target {
                    DiffTarget::Uncommitted => {
                        ProjectDiff::deploy_at(workspace, Some(entry.clone()), window, cx);
                    }
                    DiffTarget::Staged => {
                        StagedDiff::deploy_at(workspace, Some(entry.clone()), window, cx);
                    }
                    DiffTarget::Unstaged => {
                        UnstagedDiff::deploy_at(workspace, Some(entry.clone()), window, cx);
                    }
                })
                .ok();
            self.list_focus_handle.focus(window, cx);

            Some(())
        });
    }

    fn open_solo_diff(
        &mut self,
        _: &menu::SecondaryConfirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A file diff shows uncommitted changes, so branch rows open the
        // branch diff instead.
        if self.is_branch_mode() {
            self.open_diff(&menu::Confirm, window, cx);
            return;
        }
        let Some(repository) = self.active_repository.clone() else {
            return;
        };

        for (entry, section) in self.effective_file_rows() {
            SoloDiffView::open_or_focus(
                entry,
                repository.clone(),
                Self::diff_base_for_section(section),
                self.workspace.clone(),
                window,
                cx,
            )
            .detach_and_notify_err(self.workspace.clone(), window, cx);
        }
    }

    /// The file rows a section-aware operation should act on, each paired with
    /// the section its row is in. The marked rows when a multi-selection
    /// exists, the selected entry otherwise.
    ///
    /// Unlike `effective_status_entries`, a multi-selection is not deduplicated
    /// by path, so a partially staged file marked in both "Staged" and
    /// "Unstaged" yields two rows. Without a multi-selection, every entry is
    /// paired with the selected row's section, including the descendants of a
    /// selected directory.
    fn effective_file_rows(&self) -> Vec<(GitStatusEntry, Option<Section>)> {
        if self.use_selected_entry() {
            let section = self
                .selected_entry
                .and_then(|index| self.section_for_entry_index(index));

            return self
                .effective_status_entries()
                .into_iter()
                .map(|entry| (entry, section))
                .collect();
        }

        self.marked_file_rows()
    }

    fn view_file(&mut self, _: &ViewFile, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.active_repository.as_ref() else {
            return;
        };
        let project_paths = self
            .effective_status_entries()
            .iter()
            .filter_map(|entry| {
                repository
                    .read(cx)
                    .repo_path_to_project_path(&entry.repo_path, cx)
            })
            .collect::<Vec<_>>();

        for project_path in project_paths {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace
                        .open_path_preview(project_path, None, false, false, true, window, cx)
                        .detach_and_notify_err(self.workspace.clone(), window, cx);
                })
                .log_err();
        }
    }

    fn view_file_history(
        &mut self,
        _: &git::FileHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.effective_status_entries();
        if entries.len() <= 1 {
            cx.propagate();
            return;
        }
        let entries = entries
            .into_iter()
            .filter(|entry| self.has_file_history(entry))
            .collect::<Vec<_>>();
        let Some(repository) = self.active_repository.as_ref() else {
            return;
        };
        let repository_id = repository.read(cx).id;
        let git_store = self.project.read(cx).git_store().clone();
        self.workspace
            .update(cx, |workspace, cx| {
                for entry in entries {
                    crate::git_graph::open_or_reuse_graph(
                        workspace,
                        repository_id,
                        git_store.clone(),
                        LogSource::Path(entry.repo_path),
                        None,
                        window,
                        cx,
                    );
                }
            })
            .log_err();
        cx.stop_propagation();
    }

    fn copy_path(&mut self, _: &CopyPath, _: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.active_repository.as_ref() else {
            cx.propagate();
            return;
        };
        let paths = self.effective_repo_paths();
        if paths.is_empty() {
            cx.propagate();
            return;
        }
        let repo = repo.read(cx);
        cx.write_to_clipboard(ClipboardItem::new_string(
            paths
                .into_iter()
                .map(|path| {
                    repo.repo_path_to_abs_path(&path)
                        .to_string_lossy()
                        .into_owned()
                })
                .join("\n"),
        ));
    }

    fn copy_relative_path(&mut self, _: &CopyRelativePath, _: &mut Window, cx: &mut Context<Self>) {
        let paths = self.effective_repo_paths();
        if paths.is_empty() {
            cx.propagate();
            return;
        }
        let path_style = self.project.read(cx).path_style(cx);
        cx.write_to_clipboard(ClipboardItem::new_string(
            paths
                .into_iter()
                .map(|path| path.display(path_style).into_owned())
                .join("\n"),
        ));
    }

    fn open_selected_entry_on_click(
        &mut self,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry_primary_click_action =
            GitPanelSettings::get_global(cx).entry_primary_click_action;
        let action = match (entry_primary_click_action, secondary) {
            (GitPanelClickBehavior::ProjectDiff, false) => GitPanelClickBehavior::ProjectDiff,
            (GitPanelClickBehavior::ProjectDiff, true) => GitPanelClickBehavior::FileDiff,
            (GitPanelClickBehavior::FileDiff, false) => GitPanelClickBehavior::FileDiff,
            (GitPanelClickBehavior::FileDiff, true) => GitPanelClickBehavior::ProjectDiff,
            (GitPanelClickBehavior::ViewFile, false) => GitPanelClickBehavior::ViewFile,
            (GitPanelClickBehavior::ViewFile, true) => GitPanelClickBehavior::ProjectDiff,
        };
        match action {
            GitPanelClickBehavior::ProjectDiff => {
                self.open_diff(&Default::default(), window, cx);
                self.list_focus_handle.focus(window, cx);
            }
            GitPanelClickBehavior::FileDiff => {
                self.open_solo_diff(&Default::default(), window, cx);
            }
            GitPanelClickBehavior::ViewFile => {
                self.view_file(&Default::default(), window, cx);
            }
        }
    }

    fn revert_selected(
        &mut self,
        action: &RestoreFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = self.discard_targets();
        self.revert_entries(targets, action.skip_prompt, window, cx);
    }

    /// The files a discard acts on, mirroring `effective_file_rows`.
    ///
    /// A partially staged file has a row in both the "Staged" and "Unstaged"
    /// sections; discarding through its "Unstaged" row keeps the staged half.
    fn discard_targets(&self) -> Vec<DiscardTarget> {
        let section_scope = |section: Option<Section>| {
            if section == Some(Section::Unstaged) {
                DiscardScope::Unstaged
            } else {
                DiscardScope::All
            }
        };

        let mut targets: Vec<DiscardTarget> = Vec::new();
        let mut target_index_by_path: HashMap<RepoPath, usize> = HashMap::default();

        for (entry, section) in self.effective_file_rows() {
            // A file selected in both sections loses its whole diff.
            let scope = section_scope(section);

            match target_index_by_path.get(&entry.repo_path) {
                Some(&index) => {
                    if scope == DiscardScope::All
                        && let Some(target) = targets.get_mut(index)
                    {
                        target.scope = DiscardScope::All;
                    }
                }
                None => {
                    target_index_by_path.insert(entry.repo_path.clone(), targets.len());
                    targets.push(DiscardTarget::new(entry, scope));
                }
            }
        }

        targets
    }

    /// Returns the repo path and whether it represents a directory for the
    /// currently selected entry, provided the entry can be added to an ignore
    /// file.
    ///
    /// A file is eligible when its status reports it as newly created. A
    /// directory is eligible only when all of its descendants are newly created.
    fn selected_ignorable_path(&self) -> Option<(RepoPath, bool)> {
        let selected_index = self.selected_entry?;
        let list_entry = self.entries.get(selected_index)?;

        if let Some(directory) = list_entry.directory_entry() {
            self.directory_descendants(selected_index)?
                .iter()
                .all(|entry| entry.status.is_created())
                .then(|| (directory.key.path.clone(), true))
        } else {
            let entry = list_entry.status_entry()?;
            entry
                .status
                .is_created()
                .then(|| (entry.repo_path.clone(), false))
        }
    }

    fn selected_ignorable_paths(&self) -> Vec<(RepoPath, bool)> {
        if self.selection_target_kind() == Some(SelectionTargetKind::Multiple) {
            let entries = self.effective_status_entries();
            if entries.iter().any(|entry| !entry.status.is_created()) {
                return Vec::new();
            }
            entries
                .into_iter()
                .map(|entry| (entry.repo_path, false))
                .collect()
        } else {
            self.selected_ignorable_path().into_iter().collect()
        }
    }

    fn add_to_gitignore(
        &mut self,
        _: &git::AddToGitignore,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.selected_ignorable_paths();
        if paths.is_empty() {
            return;
        }

        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        let receivers = active_repository.update(cx, |repo, _| {
            paths
                .iter()
                .map(|(repo_path, is_dir)| repo.add_path_to_gitignore(repo_path, *is_dir))
                .collect::<Vec<_>>()
        });

        for receiver in receivers {
            let workspace = self.workspace.clone();
            cx.spawn(async move |_, cx| {
                if let Err(error) = receiver.await? {
                    if let Some(workspace) = workspace.upgrade() {
                        cx.update(|cx| {
                            show_error_toast(workspace, "add to .gitignore", error, cx);
                        });
                    }
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        }
    }

    fn add_to_git_info_exclude(
        &mut self,
        _: &git::AddToGitInfoExclude,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.selected_ignorable_paths();
        if paths.is_empty() {
            return;
        }

        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        let receivers = active_repository.update(cx, |repo, _| {
            paths
                .iter()
                .map(|(repo_path, is_dir)| repo.add_path_to_git_info_exclude(repo_path, *is_dir))
                .collect::<Vec<_>>()
        });

        for receiver in receivers {
            let workspace = self.workspace.clone();
            cx.spawn(async move |_, cx| {
                if let Err(error) = receiver.await? {
                    if let Some(workspace) = workspace.upgrade() {
                        cx.update(|cx| {
                            show_error_toast(workspace, "add to .git/info/exclude", error, cx);
                        });
                    }
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        }
    }

    fn revert_entries(
        &mut self,
        targets: Vec<DiscardTarget>,
        skip_prompt: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }

        maybe!({
            let active_repo = self.active_repository.clone()?;
            let workspace = self.workspace.clone();
            let path_style = self.project.read(cx).path_style(cx);

            let staged = targets
                .iter()
                .filter(|target| {
                    target.scope == DiscardScope::All && target.entry.status.staging().has_staged()
                })
                .map(|target| target.entry.clone())
                .collect::<Vec<_>>();

            let (untracked, tracked): (Vec<_>, Vec<_>) =
                targets.into_iter().partition(DiscardTarget::is_trashed);
            let untracked = untracked
                .into_iter()
                .map(|target| target.entry)
                .collect::<Vec<_>>();

            let changes = if tracked
                .iter()
                .all(|target| target.scope == DiscardScope::Unstaged)
                && tracked.iter().any(DiscardTarget::keeps_staged_changes)
            {
                "unstaged changes"
            } else {
                "changes"
            };

            let prompt = if skip_prompt {
                None
            } else if tracked.len() + untracked.len() == 1 {
                let (entry, is_trashed) = tracked
                    .first()
                    .map(|target| (&target.entry, false))
                    .or_else(|| untracked.first().map(|entry| (entry, true)))?;

                let (message, confirm_text) = if entry.status.is_deleted() {
                    (
                        "Are you sure you want to restore ".to_string(),
                        "Restore File",
                    )
                } else if is_trashed {
                    ("Trash ".to_string(), "Trash")
                } else {
                    (
                        format!("Are you sure you want to discard {changes} to "),
                        "Discard Changes",
                    )
                };

                Some(window.prompt(
                    PromptLevel::Warning,
                    &format!(
                        "{}{}?",
                        message,
                        MarkdownInlineCode(
                            entry
                                .repo_path
                                .file_name()
                                .unwrap_or(entry.repo_path.display(path_style).as_ref())
                        )
                    ),
                    None,
                    &[confirm_text, "Cancel"],
                    cx,
                ))
            } else {
                let (message, confirm_text) = match (tracked.len(), untracked.len()) {
                    (0, 0) => return Some(()),
                    (tracked_count, 0) => (
                        format!("Discard {changes} to {tracked_count} files?"),
                        "Discard",
                    ),
                    (0, untracked_count) => (format!("Trash {untracked_count} files?"), "Trash"),
                    (tracked_count, untracked_count) => (
                        format!(
                            "Discard {changes} to {tracked_count} files and trash {untracked_count} files?"
                        ),
                        "Discard and Trash",
                    ),
                };

                Some(window.prompt(
                    PromptLevel::Warning,
                    &message,
                    None,
                    &[confirm_text, "Cancel"],
                    cx,
                ))
            };

            // Resolve paths NOW, before entering async context.
            let paths = untracked
                .iter()
                .filter_map(|entry| {
                    active_repo
                        .read(cx)
                        .repo_path_to_project_path(&entry.repo_path, cx)
                })
                .collect::<Vec<_>>();

            cx.spawn_in(window, async move |this, cx| {
                if let Some(prompt) = prompt {
                    if prompt.await? != 0 {
                        return Ok(());
                    }
                }

                if !staged.is_empty() || !tracked.is_empty() {
                    this.update_in(cx, |this, window, cx| {
                        if !staged.is_empty() {
                            this.change_file_stage(false, staged, cx);
                        }

                        if !tracked.is_empty() {
                            this.perform_checkout(tracked, window, cx);
                        }
                    })?;
                }

                for path in paths {
                    let task = workspace.update(cx, |workspace, cx| {
                        workspace
                            .project()
                            .update(cx, |project, cx| project.trash_file(path, cx))
                    })?;

                    if let Some(task) = task {
                        task.await?;
                    }
                }

                Ok(())
            })
            .detach_and_prompt_err(
                "Failed to revert changes",
                window,
                cx,
                |e, _, _| Some(format!("{e}")),
            );

            Some(())
        });
    }

    fn perform_checkout(
        &mut self,
        targets: Vec<DiscardTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        let task = cx.spawn_in(window, async move |this, cx| {
            let tasks: Vec<_> = workspace.update(cx, |workspace, cx| {
                workspace.project().update(cx, |project, cx| {
                    targets
                        .iter()
                        .filter_map(|target| {
                            let path = active_repository
                                .read(cx)
                                .repo_path_to_project_path(&target.entry.repo_path, cx)?;
                            Some(project.open_buffer(path, cx))
                        })
                        .collect()
                })
            })?;

            let buffers = futures::future::join_all(tasks).await;

            let (unstaged_targets, all_targets): (Vec<_>, Vec<_>) = targets
                .into_iter()
                .partition(|target| target.scope == DiscardScope::Unstaged);
            let checkouts = this.update_in(cx, |this, window, cx| {
                let checkouts = active_repository.update(cx, |repo, cx| {
                    [(Some("HEAD"), all_targets), (None, unstaged_targets)]
                        .into_iter()
                        .filter(|(_, targets)| !targets.is_empty())
                        .map(|(commit, targets)| {
                            repo.checkout_files(
                                commit,
                                targets
                                    .into_iter()
                                    .map(|target| target.entry.repo_path)
                                    .collect(),
                                cx,
                            )
                        })
                        .collect::<Vec<_>>()
                });
                this.update_visible_entries(window, cx);
                checkouts
            })?;
            // Dropping a checkout task cancels it and leaves its pending op
            // running, so wait for both before reporting the first error.
            futures::future::join_all(checkouts)
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            let tasks: Vec<_> = cx.update(|_, cx| {
                buffers
                    .iter()
                    .filter_map(|buffer| {
                        buffer.as_ref().ok()?.update(cx, |buffer, cx| {
                            buffer.is_dirty().then(|| buffer.reload(cx))
                        })
                    })
                    .collect()
            })?;

            futures::future::join_all(tasks).await;

            Ok(())
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;

            this.update_in(cx, |this, window, cx| {
                if let Err(err) = result {
                    this.update_visible_entries(window, cx);
                    this.show_error_toast("checkout", err, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn restore_tracked_files(
        &mut self,
        _: &RestoreTrackedFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self
            .directory_context_descendants()
            .map(Self::staged_tracked_entries)
            .unwrap_or_else(|| Self::staged_tracked_entries(self.change_entries.iter()));

        match entries.len() {
            0 => return,
            1 => {
                let targets = entries
                    .into_iter()
                    .map(|entry| DiscardTarget::new(entry, DiscardScope::All))
                    .collect();
                return self.revert_entries(targets, false, window, cx);
            }
            _ => {}
        }
        let mut details = entries
            .iter()
            .filter_map(|entry| entry.repo_path.as_ref().file_name())
            .map(|filename| filename.to_string())
            .take(5)
            .join("\n");
        if entries.len() > 5 {
            details.push_str(&format!("\nand {} more…", entries.len() - 5))
        }

        #[derive(strum::EnumIter, strum::VariantNames)]
        #[strum(serialize_all = "title_case")]
        enum RestoreCancel {
            RestoreTrackedFiles,
            Cancel,
        }
        let prompt = prompt(
            "Discard changes to these files?",
            Some(&details),
            window,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(RestoreCancel::RestoreTrackedFiles) = prompt.await {
                this.update_in(cx, |this, window, cx| {
                    let targets = entries
                        .into_iter()
                        .map(|entry| DiscardTarget::new(entry, DiscardScope::All))
                        .collect();
                    this.perform_checkout(targets, window, cx);
                })
                .ok();
            }
        })
        .detach();
    }

    fn clean_all(&mut self, _: &TrashUntrackedFiles, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let Some(active_repo) = self.active_repository.clone() else {
            return;
        };
        // Files added to the index are not untracked; trashing them would also
        // discard their staged contents.
        let to_delete = self
            .change_entries
            .iter()
            .filter(|status_entry| status_entry.status.is_untracked())
            .cloned()
            .collect::<Vec<_>>();

        match to_delete.len() {
            0 => return,
            1 => {
                let targets = to_delete
                    .into_iter()
                    .map(|entry| DiscardTarget::new(entry, DiscardScope::All))
                    .collect();
                return self.revert_entries(targets, false, window, cx);
            }
            _ => {}
        };

        let mut details = to_delete
            .iter()
            .map(|entry| {
                entry
                    .repo_path
                    .as_ref()
                    .file_name()
                    .map(|f| f.to_string())
                    .unwrap_or_default()
            })
            .take(5)
            .join("\n");

        if to_delete.len() > 5 {
            details.push_str(&format!("\nand {} more…", to_delete.len() - 5))
        }

        let prompt = prompt("Trash these files?", Some(&details), window, cx);
        cx.spawn_in(window, async move |_, cx| {
            match prompt.await? {
                TrashCancel::Trash => {}
                TrashCancel::Cancel => return Ok(()),
            }
            let tasks = workspace.update(cx, |workspace, cx| {
                to_delete
                    .iter()
                    .filter_map(|entry| {
                        workspace.project().update(cx, |project, cx| {
                            let project_path = active_repo
                                .read(cx)
                                .repo_path_to_project_path(&entry.repo_path, cx)?;
                            project.trash_file(project_path, cx)
                        })
                    })
                    .collect::<Vec<_>>()
            })?;
            let total_count = tasks.len();

            let results = futures::future::join_all(tasks).await;
            let errors: Vec<anyhow::Error> = results.into_iter().filter_map(|r| r.err()).collect();
            let failed_count = errors.len();
            if let Some(first_error) = errors.into_iter().next() {
                return Err(anyhow::anyhow!(
                    "Failed to trash {failed_count} of {total_count} files: {first_error:#}"
                ));
            }
            Ok(())
        })
        .detach_and_prompt_err("Failed to trash files", window, cx, |e, _, _| {
            Some(format!("{e}"))
        });
    }

    fn change_all_files_stage(&mut self, stage: bool, cx: &mut Context<Self>) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };
        cx.spawn({
            async move |this, cx| {
                let result = this
                    .update(cx, |_this, cx| {
                        active_repository.update(cx, |repo, cx| {
                            if stage {
                                repo.stage_all(cx)
                            } else {
                                repo.unstage_all(cx)
                            }
                        })
                    })?
                    .await;

                this.update(cx, |this, cx| {
                    if let Err(err) = result {
                        this.show_error_toast(if stage { "add" } else { "reset" }, err, cx);
                    }
                    this.update_counts(active_repository.read(cx));
                    cx.notify()
                })
            }
        })
        .detach();
    }

    fn stage_status_for_entry(entry: &GitStatusEntry, repo: &Repository) -> StageStatus {
        // Checking for current staged/unstaged file status is a chained operation:
        // 1. first, we check for any pending operation recorded in repository
        // 2. if there are no pending ops either running or finished, we then ask the repository
        //    for the most up-to-date file status read from disk - we do this since `entry` arg to this function `render_entry`
        //    is likely to be staled, and may lead to weird artifacts in the form of subsecond auto-uncheck/check on
        //    the checkbox's state (or flickering) which is undesirable.
        // 3. finally, if there is no info about this `entry` in the repo, we fall back to whatever status is encoded
        //    in `entry` arg.
        repo.pending_ops_for_path(&entry.repo_path)
            .and_then(|ops| {
                // In case the last operation in the list of pending operations
                // failed, we can't assume the stage status for this entry and
                // need to fallback to the actual state in the repo.
                if ops.last_op_errored() || last_op_keeps_staged_changes(&ops) {
                    return None;
                }

                if ops.staging() || ops.staged() {
                    Some(StageStatus::Staged)
                } else {
                    Some(StageStatus::Unstaged)
                }
            })
            .or_else(|| {
                repo.status_for_path(&entry.repo_path)
                    .map(|status| status.status.staging())
            })
            .unwrap_or(entry.staging)
    }

    fn stage_status_for_directory(
        &self,
        entry: &GitTreeDirEntry,
        repo: &Repository,
    ) -> StageStatus {
        let GitPanelViewMode::Tree(tree_state) = &self.view_mode else {
            util::debug_panic!("We should never render a directory entry while in flat view mode");
            return StageStatus::Unstaged;
        };

        let Some(descendants) = tree_state.directory_descendants.get(&entry.key) else {
            return StageStatus::Unstaged;
        };

        let show_placeholders = self.show_placeholders && !self.has_staged_changes();
        let mut fully_staged_count = 0usize;
        let mut any_staged_or_partially_staged = false;

        for descendant in descendants {
            if show_placeholders && !descendant.status.is_created() {
                fully_staged_count += 1;
                any_staged_or_partially_staged = true;
            } else {
                match GitPanel::stage_status_for_entry(descendant, repo) {
                    StageStatus::Staged => {
                        fully_staged_count += 1;
                        any_staged_or_partially_staged = true;
                    }
                    StageStatus::PartiallyStaged => {
                        any_staged_or_partially_staged = true;
                    }
                    StageStatus::Unstaged => {}
                }
            }
        }

        if descendants.is_empty() {
            StageStatus::Unstaged
        } else if fully_staged_count == descendants.len() {
            StageStatus::Staged
        } else if any_staged_or_partially_staged {
            StageStatus::PartiallyStaged
        } else {
            StageStatus::Unstaged
        }
    }

    pub fn stage_all(&mut self, _: &StageAll, _window: &mut Window, cx: &mut Context<Self>) {
        self.change_all_files_stage(true, cx);
    }

    pub fn unstage_all(&mut self, _: &UnstageAll, _window: &mut Window, cx: &mut Context<Self>) {
        self.change_all_files_stage(false, cx);
    }

    fn toggle_staged_for_entry(
        &mut self,
        entry: &GitListEntry,
        intent: StageIntent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };
        let mut set_anchor: Option<RepoPath> = None;
        let mut clear_anchor = None;

        let (stage, repo_paths) = {
            let repo = active_repository.read(cx);
            match entry {
                GitListEntry::Status(status_entry)
                | GitListEntry::TreeStatus(GitTreeStatusEntry {
                    entry: status_entry,
                    ..
                }) => {
                    let repo_paths = vec![status_entry.clone()];
                    let stage = intent
                        .resolve_with(|| GitPanel::stage_status_for_entry(status_entry, &repo));

                    if stage {
                        set_anchor = Some(status_entry.repo_path.clone());
                    } else if let Some(op) = self.bulk_staging.clone()
                        && op.anchor == status_entry.repo_path
                    {
                        clear_anchor = Some(op.anchor);
                    }
                    (stage, repo_paths)
                }
                GitListEntry::Header(section) => {
                    let goal_staged_state = match intent {
                        StageIntent::Stage => true,
                        StageIntent::Unstage => false,
                        StageIntent::Toggle => !self.header_state(section.header).selected(),
                    };
                    let entries = self
                        .change_entries
                        .iter()
                        .filter(|status_entry| {
                            section.contains(status_entry, &repo)
                                && GitPanel::stage_status_for_entry(status_entry, &repo).as_bool()
                                    != Some(goal_staged_state)
                        })
                        .cloned()
                        .collect::<Vec<_>>();

                    (goal_staged_state, entries)
                }
                GitListEntry::Directory(entry) => {
                    let goal_stage =
                        intent.resolve_with(|| self.stage_status_for_directory(entry, repo));
                    let goal_staged_state = if goal_stage {
                        StageStatus::Staged
                    } else {
                        StageStatus::Unstaged
                    };

                    let entries = self
                        .view_mode
                        .tree_state()
                        .and_then(|state| state.directory_descendants.get(&entry.key))
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|status_entry| {
                            GitPanel::stage_status_for_entry(status_entry, &repo)
                                != goal_staged_state
                        })
                        .collect::<Vec<_>>();
                    (goal_stage, entries)
                }
                GitListEntry::EmptySection(_) => return,
            }
        };
        if let Some(anchor) = clear_anchor {
            if let Some(op) = self.bulk_staging.clone()
                && op.anchor == anchor
            {
                self.bulk_staging = None;
            }
        }
        if let Some(anchor) = set_anchor {
            self.set_bulk_staging_anchor(anchor, cx);
        }

        self.change_file_stage(stage, repo_paths, cx);
    }

    fn change_file_stage(
        &mut self,
        stage: bool,
        entries: Vec<GitStatusEntry>,
        cx: &mut Context<Self>,
    ) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };
        cx.spawn({
            async move |this, cx| {
                let result = this
                    .update(cx, |this, cx| {
                        let task = active_repository.update(cx, |repo, cx| {
                            let repo_paths = entries
                                .iter()
                                .map(|entry| entry.repo_path.clone())
                                .unique()
                                .collect();
                            if stage {
                                repo.stage_entries(repo_paths, cx)
                            } else {
                                repo.unstage_entries(repo_paths, cx)
                            }
                        });
                        this.update_counts(active_repository.read(cx));
                        cx.notify();
                        task
                    })?
                    .await;

                this.update(cx, |this, cx| {
                    if let Err(err) = result {
                        this.show_error_toast(if stage { "add" } else { "reset" }, err, cx);
                        this.update_counts(active_repository.read(cx));
                    }
                    cx.notify();
                })
            }
        })
        .detach();
    }

    pub fn total_staged_count(&self) -> usize {
        self.tracked_staged_count + self.new_staged_count + self.conflicted_staged_count
    }

    pub fn stash_pop(&mut self, _: &StashPop, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        cx.spawn({
            async move |this, cx| {
                let stash_task = active_repository
                    .update(cx, |repo, cx| repo.stash_pop(None, cx))
                    .await;
                this.update(cx, |this, cx| {
                    stash_task
                        .map_err(|e| {
                            this.show_error_toast("stash pop", e, cx);
                        })
                        .ok();
                    cx.notify();
                })
            }
        })
        .detach();
    }

    pub fn stash_apply(&mut self, _: &StashApply, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        cx.spawn({
            async move |this, cx| {
                let stash_task = active_repository
                    .update(cx, |repo, cx| repo.stash_apply(None, cx))
                    .await;
                this.update(cx, |this, cx| {
                    stash_task
                        .map_err(|e| {
                            this.show_error_toast("stash apply", e, cx);
                        })
                        .ok();
                    cx.notify();
                })
            }
        })
        .detach();
    }

    pub fn stash_all(&mut self, _: &StashAll, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt_for_stash_message(StashKind::All, window, cx);
    }

    pub fn stash_tracked(&mut self, _: &StashTracked, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt_for_stash_message(StashKind::Tracked, window, cx);
    }

    pub fn stash_staged(&mut self, _: &StashStaged, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt_for_stash_message(StashKind::Staged, window, cx);
    }

    fn prompt_for_stash_message(
        &mut self,
        kind: StashKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_repository.is_none() {
            return;
        }
        // `git::StashAll` is also registered on the workspace, which dispatches it while
        // `Workspace` is leased, so opening the modal inline would re-enter that update.
        cx.defer_in(window, move |this, window, cx| {
            let panel = cx.entity().downgrade();
            this.workspace
                .update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        StashMessageModal::new(panel, kind, window, cx)
                    });
                })
                .ok();
        });
    }

    fn perform_stash(&mut self, kind: StashKind, message: Option<String>, cx: &mut Context<Self>) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        cx.spawn({
            async move |this, cx| {
                let stash_task = active_repository
                    .update(cx, |repo, cx| match kind {
                        StashKind::All => repo.stash_all(message, cx),
                        StashKind::Tracked => repo.stash_tracked(message, cx),
                        StashKind::Staged => repo.stash_staged(message, cx),
                    })
                    .await;
                this.update(cx, |this, cx| {
                    stash_task
                        .map_err(|e| {
                            this.show_error_toast(kind.error_action(), e, cx);
                        })
                        .ok();
                    cx.notify();
                })
            }
        })
        .detach();
    }

    pub fn commit_message_buffer(&self, cx: &App) -> Entity<Buffer> {
        self.commit_editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .unwrap()
    }

    fn toggle_staged_for_selected(
        &mut self,
        _: &git::ToggleStaged,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target_kind) = self.selection_target_kind() else {
            return;
        };

        if target_kind == SelectionTargetKind::Multiple {
            let entries = self.effective_status_entries();
            let should_unstage = self.should_unstage(target_kind, &entries, cx);
            return self.change_file_stage(!should_unstage, entries, cx);
        }

        let Some(selected_index) = self.selected_entry else {
            return;
        };

        let Some(selected_entry) = self.entries.get(selected_index).cloned() else {
            return;
        };

        if self.is_resolved_conflict(selected_index, cx) {
            return;
        }

        let intent = self.stage_intent_for_entry_index(selected_index);
        self.toggle_staged_for_entry(&selected_entry, intent, window, cx);
    }

    fn stage_range(&mut self, _: &git::StageRange, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.selected_entry else {
            return;
        };
        let stage = self.stage_intent_for_entry_index(index) != StageIntent::Unstage;
        self.stage_bulk(index, stage, cx);
    }

    fn stage_selected(&mut self, _: &git::StageFile, _window: &mut Window, cx: &mut Context<Self>) {
        let to_stage = self
            .effective_status_entries()
            .into_iter()
            .filter(|entry| entry.staging != StageStatus::Staged)
            .collect::<Vec<_>>();
        if !to_stage.is_empty() {
            self.change_file_stage(true, to_stage, cx);
        }
    }

    fn unstage_selected(
        &mut self,
        _: &git::UnstageFile,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let to_unstage = self
            .effective_status_entries()
            .into_iter()
            .filter(|entry| entry.staging != StageStatus::Unstaged)
            .collect::<Vec<_>>();
        if !to_unstage.is_empty() {
            self.change_file_stage(false, to_unstage, cx);
        }
    }

    fn stage_section(
        &mut self,
        _: &git::StageSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.change_selected_section_stage(StageIntent::Stage, window, cx);
    }

    fn unstage_section(
        &mut self,
        _: &git::UnstageSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.change_selected_section_stage(StageIntent::Unstage, window, cx);
    }

    fn change_selected_section_stage(
        &mut self,
        intent: StageIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected_index) = self.selected_entry else {
            return;
        };
        let Some(section) = self.section_for_entry_index(selected_index) else {
            return;
        };
        self.toggle_staged_for_entry(
            &GitListEntry::Header(GitHeaderEntry { header: section }),
            intent,
            window,
            cx,
        );
    }

    fn on_commit(&mut self, _: &Commit, window: &mut Window, cx: &mut Context<Self>) {
        let is_amend = self.amend_pending;
        if self.commit(&self.commit_editor.focus_handle(cx), window, cx) {
            if is_amend {
                telemetry::event!("Git Amended", source = "Git Panel");
            } else {
                telemetry::event!("Git Committed", source = "Git Panel");
            }
        }
    }

    /// Commits staged changes with the current commit message.
    /// When `amend_pending` is true, performs an amend commit instead.
    ///
    /// Returns `true` if the commit was executed, `false` otherwise.
    pub(crate) fn commit(
        &mut self,
        commit_editor_focus_handle: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if commit_editor_focus_handle.contains_focused(window, cx) {
            let options = self.commit_options();
            self.commit_changes(options, window, cx);
            true
        } else {
            cx.propagate();
            false
        }
    }

    fn on_amend(&mut self, _: &Amend, window: &mut Window, cx: &mut Context<Self>) {
        if self.amend(&self.commit_editor.focus_handle(cx), window, cx) {
            telemetry::event!("Git Amended", source = "Git Panel");
        }
    }

    /// Enters the amend state on first invocation, loading the last commit
    /// message for editing. On second invocation, performs the amend commit
    /// by delegating to [`Self::commit`]. Returns `true` if a commit was
    /// executed.
    pub(crate) fn amend(
        &mut self,
        commit_editor_focus_handle: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if commit_editor_focus_handle.contains_focused(window, cx) {
            if self.head_commit(cx).is_some() {
                if !self.amend_pending {
                    self.toggle_amend_pending(cx);
                } else {
                    return self.commit(commit_editor_focus_handle, window, cx);
                }
            }
            false
        } else {
            cx.propagate();
            false
        }
    }
    pub fn head_commit(&self, cx: &App) -> Option<CommitDetails> {
        self.active_repository
            .as_ref()
            .and_then(|repo| repo.read(cx).head_commit.as_ref())
            .cloned()
    }

    pub fn load_last_commit_message(&mut self, cx: &mut Context<Self>) {
        let Some(head_commit) = self.head_commit(cx) else {
            return;
        };

        let recent_sha = head_commit.sha.to_string();
        let detail_task = self.load_commit_details(recent_sha, cx);
        cx.spawn(async move |this, cx| {
            if let Ok(message) = detail_task.await.map(|detail| detail.message) {
                this.update(cx, |this, cx| {
                    this.commit_message_buffer(cx).update(cx, |buffer, cx| {
                        let start = buffer.anchor_before(0);
                        let end = buffer.anchor_after(buffer.len());
                        buffer.edit([(start..end, message)], None, cx);
                    });
                })
                .log_err();
            }
        })
        .detach();
    }

    fn custom_or_suggested_commit_message(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let git_commit_language = self
            .commit_editor
            .read(cx)
            .language_at(MultiBufferOffset(0), cx);
        let message = self.commit_editor.read(cx).text(cx);
        if message.is_empty() {
            return self
                .suggest_commit_message(cx)
                .filter(|message| !message.trim().is_empty());
        } else if message.trim().is_empty() {
            return None;
        }
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(message, cx);
            buffer.set_language(git_commit_language, cx);
            buffer
        });
        let editor = cx.new(|cx| Editor::for_buffer(buffer, None, window, cx));
        let wrapped_message = editor.update(cx, |editor, cx| {
            editor.select_all(&Default::default(), window, cx);
            editor.rewrap(
                RewrapOptions {
                    override_language_settings: false,
                    preserve_existing_whitespace: true,
                    line_length: None,
                },
                cx,
            );
            editor.text(cx)
        });
        if wrapped_message.trim().is_empty() {
            return None;
        }
        Some(wrapped_message)
    }

    fn has_commit_message(&self, cx: &mut Context<Self>) -> bool {
        let text = self.commit_editor.read(cx).text(cx);
        if !text.trim().is_empty() {
            true
        } else if text.is_empty() {
            self.suggest_commit_message(cx)
                .is_some_and(|text| !text.trim().is_empty())
        } else {
            false
        }
    }

    pub(crate) fn commit_options(&self) -> CommitOptions {
        CommitOptions {
            amend: self.amend_pending,
            signoff: self.signoff_enabled,
            allow_empty: false,
            no_verify: self.skip_hooks_enabled,
        }
    }

    pub(crate) fn commit_changes(
        &mut self,
        options: CommitOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };
        let error_spawn = |message, window: &mut Window, cx: &mut App| {
            let prompt = window.prompt(PromptLevel::Warning, message, None, &["OK"], cx);
            cx.spawn(async move |_| {
                prompt.await.ok();
            })
            .detach();
        };

        if self.has_unstaged_conflicts() {
            error_spawn(
                "There are still conflicts. You must stage these before committing",
                window,
                cx,
            );
            return;
        }

        let askpass = self.askpass_delegate("git commit", window, cx);
        let commit_message = self.custom_or_suggested_commit_message(window, cx);

        let Some(mut message) = commit_message else {
            self.commit_editor
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
            return;
        };

        let submitted_history = (self.commit_history_settings(cx).0
            != settings::GitCommitHistorySource::Off)
            .then(|| {
                let path = active_repository
                    .read(cx)
                    .work_directory_abs_path
                    .to_string_lossy()
                    .into_owned();
                (path, message.clone())
            });
        let submitted_repository = active_repository.clone();
        let submitted_buffer = self.commit_message_buffer(cx);
        let submitted_version = submitted_buffer.read(cx).version();
        if self.add_coauthors {
            self.fill_co_authors(&mut message, cx);
        }

        let task = if self.has_staged_changes() {
            // Repository serializes all git operations, so we can just send a commit immediately
            let commit_task = active_repository.update(cx, |repo, cx| {
                repo.commit(message.into(), None, options, askpass, cx)
            });
            cx.background_spawn(async move { commit_task.await? })
        } else {
            let changed_files = self
                .change_entries
                .iter()
                .filter(|status_entry| !status_entry.status.is_created())
                .map(|status_entry| status_entry.repo_path.clone())
                .collect::<Vec<_>>();

            if changed_files.is_empty() && !options.amend {
                error_spawn("No changes to commit", window, cx);
                return;
            }

            let stage_task =
                active_repository.update(cx, |repo, cx| repo.stage_entries(changed_files, cx));
            cx.spawn(async move |_, cx| {
                stage_task.await?;
                let commit_task = active_repository.update(cx, |repo, cx| {
                    repo.commit(message.into(), None, options, askpass, cx)
                });
                commit_task.await?
            })
        };
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.pending_commit.take();

                match result {
                    Ok(()) => {
                        if let Some((path, message)) = submitted_history {
                            this.record_commit_history(&path, message, cx);
                        }
                        if this.active_repository.as_ref() != Some(&submitted_repository)
                            || this.commit_message_buffer(cx) != submitted_buffer
                        {
                            if !options.amend
                                && submitted_buffer.read(cx).version() == submitted_version
                            {
                                submitted_buffer.update(cx, |buffer, cx| {
                                    buffer.set_text("", cx);
                                });
                            }
                            this.serialize(cx);
                            return;
                        }
                        this.set_skip_hooks_enabled(false, cx);
                        if options.amend {
                            this.set_amend_pending(false, cx);
                        } else {
                            this.commit_editor
                                .update(cx, |editor, cx| editor.clear(window, cx));
                            this.original_commit_message = None;
                            this.serialize(cx);
                        }
                    }
                    Err(e) => this.show_error_toast("commit", e, cx),
                }
            })
            .ok();
        });

        self.pending_commit = Some(task);
    }

    pub(crate) fn uncommit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.active_repository.clone() else {
            return;
        };
        telemetry::event!("Git Uncommitted");

        let confirmation = self.check_for_pushed_commits(window, cx);
        let prior_head = self.load_commit_details("HEAD".to_string(), cx);

        let task = cx.spawn_in(window, async move |this, cx| {
            let result = maybe!(async {
                if let Ok(true) = confirmation.await {
                    let prior_head = prior_head.await?;

                    repo.update(cx, |repo, cx| {
                        repo.reset("HEAD^".to_string(), ResetMode::Soft, cx)
                    })
                    .await??;

                    Ok(Some(prior_head))
                } else {
                    Ok(None)
                }
            })
            .await;

            this.update_in(cx, |this, window, cx| {
                this.pending_commit.take();
                match result {
                    Ok(None) => {}
                    Ok(Some(prior_commit)) => {
                        this.commit_editor.update(cx, |editor, cx| {
                            editor.set_text(prior_commit.message, window, cx)
                        });
                    }
                    Err(e) => this.show_error_toast("reset", e, cx),
                }
            })
            .ok();
        });

        self.pending_commit = Some(task);
    }

    fn check_for_pushed_commits(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl Future<Output = anyhow::Result<bool>> + use<> {
        let repo = self.active_repository.clone();
        let mut cx = window.to_async(cx);

        async move {
            let repo = repo.context("No active repository")?;

            let pushed_to: Vec<SharedString> = repo
                .update(&mut cx, |repo, _| repo.check_for_pushed_commits())
                .await??;

            if pushed_to.is_empty() {
                Ok(true)
            } else {
                #[derive(strum::EnumIter, strum::VariantNames)]
                #[strum(serialize_all = "title_case")]
                enum CancelUncommit {
                    Uncommit,
                    Cancel,
                }
                let detail = format!(
                    "This commit was already pushed to {}.",
                    pushed_to.into_iter().join(", ")
                );
                let result = cx
                    .update(|window, cx| prompt("Are you sure?", Some(&detail), window, cx))?
                    .await?;

                match result {
                    CancelUncommit::Cancel => Ok(false),
                    CancelUncommit::Uncommit => Ok(true),
                }
            }
        }
    }

    /// Suggests a commit message based on the changed files and their statuses
    pub fn suggest_commit_message(&self, cx: &App) -> Option<String> {
        if let Some(merge_message) = self
            .active_repository
            .as_ref()
            .and_then(|repo| repo.read(cx).merge.message.as_ref())
        {
            return Some(merge_message.to_string());
        }

        let git_status_entry = if let Some(staged_entry) = &self.single_staged_entry {
            Some(staged_entry)
        } else if self.total_staged_count() == 0
            && let Some(single_tracked_entry) = &self.single_tracked_entry
        {
            Some(single_tracked_entry)
        } else {
            None
        }?;

        let action_text = if git_status_entry.status.is_deleted() {
            Some("Delete")
        } else if git_status_entry.status.is_created() {
            Some("Create")
        } else if git_status_entry.status.is_modified() {
            Some("Update")
        } else {
            None
        }?;

        let file_name = git_status_entry
            .repo_path
            .file_name()
            .unwrap_or_default()
            .to_string();

        Some(format!("{} {}", action_text, file_name))
    }

    fn generate_commit_message_action(
        &mut self,
        _: &git::GenerateCommitMessage,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.generate_commit_message(cx);
    }

    fn split_patch(patch: &str) -> Vec<String> {
        let mut result = Vec::new();
        let mut current_patch = String::new();

        for line in patch.lines() {
            if line.starts_with("---") && !current_patch.is_empty() {
                result.push(current_patch.trim_end_matches('\n').into());
                current_patch = String::new();
            }
            current_patch.push_str(line);
            current_patch.push('\n');
        }

        if !current_patch.is_empty() {
            result.push(current_patch.trim_end_matches('\n').into());
        }

        result
    }
    fn truncate_iteratively(patch: &str, max_bytes: usize) -> String {
        let mut current_size = patch.len();
        if current_size <= max_bytes {
            return patch.to_string();
        }
        let file_patches = Self::split_patch(patch);
        let mut file_infos: Vec<TruncatedPatch> = file_patches
            .iter()
            .filter_map(|patch| TruncatedPatch::from_unified_diff(patch))
            .collect();

        if file_infos.is_empty() {
            return patch.to_string();
        }

        current_size = file_infos.iter().map(|f| f.calculate_size()).sum::<usize>();
        while current_size > max_bytes {
            let file_idx = file_infos
                .iter()
                .enumerate()
                .filter(|(_, f)| f.hunks_to_keep > 1)
                .max_by_key(|(_, f)| f.hunks_to_keep)
                .map(|(idx, _)| idx);
            match file_idx {
                Some(idx) => {
                    let file = &mut file_infos[idx];
                    let size_before = file.calculate_size();
                    file.hunks_to_keep -= 1;
                    let size_after = file.calculate_size();
                    let saved = size_before.saturating_sub(size_after);
                    current_size = current_size.saturating_sub(saved);
                }
                None => {
                    break;
                }
            }
        }

        file_infos
            .iter()
            .map(|info| info.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn compress_commit_diff(diff_text: &str, max_bytes: usize) -> String {
        if diff_text.len() <= max_bytes {
            return diff_text.to_string();
        }

        let mut compressed = diff_text
            .lines()
            .map(|line| {
                if line.len() > 256 {
                    format!("{}...[truncated]\n", &line[..line.floor_char_boundary(256)])
                } else {
                    format!("{}\n", line)
                }
            })
            .collect::<Vec<_>>()
            .concat();

        if compressed.len() <= max_bytes {
            return compressed;
        }

        compressed = Self::truncate_iteratively(&compressed, max_bytes);

        compressed
    }

    async fn load_project_rules(
        project: &Entity<Project>,
        repo_work_dir: &Arc<Path>,
        cx: &mut AsyncApp,
    ) -> Option<String> {
        let rules_path = cx.update(|cx| {
            for worktree in project.read(cx).worktrees(cx) {
                let worktree_abs_path = worktree.read(cx).abs_path();
                if !worktree_abs_path.starts_with(&repo_work_dir) {
                    continue;
                }

                let worktree_snapshot = worktree.read(cx).snapshot();
                for rules_name in RULES_FILE_NAMES {
                    if let Ok(rel_path) = RelPath::from_unix_str(rules_name) {
                        if let Some(entry) = worktree_snapshot.entry_for_path(rel_path) {
                            if entry.is_file() {
                                return Some(ProjectPath {
                                    worktree_id: worktree.read(cx).id(),
                                    path: entry.path.clone(),
                                });
                            }
                        }
                    }
                }
            }
            None
        })?;

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(rules_path, cx))
            .await
            .ok()?;

        let content = buffer
            .read_with(cx, |buffer, _| buffer.text())
            .trim()
            .to_string();

        if content.is_empty() {
            None
        } else {
            Some(content)
        }
    }

    fn build_commit_message_prompt(
        prompt: &str,
        user_agents_md: Option<&str>,
        rules_content: Option<&str>,
        instructions: Option<&str>,
        recent_commit_messages: &[String],
        subject: &str,
        diff_text: &str,
    ) -> String {
        let user_agents_md_section = match user_agents_md {
            Some(user_agents_md) => format!(
                "\n\nThe user has provided the following rules that you should follow when writing the commit message. Project-specific rules may override these instructions when they conflict:\n\
                <rules>\n{user_agents_md}\n</rules>\n"
            ),
            None => String::new(),
        };

        let rules_section = match rules_content {
            Some(rules) => format!(
                "\n\nThe user has provided the following rules specific to this project that you should follow when writing the commit message:\n\
                <project_rules>\n{rules}\n</project_rules>\n"
            ),
            None => String::new(),
        };

        let instructions_section = match instructions {
            Some(instructions) if !instructions.trim().is_empty() => format!(
                "\n\nThe user has provided the following instructions for writing commit messages that you should follow:\n\
                <commit_message_instructions>\n{instructions}\n</commit_message_instructions>\n"
            ),
            _ => String::new(),
        };

        let recent_commit_messages_section = if recent_commit_messages.is_empty() {
            String::new()
        } else {
            let recent_commit_messages = recent_commit_messages
                .iter()
                .enumerate()
                .map(|(index, message)| format!("Commit {}:\n{}", index + 1, message.trim()))
                .join("\n\n---\n\n");
            format!(
                "\n\nUse the following recent commit messages only as style examples. Keep the generated message consistent with them:\n\
                <recent_commit_messages>\n{recent_commit_messages}\n</recent_commit_messages>\n"
            )
        };

        let subject_section = if subject.trim().is_empty() {
            String::new()
        } else {
            format!("\nHere is the user's subject line:\n{subject}")
        };

        format!(
            "{prompt}{user_agents_md_section}{rules_section}{instructions_section}{recent_commit_messages_section}{subject_section}\nHere are the changes in this commit:\n{diff_text}"
        )
    }

    /// Generates a commit message using an LLM.
    pub fn generate_commit_message(&mut self, cx: &mut Context<Self>) {
        if !self.can_commit() || !AgentSettings::get_global(cx).enabled(cx) {
            return;
        }

        let registry = LanguageModelRegistry::read_global(cx);
        let Some(model) = registry.commit_message_model(cx) else {
            return;
        };
        let provider = match registry.provider_for_model(&model) {
            Ok(provider) => provider,
            Err(error) => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace
                            .show_error(format!("Failed to generate commit message: {error}"), cx);
                    });
                }
                return;
            }
        };

        let Some(repo) = self.active_repository.clone() else {
            return;
        };

        telemetry::event!("Git Commit Message Generated");

        let diff = repo.update(cx, |repo, cx| {
            if self.has_staged_changes() {
                repo.diff(DiffType::HeadToIndex, cx)
            } else {
                repo.diff(DiffType::HeadToWorktree, cx)
            }
        });

        let recent_commit_tasks = repo.update(cx, |repo, _| {
            (0..RECENT_COMMIT_COUNT)
                .map(|index| {
                    let revision = if index == 0 {
                        "HEAD".to_string()
                    } else {
                        format!("HEAD~{index}")
                    };
                    repo.show(revision)
                })
                .collect::<Vec<_>>()
        });

        let temperature = AgentSettings::temperature_for_model(&model, cx);

        let include_project_rules =
            AgentSettings::get_global(cx).commit_message_include_project_rules;

        let instructions = AgentSettings::get_global(cx)
            .commit_message_instructions
            .clone();
        let project = self.project.clone();
        let repo_work_dir = repo.read(cx).work_directory_abs_path.clone();

        self.generate_commit_message_task = Some(cx.spawn(async move |this, mut cx| {
            async move {
                let _defer = cx.on_drop(&this, |this, _cx| {
                    this.generate_commit_message_task.take();
                });

                if let Some(task) = cx.update(|cx| {
                    (!provider.is_authenticated(cx)).then(|| provider.authenticate(cx))
                }) {
                    task.await.log_err();
                }

                let mut diff_text = match diff.await {
                    Ok(result) => match result {
                        Ok(text) => text,
                        Err(e) => {
                            Self::show_commit_message_error(&this, &e, cx);
                            return anyhow::Ok(());
                        }
                    },
                    Err(e) => {
                        Self::show_commit_message_error(&this, &e, cx);
                        return anyhow::Ok(());
                    }
                };

                const MAX_DIFF_BYTES: usize = 20_000;
                diff_text = Self::compress_commit_diff(&diff_text, MAX_DIFF_BYTES);

                let recent_commit_messages = futures::future::join_all(recent_commit_tasks)
                    .await
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, result)| match result {
                        Ok(Ok(commit)) => Some(commit.message.to_string()),
                        Ok(Err(error)) => {
                            if index == 0 {
                                log::debug!("failed to load recent commit messages: {error:?}");
                            }
                            None
                        }
                        Err(error) => {
                            if index == 0 {
                                log::debug!("failed to receive recent commit message: {error:?}");
                            }
                            None
                        }
                    })
                    .collect::<Vec<_>>();

                let rules_content = if include_project_rules {
                    Self::load_project_rules(&project, &repo_work_dir, &mut cx).await
                } else {
                    None
                };
                let user_agents_md = if include_project_rules {
                    cx.update(|cx| {
                        UserAgentsMd::global(cx)
                            .and_then(|user_agents_md| user_agents_md.content().cloned())
                    })
                } else {
                    None
                };

                let prompt = include_str!("../src/commit_message_prompt.txt");

                let subject = this.update(cx, |this, cx| {
                    this.commit_editor
                        .read(cx)
                        .text(cx)
                        .lines()
                        .next()
                        .map(ToOwned::to_owned)
                        .unwrap_or_default()
                })?;

                let content = Self::build_commit_message_prompt(
                    &prompt,
                    user_agents_md.as_deref(),
                    rules_content.as_deref(),
                    instructions.as_deref(),
                    &recent_commit_messages,
                    &subject,
                    &diff_text,
                );

                let request = LanguageModelRequest {
                    thread_id: None,
                    prompt_cache_key: None,
                    prompt_id: None,
                    intent: Some(CompletionIntent::GenerateGitCommitMessage),
                    messages: vec![LanguageModelRequestMessage {
                        role: Role::User,
                        content: vec![content.into()],
                        cache: false,
                        reasoning_details: None,
                    }],
                    tools: Vec::new(),
                    tool_choice: None,
                    stop: Vec::new(),
                    temperature,
                    thinking_allowed: false,
                    thinking_effort: None,
                    speed: None,
                    compact_at_tokens: None,
                    max_output_tokens: None,
                };

                let stream = provider.stream_completion_text(&model, request, cx);
                match stream.await {
                    Ok(mut messages) => {
                        let mut is_first_chunk = true;
                        while let Some(message) = messages.stream.next().await {
                            match message {
                                Ok(mut text) => {
                                    if text.is_empty() {
                                        continue;
                                    }
                                    this.update(cx, |this, cx| {
                                        this.commit_message_buffer(cx).update(cx, |buffer, cx| {
                                            if is_first_chunk && !buffer.is_line_blank(0) {
                                                text.insert(0, '\n');
                                            }
                                            let insert_position =
                                                buffer.anchor_before(buffer.len());
                                            buffer.edit(
                                                [(insert_position..insert_position, text)],
                                                None,
                                                cx,
                                            );
                                        });
                                    })?;
                                    is_first_chunk = false;
                                }
                                Err(e) => {
                                    Self::show_commit_message_error(&this, &e, cx);
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        Self::show_commit_message_error(&this, &e, cx);
                    }
                }

                anyhow::Ok(())
            }
            .log_err()
            .await
        }));
    }

    fn get_fetch_options(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<FetchOptions>> {
        let repo = self.active_repository.clone();
        let workspace = self.workspace.clone();

        cx.spawn_in(window, async move |_, cx| {
            let repo = repo?;
            let remotes = repo
                .update(cx, |repo, _| repo.get_remotes(None, false))
                .await
                .ok()?
                .log_err()?;

            let mut remotes: Vec<_> = remotes.into_iter().map(FetchOptions::Remote).collect();
            if remotes.len() > 1 {
                remotes.push(FetchOptions::All);
            }
            let selection = cx
                .update(|window, cx| {
                    picker_prompt::prompt(
                        "Pick which remote to fetch",
                        remotes.iter().map(|r| r.name()).collect(),
                        workspace,
                        window,
                        cx,
                    )
                })
                .ok()?
                .await?;
            remotes.get(selection).cloned()
        })
    }

    pub(crate) fn fetch(
        &mut self,
        is_fetch_all: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_push_and_pull(cx) {
            return;
        }

        let Some(repo) = self.active_repository.clone() else {
            return;
        };
        if !self.start_remote_operation(RemoteOperationKind::Fetch, cx) {
            return;
        }

        telemetry::event!("Git Fetched");
        let askpass = self.askpass_delegate("git fetch", window, cx);
        let this = cx.weak_entity();

        let fetch_options = if is_fetch_all {
            Task::ready(Some(FetchOptions::All))
        } else {
            self.get_fetch_options(window, cx)
        };

        window
            .spawn(cx, async move |cx| {
                let _clear_pending_remote_operation = cx.on_drop(&this, |this, cx| {
                    this.clear_remote_operation(cx);
                });

                let Some(fetch_options) = fetch_options.await else {
                    return Ok(());
                };
                let fetch = repo.update(cx, |repo, cx| {
                    repo.fetch(fetch_options.clone(), Some(askpass), cx)
                });

                let remote_message = fetch.await?;
                this.update(cx, |this, cx| {
                    let action = match fetch_options {
                        FetchOptions::All | FetchOptions::Unshallow => RemoteAction::Fetch(None),
                        FetchOptions::Remote(remote) => RemoteAction::Fetch(Some(remote)),
                    };
                    match remote_message {
                        Ok(remote_message) => this.show_remote_output(action, remote_message, cx),
                        Err(e) => {
                            log::error!("Error while fetching {:?}", e);
                            this.show_error_toast(action.name(), e, cx)
                        }
                    }

                    anyhow::Ok(())
                })
                .ok();
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    }

    pub(crate) fn git_clone(&mut self, repo: String, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();

        crate::clone::clone_and_open(
            repo.into(),
            workspace,
            window,
            cx,
            Arc::new(|_workspace: &mut workspace::Workspace, _window, _cx| {}),
        );
    }

    pub(crate) fn git_init(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let worktrees = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .filter(|worktree| !worktree.read(cx).is_single_file())
            .collect::<Vec<_>>();

        let worktree = if let [worktree] = worktrees.as_slice() {
            Task::ready(Some(worktree.clone()))
        } else if worktrees.is_empty() {
            let result = window.prompt(
                PromptLevel::Warning,
                "Unable to initialize a git repository",
                Some("Open a directory first"),
                &["OK"],
                cx,
            );
            cx.background_executor()
                .spawn(async move {
                    result.await.ok();
                })
                .detach();
            return;
        } else {
            let worktree_directories = worktrees
                .iter()
                .map(|worktree| worktree.read(cx).abs_path())
                .map(|worktree_abs_path| {
                    if let Ok(path) = worktree_abs_path.strip_prefix(util::paths::home_dir()) {
                        Path::new("~")
                            .join(path)
                            .to_string_lossy()
                            .to_string()
                            .into()
                    } else {
                        worktree_abs_path.to_string_lossy().into_owned().into()
                    }
                })
                .collect_vec();
            let prompt = picker_prompt::prompt(
                "Where would you like to initialize this git repository?",
                worktree_directories,
                self.workspace.clone(),
                window,
                cx,
            );

            cx.spawn(async move |_, _| prompt.await.map(|ix| worktrees[ix].clone()))
        };

        cx.spawn_in(window, async move |this, cx| {
            let worktree = match worktree.await {
                Some(worktree) => worktree,
                None => {
                    return;
                }
            };

            let Ok(result) = this.update(cx, |this, cx| {
                let fallback_branch_name = GitPanelSettings::get_global(cx)
                    .fallback_branch_name
                    .clone();
                this.project.read(cx).git_init(
                    worktree.read(cx).abs_path(),
                    fallback_branch_name,
                    cx,
                )
            }) else {
                return;
            };

            let result = result.await;

            this.update_in(cx, |this, _, cx| match result {
                Ok(()) => {}
                Err(e) => this.show_error_toast("init", e, cx),
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn pull(&mut self, rebase: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_push_and_pull(cx) {
            return;
        }
        let Some(repo) = self.active_repository.clone() else {
            return;
        };
        let Some(branch) = repo.read(cx).branch.clone() else {
            return;
        };
        if !self.start_remote_operation(RemoteOperationKind::Pull, cx) {
            return;
        }

        telemetry::event!("Git Pulled");
        let remote = self.get_remote(false, false, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let _clear_pending_remote_operation = cx.on_drop(&this, |this, cx| {
                this.clear_remote_operation(cx);
            });

            let remote = match remote.await {
                Ok(Some(remote)) => remote,
                Ok(None) => {
                    return Ok(());
                }
                Err(e) => {
                    log::error!("Failed to get current remote: {}", e);
                    this.update(cx, |this, cx| this.show_error_toast("pull", e, cx))
                        .ok();
                    return Ok(());
                }
            };

            let askpass = this.update_in(cx, |this, window, cx| {
                this.askpass_delegate(format!("git pull {}", remote.name), window, cx)
            })?;

            let branch_name = branch
                .upstream
                .is_none()
                .then(|| branch.name().to_owned().into());

            let pull = repo.update(cx, |repo, cx| {
                repo.pull(branch_name, remote.name.clone(), rebase, askpass, cx)
            });

            let remote_message = pull.await?;

            let action = RemoteAction::Pull(remote);
            this.update(cx, |this, cx| match remote_message {
                Ok(remote_message) => this.show_remote_output(action, remote_message, cx),
                Err(e) => {
                    log::error!("Error while pulling {:?}", e);
                    this.show_error_toast(action.name(), e, cx)
                }
            })
            .ok();

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub(crate) fn push(
        &mut self,
        force_push: bool,
        select_remote: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_push_and_pull(cx) {
            return;
        }
        let Some(repo) = self.active_repository.clone() else {
            return;
        };
        let Some(branch) = repo.read(cx).branch.clone() else {
            return;
        };
        if !self.start_remote_operation(RemoteOperationKind::Push, cx) {
            return;
        }

        telemetry::event!("Git Pushed");

        let options = if force_push {
            Some(PushOptions::Force)
        } else {
            match branch.upstream {
                Some(Upstream {
                    tracking: UpstreamTracking::Gone,
                    ..
                })
                | None => Some(PushOptions::SetUpstream),
                _ => None,
            }
        };
        let remote = self.get_remote(select_remote, true, window, cx);

        cx.spawn_in(window, async move |this, cx| {
            let _clear_pending_remote_operation = cx.on_drop(&this, |this, cx| {
                this.clear_remote_operation(cx);
            });

            let remote = match remote.await {
                Ok(Some(remote)) => remote,
                Ok(None) => {
                    this.update(cx, |this, cx| {
                        this.show_error_toast(
                            "push",
                            anyhow::anyhow!("No remote available to push to. Add a remote to be able to publish changes."),
                            cx,
                        )
                    })
                    .ok();
                    return Ok(());
                }
                Err(e) => {
                    log::error!("Failed to get current remote: {}", e);
                    this.update(cx, |this, cx| this.show_error_toast("push", e, cx))
                        .ok();
                    return Ok(());
                }
            };

            let askpass_delegate = this.update_in(cx, |this, window, cx| {
                this.askpass_delegate(format!("git push {}", remote.name), window, cx)
            })?;

            let push = repo.update(cx, |repo, cx| {
                repo.push(
                    branch.name().to_owned().into(),
                    branch
                        .upstream
                        .as_ref()
                        .filter(|u| matches!(u.tracking, UpstreamTracking::Tracked(_)))
                        .and_then(|u| u.branch_name())
                        .unwrap_or_else(|| branch.name())
                        .to_owned()
                        .into(),
                    remote.name.clone(),
                    options,
                    askpass_delegate,
                    cx,
                )
            });

            let remote_output = push.await?;

            let action = RemoteAction::Push(branch.name().to_owned().into(), remote);
            this.update(cx, |this, cx| match remote_output {
                Ok(remote_message) => this.show_remote_output(action, remote_message, cx),
                Err(e) => {
                    log::error!("Error while pushing {:?}", e);
                    this.show_error_toast(action.name(), e, cx)
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// Updates git's configuration, adding the directory of the current
    /// worktree to the `safe.directory` config, ensuring that, even if the user
    /// that's running the application is not the owner of `.git/`, it can still
    /// read the repository's contents.
    fn add_safe_directory(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_repository) = &self.active_repository else {
            return;
        };

        let path = active_repository.update(cx, |repository, _cx| {
            repository.snapshot().work_directory_abs_path
        });

        let git_config = match path.to_str() {
            Some(path_str) => {
                let path_arg = String::from(path_str);
                let args = vec![
                    String::from("--global"),
                    String::from("--add"),
                    String::from("safe.directory"),
                    path_arg,
                ];
                self.project.read(cx).git_config(path, args, cx)
            }
            None => Task::ready(Err(anyhow::anyhow!("{path:?} is not a valid UTF-8 path"))),
        };
        cx.spawn(async move |git_panel, cx| match git_config.await {
            Ok(_) => cx.update(GitStore::rescan_after_global_config_write),
            Err(error) => {
                log::error!("Error while adding a safe directory: {error:?}");
                git_panel
                    .update(cx, |git_panel, cx| {
                        git_panel.show_error_toast("config", error, cx)
                    })
                    .ok();
            }
        })
        .detach();
    }

    pub fn create_pull_request(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.create_pull_request_url(cx) {
            Ok(url) => cx.open_url(url.as_str()),
            Err(err) => {
                log::error!("Error while creating pull request {:?}", err);
                cx.defer_in(window, |panel, _window, cx| {
                    panel.show_error_toast("create pull request", err, cx);
                });
            }
        }
    }

    /// Builds the URL for creating a pull request for the current branch using
    /// the repository's git hosting provider. Used both by the
    /// `CreatePullRequest` action and the post-push toast.
    fn create_pull_request_url(&self, cx: &App) -> anyhow::Result<Url> {
        let repository = self
            .active_repository
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No active repository"))?
            .read(cx);
        let branch = repository
            .branch
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No active branch"))?;
        let source_branch = branch
            .upstream
            .as_ref()
            .filter(|upstream| matches!(upstream.tracking, UpstreamTracking::Tracked(_)))
            .and_then(|upstream| upstream.branch_name())
            .ok_or_else(|| anyhow::anyhow!("No remote configured for repository"))?;

        let remote_url = branch
            .upstream
            .as_ref()
            .and_then(|upstream| match upstream.remote_name() {
                Some("upstream") => repository.remote_upstream_url.as_deref(),
                Some(_) => repository.remote_origin_url.as_deref(),
                None => None,
            })
            .or(repository.remote_origin_url.as_deref())
            .or(repository.remote_upstream_url.as_deref())
            .ok_or_else(|| anyhow::anyhow!("No remote configured for repository"))?;

        let provider_registry = GitHostingProviderRegistry::global(cx);
        let Some((provider, parsed_remote)) =
            git::parse_git_remote_url(provider_registry, remote_url)
        else {
            return Err(anyhow::anyhow!("Unsupported remote URL: {remote_url}"));
        };

        let url = provider
            .build_create_pull_request_url(&parsed_remote, source_branch)
            .ok_or_else(|| anyhow::anyhow!("Unable to construct pull request URL"))?;

        Ok(url)
    }

    fn askpass_delegate(
        &self,
        operation: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AskPassDelegate {
        let workspace = self.workspace.clone();
        let operation = operation.into();
        let window = window.window_handle();
        AskPassDelegate::new_with_cancellation(
            &mut cx.to_async(),
            move |prompt, tx, cancellation, cx| {
                window
                    .update(cx, |_, window, cx| {
                        workspace.update(cx, |workspace, cx| {
                            workspace.toggle_modal(window, cx, |window, cx| {
                                AskPassModal::new(
                                    operation.clone(),
                                    prompt.into(),
                                    tx,
                                    cancellation,
                                    window,
                                    cx,
                                )
                            });
                        })
                    })
                    .ok();
            },
        )
    }

    fn can_push_and_pull(&self, cx: &App) -> bool {
        !self.project.read(cx).is_via_collab()
    }

    fn start_remote_operation(
        &mut self,
        kind: RemoteOperationKind,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_remote_operation.is_some() {
            return false;
        }

        self.pending_remote_operation = Some(kind);
        cx.notify();
        true
    }

    fn clear_remote_operation(&mut self, cx: &mut Context<Self>) {
        self.pending_remote_operation.take();
        cx.notify();
    }

    fn get_remote(
        &mut self,
        always_select: bool,
        is_push: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl Future<Output = anyhow::Result<Option<Remote>>> + use<> {
        let repo = self.active_repository.clone();
        let workspace = self.workspace.clone();
        let mut cx = window.to_async(cx);

        async move {
            let repo = repo.context("No active repository")?;
            let current_remotes: Vec<Remote> = repo
                .update(&mut cx, |repo, _| {
                    let current_branch = if always_select {
                        None
                    } else {
                        let current_branch = repo.branch.as_ref().context("No active branch")?;
                        Some(current_branch.name().to_string())
                    };
                    anyhow::Ok(repo.get_remotes(current_branch, is_push))
                })?
                .await??;

            let current_remotes: Vec<_> = current_remotes
                .into_iter()
                .map(|remotes| remotes.name)
                .collect();
            let selection = cx
                .update(|window, cx| {
                    picker_prompt::prompt(
                        "Pick which remote to push to",
                        current_remotes.clone(),
                        workspace,
                        window,
                        cx,
                    )
                })?
                .await;

            Ok(selection.map(|selection| Remote {
                name: current_remotes[selection].clone(),
            }))
        }
    }

    pub fn load_local_committer(&mut self, cx: &Context<Self>) {
        if self.local_committer_task.is_none() {
            self.local_committer_task = Some(cx.spawn(async move |this, cx| {
                let committer = get_git_committer(cx).await;
                this.update(cx, |this, cx| {
                    this.local_committer = Some(committer);
                    cx.notify()
                })
                .ok();
            }));
        }
    }

    #[cfg(not(feature = "call"))]
    fn potential_co_authors(&self, _cx: &App) -> Vec<(String, String)> {
        Vec::new()
    }

    #[cfg(feature = "call")]
    fn potential_co_authors(&self, cx: &App) -> Vec<(String, String)> {
        let mut new_co_authors = Vec::new();
        let project = self.project.read(cx);

        let Some(room) =
            call::ActiveCall::try_global(cx).and_then(|call| call.read(cx).room().cloned())
        else {
            return Vec::default();
        };

        let room = room.read(cx);

        for (peer_id, collaborator) in project.collaborators() {
            if collaborator.is_host {
                continue;
            }

            let Some(participant) = room.remote_participant_for_peer_id(*peer_id) else {
                continue;
            };
            if !participant.can_write() {
                continue;
            }
            if let Some(email) = &collaborator.committer_email {
                let name = collaborator
                    .committer_name
                    .clone()
                    .or_else(|| participant.user.name.clone())
                    .unwrap_or_else(|| participant.user.username.to_string());
                new_co_authors.push((name, email.clone()))
            }
        }
        if !project.is_local()
            && !project.is_read_only(cx)
            && let Some(local_committer) = self.local_committer(room, cx)
        {
            new_co_authors.push(local_committer);
        }
        new_co_authors
    }

    #[cfg(feature = "call")]
    fn local_committer(&self, room: &call::Room, cx: &App) -> Option<(String, String)> {
        let user = room.local_participant_user(cx)?;
        let committer = self.local_committer.as_ref()?;
        let email = committer.email.clone()?;
        let name = committer
            .name
            .clone()
            .or_else(|| user.name.clone())
            .unwrap_or_else(|| user.username.to_string());
        Some((name, email))
    }

    fn toggle_fill_co_authors(
        &mut self,
        _: &ToggleFillCoAuthors,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_coauthors = !self.add_coauthors;
        cx.notify();
    }

    fn set_sort_by_path(&mut self, _: &SetSortByPath, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            let workspace = workspace.read(cx);
            let fs = workspace.app_state().fs.clone();
            cx.update_global::<SettingsStore, _>(|store, _cx| {
                store.update_settings_file(fs, move |settings, _cx| {
                    settings.git_panel.get_or_insert_default().sort_by = Some(GitPanelSortBy::Path);
                });
            });
        }
    }

    fn set_sort_by_name(&mut self, _: &SetSortByName, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            let workspace = workspace.read(cx);
            let fs = workspace.app_state().fs.clone();
            cx.update_global::<SettingsStore, _>(|store, _cx| {
                store.update_settings_file(fs, move |settings, _cx| {
                    settings.git_panel.get_or_insert_default().sort_by = Some(GitPanelSortBy::Name);
                });
            });
        }
    }

    fn set_group_by_none(&mut self, _: &SetGroupByNone, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            let workspace = workspace.read(cx);
            let fs = workspace.app_state().fs.clone();
            cx.update_global::<SettingsStore, _>(|store, _cx| {
                store.update_settings_file(fs, move |settings, _cx| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::None);
                });
            });
        }
    }

    fn set_group_by_status(
        &mut self,
        _: &SetGroupByStatus,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade() {
            let workspace = workspace.read(cx);
            let fs = workspace.app_state().fs.clone();
            cx.update_global::<SettingsStore, _>(|store, _cx| {
                store.update_settings_file(fs, move |settings, _cx| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Status);
                });
            });
        }
    }

    fn view_staged_changes(
        &mut self,
        _: &ViewStagedChanges,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = if self.effective_status_entries().len() > 1 {
            None
        } else {
            self.get_selected_entry()
                .and_then(GitListEntry::status_entry)
                .cloned()
        };
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                StagedDiff::deploy_at(workspace, entry, window, cx);
            });
        }
    }

    fn view_unstaged_changes(
        &mut self,
        _: &ViewUnstagedChanges,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = if self.effective_status_entries().len() > 1 {
            None
        } else {
            self.get_selected_entry()
                .and_then(GitListEntry::status_entry)
                .cloned()
        };
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                UnstagedDiff::deploy_at(workspace, entry, window, cx);
            });
        }
    }

    fn set_group_by_staging(
        &mut self,
        _: &SetGroupByStaging,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade() {
            let workspace = workspace.read(cx);
            let fs = workspace.app_state().fs.clone();
            cx.update_global::<SettingsStore, _>(|store, _cx| {
                store.update_settings_file(fs, move |settings, _cx| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                });
            });
        }
    }

    fn toggle_tree_view(&mut self, _: &ToggleTreeView, _: &mut Window, cx: &mut Context<Self>) {
        let current_setting = GitPanelSettings::get_global(cx).tree_view;
        if let Some(workspace) = self.workspace.upgrade() {
            let workspace = workspace.read(cx);
            let fs = workspace.app_state().fs.clone();
            cx.update_global::<SettingsStore, _>(|store, _cx| {
                store.update_settings_file(fs, move |settings, _cx| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(!current_setting);
                });
            })
        }
    }

    pub(crate) fn increase_font_size(
        &mut self,
        action: &IncreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_font_size_action(action.persist, px(1.0), cx);
    }

    pub(crate) fn decrease_font_size(
        &mut self,
        action: &DecreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_font_size_action(action.persist, px(-1.0), cx);
    }

    fn handle_font_size_action(&mut self, persist: bool, delta: Pixels, cx: &mut Context<Self>) {
        if persist {
            update_settings_file(self.fs.clone(), cx, move |settings, cx| {
                let git_commit_buffer_font_size =
                    ThemeSettings::get_global(cx).git_commit_buffer_font_size(cx) + delta;

                let _ = settings.theme.git_commit_buffer_font_size.insert(
                    f32::from(theme_settings::clamp_font_size(git_commit_buffer_font_size)).into(),
                );
            });
        } else {
            theme_settings::adjust_git_commit_buffer_font_size(cx, |size| size + delta);
        }
    }

    pub(crate) fn reset_font_size(
        &mut self,
        action: &ResetBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.persist {
            update_settings_file(self.fs.clone(), cx, move |settings, _| {
                settings.theme.git_commit_buffer_font_size = None;
            });
        } else {
            theme_settings::reset_git_commit_buffer_font_size(cx);
        }
    }

    fn toggle_directory(&mut self, key: &TreeKey, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(state) = self.view_mode.tree_state_mut() {
            let expanded = state.expanded_dirs.entry(key.clone()).or_insert(true);
            *expanded = !*expanded;
            self.tree_expanded_dirs = state.expanded_dirs.clone();
            self.update_visible_entries(window, cx);
        } else {
            util::debug_panic!("Attempted to toggle directory in flat Git Panel state");
        }
    }

    fn fill_co_authors(&mut self, message: &mut String, cx: &mut Context<Self>) {
        const CO_AUTHOR_PREFIX: &str = "Co-authored-by: ";

        let existing_text = message.to_ascii_lowercase();
        let lowercase_co_author_prefix = CO_AUTHOR_PREFIX.to_lowercase();
        let mut ends_with_co_authors = false;
        let existing_co_authors = existing_text
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.starts_with(&lowercase_co_author_prefix) {
                    ends_with_co_authors = true;
                    Some(line)
                } else {
                    ends_with_co_authors = false;
                    None
                }
            })
            .collect::<HashSet<_>>();

        let new_co_authors = self
            .potential_co_authors(cx)
            .into_iter()
            .filter(|(_, email)| {
                !existing_co_authors
                    .iter()
                    .any(|existing| existing.contains(email.as_str()))
            })
            .collect::<Vec<_>>();

        if new_co_authors.is_empty() {
            return;
        }

        if !ends_with_co_authors {
            message.push('\n');
        }
        for (name, email) in new_co_authors {
            message.push('\n');
            message.push_str(CO_AUTHOR_PREFIX);
            message.push_str(&name);
            message.push_str(" <");
            message.push_str(&email);
            message.push('>');
        }
        message.push('\n');
    }

    fn schedule_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let new_active_repository = self.project.read(cx).active_repository(cx);
        let active_repository_changed = self.active_repository.as_ref().map(Entity::entity_id)
            != new_active_repository.as_ref().map(Entity::entity_id);
        if active_repository_changed {
            self.cancel_editor_history(cx);
            self.clear_marks();
            self.set_skip_hooks_enabled(false, cx);
            if self.amend_pending {
                // Leaving a repository with a pending amend: undo it so the amend
                // state doesn't carry over to the newly active repository. The
                // commit editor still holds the previous repository's buffer here
                // (`reopen_commit_buffer` swaps it asynchronously below), so this
                // restores the pre-amend draft into that repository's buffer.
                self.set_amend_pending(false, cx);
            }
            self.reset_git_access();
            self._repo_subscriptions.clear();
            if self.active_tab == GitPanelTab::History {
                self.set_commit_history(CommitHistory::Loading, cx);
            }
        }
        self.active_repository = new_active_repository;
        self.sync_commit_history_settings(cx);
        if active_repository_changed {
            self.update_active_history_sha(cx);
            self.reset_branch_state(window, cx);
        }
        self.reopen_commit_buffer(window, cx);
        self.preload_commit_history(cx);
        if self.active_tab == GitPanelTab::History {
            self.load_commit_history(cx);
        }
        self.schedule_visible_entries_update(window, cx);
    }

    fn schedule_visible_entries_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = cx.entity().downgrade();
        self.update_visible_entries_task = cx.spawn_in(window, async move |_, cx| {
            cx.background_executor().timer(UPDATE_DEBOUNCE).await;
            if let Some(git_panel) = handle.upgrade() {
                git_panel
                    .update_in(cx, |git_panel, window, cx| {
                        git_panel.update_visible_entries(window, cx);
                    })
                    .ok();
            }
        });
    }

    fn reopen_commit_buffer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_repo) = self.active_repository.as_ref() else {
            self.reopen_commit_buffer_task = Task::ready(());
            return;
        };
        let active_repository_abs_path = active_repo
            .read(cx)
            .work_directory_abs_path
            .to_string_lossy()
            .into_owned();
        let load_buffer = active_repo.update(cx, |active_repo, cx| {
            let project = self.project.read(cx);
            active_repo.open_commit_buffer(
                Some(project.languages().clone()),
                project.buffer_store().clone(),
                cx,
            )
        });
        let load_template = self.load_commit_template(cx);

        self.reopen_commit_buffer_task = cx.spawn_in(window, async move |git_panel, cx| {
            let result = async {
                // Set up the buffer before awaiting the commit template as the
                // request may never resolve (for example, a collab host that
                // doesn't know about `LoadCommitTemplate`) and must not block the
                // commit editor from attaching to the shared buffer.
                let Some(buffer) = load_buffer.await? else {
                    return Ok(());
                };
                git_panel.update_in(cx, |git_panel, window, cx| {
                    if git_panel
                        .commit_editor
                        .read(cx)
                        .buffer()
                        .read(cx)
                        .as_singleton()
                        .as_ref()
                        != Some(&buffer)
                    {
                        git_panel.commit_editor = cx.new(|cx| {
                            commit_message_editor(
                                buffer.clone(),
                                git_panel.suggest_commit_message(cx).map(SharedString::from),
                                git_panel.project.clone(),
                                true,
                                window,
                                cx,
                            )
                        });
                    }

                    // Create subscription such that, any edit on the commit
                    // editor's buffer will be serialized and saved to the database
                    // in order to be able to restore it in case there's a
                    // disconnect.
                    git_panel._commit_message_buffer_subscription =
                        Some(cx.subscribe(&buffer, |git_panel, buffer, event, cx| {
                            if matches!(event, BufferEvent::Edited { .. }) {
                                git_panel.editor_history_buffer_edited(&buffer, cx);
                                git_panel.serialize(cx);
                            }
                        }));
                })?;

                // Check whether there's a pending commit message for this
                // repository and, if that's the case, update the buffer's
                // text.
                git_panel.update(cx, |git_panel, cx| {
                    if let Some(restored_commit_message) = git_panel
                        .pending_commit_message_restores
                        .remove(&active_repository_abs_path)
                    {
                        git_panel.amend_pending = restored_commit_message.amend_pending;
                        git_panel.original_commit_message =
                            restored_commit_message.original_message;
                        cx.notify();

                        if let Some(message) = restored_commit_message.message
                            && buffer.read(cx).text().trim().is_empty()
                        {
                            buffer.update(cx, |buffer, cx| {
                                buffer.set_text(message, cx);
                            });
                        }
                    }
                })?;

                // Only apply the template if it's non-empty and the buffer has no
                // content, so we never override a commit message that was already
                // in progress.
                let commit_template = load_template.await?;
                git_panel.update(cx, |git_panel, cx| {
                    git_panel.commit_template = commit_template;

                    if let Some(commit_template) = git_panel.commit_template.as_ref()
                        && !commit_template.template.is_empty()
                        && buffer.read(cx).text().trim().is_empty()
                    {
                        buffer.update(cx, |buffer, cx| {
                            buffer.set_text(commit_template.template.clone(), cx);
                        });
                    }
                })?;

                anyhow::Ok(())
            }
            .await;

            result.log_err();
        });
    }

    fn reset_git_access(&mut self) {
        self.git_access = None;
        self.git_access_task = None;
    }

    fn update_visible_entries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path_style = self.project.read(cx).path_style(cx);
        let selected_change = self.selected_entry.and_then(|index| {
            let entry = self.entries.get(index)?.status_entry()?;
            Some((entry.repo_path.clone(), self.section_for_entry_index(index)))
        });
        let bulk_staging = self.bulk_staging.take();
        let last_staged_path_prev_index = bulk_staging
            .as_ref()
            .and_then(|op| self.entry_by_path(&op.anchor));

        let active_repository = self.project.read(cx).active_repository(cx);
        if active_repository != self.active_repository {
            self.cancel_editor_history(cx);
            self.active_repository = active_repository;
            self.sync_commit_history_settings(cx);
            self.reset_git_access();
            self.git_access = None;
            self.clear_marks();
            self.reset_branch_state(window, cx);
        }
        self.sync_branch_list(window, cx);
        self.entries.clear();
        self.change_entries.clear();
        self.change_entry_indices.clear();
        self.projected_entries_by_path.clear();
        self.single_staged_entry.take();
        self.single_tracked_entry.take();
        self.conflicted_count = 0;
        self.conflicted_staged_count = 0;
        self.changes_count = 0;
        self.diff_stat_total = DiffStat::default();
        self.new_count = 0;
        self.tracked_count = 0;
        self.new_staged_count = 0;
        self.tracked_staged_count = 0;
        self.entry_count = 0;
        self.section_file_counts.clear();
        self.max_width_item_index = None;

        let settings = GitPanelSettings::get_global(cx);
        let sort_by = settings.sort_by;
        let group_by = settings.group_by;
        let group_by_file_status = group_by == GitPanelGroupBy::Status;
        let group_by_staging_state = group_by == GitPanelGroupBy::Staging;
        let is_tree_view = matches!(self.view_mode, GitPanelViewMode::Tree(_));

        if let Some(active_repo) = self.active_repository.as_ref() {
            if self.git_access_task.is_none() {
                let access = active_repo.read(cx).access(cx);

                self.git_access_task = Some(cx.spawn_in(window, async move |git_panel, cx| {
                    let access = access.await.map_err(|error| {
                        SharedString::from(format!("{error:#}").trim().to_owned())
                    });
                    git_panel
                        .update(cx, |git_panel, cx| {
                            git_panel.git_access = Some(access);
                            cx.notify();
                        })
                        .ok();
                }));
            }
        }

        let mut changed_entries = Vec::new();
        let mut new_entries = Vec::new();
        let mut conflict_entries = Vec::new();
        let mut staged_entries = Vec::new();
        let mut unstaged_entries = Vec::new();
        let mut tracked_entries = Vec::new();
        let mut single_staged_entry = None;
        let mut staged_count = 0;
        let mut seen_directories = HashSet::default();
        let mut max_width_estimate = 0usize;
        let mut max_width_item_index = None;

        let Some(repo) = self.active_repository.as_ref() else {
            // Just clear entries if no repository is active.
            cx.notify();
            return;
        };

        let repo = repo.read(cx);

        self.stash_entries = repo.cached_stash();

        for status_entry in repo.cached_status() {
            self.changes_count += 1;
            let is_conflict = repo.had_conflict_on_last_merge_head_change(&status_entry.repo_path);
            let is_new = status_entry.status.is_created();
            let staging = status_entry.status.staging();

            let pending_ops = repo.pending_ops_for_path(&status_entry.repo_path);
            let finished_revert = |git_status| {
                pending_ops.as_ref().is_some_and(|pending| {
                    pending
                        .ops
                        .iter()
                        .any(|op| op.git_status == git_status && op.finished())
                })
            };
            // Hide discarded changes until the next status scan confirms them.
            let unstaged_reverted = finished_revert(pending_op::GitStatus::RevertedUnstaged);
            if finished_revert(pending_op::GitStatus::Reverted)
                || (unstaged_reverted && !staging.has_staged())
            {
                continue;
            }

            let entry = GitStatusEntry {
                repo_path: status_entry.repo_path.clone(),
                status: status_entry.status,
                staging,
                diff_stat: status_entry.diff_stat,
            };

            if !is_conflict && !is_new {
                tracked_entries.push(entry.clone());
            }

            if staging.has_staged() {
                staged_count += 1;
                single_staged_entry = Some(entry.clone());
            }

            if group_by_staging_state && is_conflict {
                conflict_entries.push(entry);
            } else if group_by_staging_state {
                if staging.has_staged() {
                    staged_entries.push(GitStatusEntry {
                        diff_stat: status_entry.staged_diff_stat,
                        ..entry.clone()
                    });
                }
                if staging.has_unstaged() && !unstaged_reverted {
                    unstaged_entries.push(GitStatusEntry {
                        diff_stat: status_entry.unstaged_diff_stat,
                        ..entry
                    });
                }
            } else if group_by_file_status && is_conflict {
                conflict_entries.push(entry);
            } else if group_by_file_status && is_new {
                new_entries.push(entry);
            } else {
                changed_entries.push(entry);
            }
        }

        if conflict_entries.is_empty() {
            if staged_count == 1
                && let Some(entry) = single_staged_entry.as_ref()
            {
                if let Some(ops) = repo.pending_ops_for_path(&entry.repo_path) {
                    if ops.staged() {
                        self.single_staged_entry = single_staged_entry;
                    }
                } else {
                    self.single_staged_entry = single_staged_entry;
                }
            } else if repo.pending_ops_summary().item_summary.staging_count == 1
                && let Some(ops) = repo.pending_ops().find(|ops| ops.staging())
            {
                self.single_staged_entry =
                    repo.status_for_path(&ops.repo_path)
                        .map(|status| GitStatusEntry {
                            repo_path: ops.repo_path.clone(),
                            status: status.status,
                            staging: StageStatus::Staged,
                            diff_stat: status.diff_stat,
                        });
            }
        }

        if tracked_entries.len() == 1 {
            self.single_tracked_entry = tracked_entries.pop();
        }

        let is_branch_mode = self.is_branch_mode();
        let mut branch_entries = self.branch_status_entries(cx);

        if !is_tree_view {
            let sort_entries = |entries: &mut Vec<GitStatusEntry>| match sort_by {
                GitPanelSortBy::Path => entries.sort_by(|a, b| a.repo_path.cmp(&b.repo_path)),
                GitPanelSortBy::Name => entries.sort_by(|a, b| {
                    a.repo_path
                        .file_name()
                        .cmp(&b.repo_path.file_name())
                        .then_with(|| a.repo_path.cmp(&b.repo_path))
                }),
            };

            sort_entries(&mut conflict_entries);
            sort_entries(&mut changed_entries);
            sort_entries(&mut new_entries);
            sort_entries(&mut staged_entries);
            sort_entries(&mut unstaged_entries);
            sort_entries(&mut branch_entries);
        }

        let mut push_entry =
            |this: &mut Self,
             entry: GitListEntry,
             section: Section,
             is_visible: bool,
             logical_indices: Option<&mut Vec<usize>>| {
                if let Some(estimate) =
                    this.width_estimate_for_list_entry(is_tree_view, &entry, path_style)
                {
                    if estimate > max_width_estimate {
                        max_width_estimate = estimate;
                        max_width_item_index = Some(this.entries.len());
                    }
                }

                if let Some(repo_path) = entry.status_entry().map(|status| status.repo_path.clone())
                {
                    this.projected_entries_by_path
                        .entry(repo_path)
                        .or_default()
                        .push(ProjectedChangeEntry {
                            section,
                            index: this.entries.len(),
                        });
                }

                if let (Some(indices), true) = (logical_indices, is_visible) {
                    indices.push(this.entries.len());
                }

                this.entries.push(entry);
            };

        let section_entries = if group_by_staging_state {
            vec![
                (Section::Conflict, std::mem::take(&mut conflict_entries)),
                (Section::Staged, std::mem::take(&mut staged_entries)),
                (Section::Unstaged, std::mem::take(&mut unstaged_entries)),
            ]
        } else {
            vec![
                (Section::Conflict, std::mem::take(&mut conflict_entries)),
                (Section::Tracked, std::mem::take(&mut changed_entries)),
                (Section::New, std::mem::take(&mut new_entries)),
            ]
        };
        // Picks each file's first row in section order, matching which row a
        // grouping that projects one file into several rows lists first.
        self.change_entries = section_entries
            .iter()
            .flat_map(|(_, entries)| entries)
            .unique_by(|entry| &entry.repo_path)
            .cloned()
            .collect();
        self.change_entry_indices = self
            .change_entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.repo_path.clone(), index))
            .collect();
        let section_entries = if is_branch_mode {
            vec![(Section::Branch, branch_entries)]
        } else {
            section_entries
        };
        let section_has_header = |section: Section| match section {
            Section::Branch => false,
            Section::Tracked => group_by != GitPanelGroupBy::None,
            Section::Conflict | Section::New | Section::Staged | Section::Unstaged => true,
        };

        // Keep Staged/Unstaged headers pinned even when empty (as long as there's
        // anything to show at all) so the layout stays stable while staging.
        let has_any_section_entries = section_entries
            .iter()
            .any(|(_, entries)| !entries.is_empty());
        self.section_file_counts.extend(
            section_entries
                .iter()
                .map(|(section, entries)| (*section, entries.len())),
        );
        let show_when_empty = |section: Section| {
            group_by_staging_state
                && has_any_section_entries
                && matches!(section, Section::Staged | Section::Unstaged)
        };

        match &mut self.view_mode {
            GitPanelViewMode::Tree(tree_state) => {
                tree_state.logical_indices.clear();
                tree_state.directory_descendants.clear();

                // This is just to get around the borrow checker
                // because push_entry mutably borrows self
                let mut tree_state = std::mem::take(tree_state);

                for (section, entries) in section_entries {
                    if entries.is_empty() && !show_when_empty(section) {
                        continue;
                    }

                    let has_header = section_has_header(section);
                    let section_is_collapsed =
                        has_header && self.collapsed_sections.contains(&section);

                    if has_header {
                        push_entry(
                            self,
                            GitListEntry::Header(GitHeaderEntry { header: section }),
                            section,
                            true,
                            Some(&mut tree_state.logical_indices),
                        );
                    }

                    if entries.is_empty() {
                        push_entry(
                            self,
                            GitListEntry::EmptySection(section),
                            section,
                            !section_is_collapsed,
                            Some(&mut tree_state.logical_indices),
                        );
                    }

                    for (entry, is_visible) in
                        tree_state.build_tree_entries(section, entries, &mut seen_directories)
                    {
                        push_entry(
                            self,
                            entry,
                            section,
                            is_visible && !section_is_collapsed,
                            Some(&mut tree_state.logical_indices),
                        );
                    }
                }

                tree_state
                    .expanded_dirs
                    .retain(|key, _| seen_directories.contains(key));
                self.tree_expanded_dirs = tree_state.expanded_dirs.clone();
                self.view_mode = GitPanelViewMode::Tree(tree_state);
            }
            GitPanelViewMode::Flat => {
                for (section, entries) in section_entries {
                    if entries.is_empty() && !show_when_empty(section) {
                        continue;
                    }

                    if section_has_header(section) {
                        push_entry(
                            self,
                            GitListEntry::Header(GitHeaderEntry { header: section }),
                            section,
                            true,
                            None,
                        );
                    }

                    if entries.is_empty() {
                        push_entry(
                            self,
                            GitListEntry::EmptySection(section),
                            section,
                            true,
                            None,
                        );
                    }

                    for entry in entries {
                        push_entry(self, GitListEntry::Status(entry), section, true, None);
                    }
                }
            }
        }

        self.max_width_item_index = max_width_item_index;

        self.update_counts(repo);

        let bulk_staging_anchor_new_index = bulk_staging
            .as_ref()
            .filter(|op| op.repo_id == repo.id)
            .and_then(|op| self.entry_by_path(&op.anchor));
        if !is_branch_mode
            && bulk_staging_anchor_new_index == last_staged_path_prev_index
            && let Some(index) = bulk_staging_anchor_new_index
            && let Some(entry) = self.entries.get(index)
            && let Some(entry) = entry.status_entry()
            && GitPanel::stage_status_for_entry(entry, &repo)
                .as_bool()
                .unwrap_or(false)
        {
            self.bulk_staging = bulk_staging;
        }

        match &self.view_mode {
            GitPanelViewMode::Tree(state) => {
                let directories = &state.directory_descendants;
                self.marked_directories
                    .retain(|key| directories.contains_key(key));
            }
            GitPanelViewMode::Flat => self.marked_directories.clear(),
        }
        if !self.marked_entries.is_empty() {
            let present_rows: HashSet<TreeKey> = (0..self.entries.len())
                .filter_map(|index| self.file_row_key(index))
                .collect();
            self.marked_entries.retain(|key| present_rows.contains(key));
        }
        // The rebuild may have reordered rows, invalidating the anchor index.
        self.mark_range_gesture = None;

        if let Some((path, section)) = selected_change {
            self.selected_entry = section
                .and_then(|section| self.entry_by_path_in_section(&path, section))
                .or_else(|| self.entry_by_path(&path));
        }
        self.select_first_entry_if_none(window, cx);
        self.select_last_entry_if_out_of_bounds(window, cx);

        let suggested_commit_message = self.suggest_commit_message(cx);
        let placeholder_text = suggested_commit_message.unwrap_or("Enter commit message".into());

        self.commit_editor.update(cx, |editor, cx| {
            editor.set_placeholder_text(&placeholder_text, window, cx)
        });

        cx.notify();
    }

    fn header_state(&self, header_type: Section) -> ToggleState {
        let (staged_count, count) = match header_type {
            Section::New => (self.new_staged_count, self.new_count),
            Section::Tracked => (self.tracked_staged_count, self.tracked_count),
            Section::Conflict => (self.conflicted_staged_count, self.conflicted_count),
            Section::Staged => (self.entry_count, self.entry_count),
            Section::Unstaged => (0, self.entry_count),
            Section::Branch => (0, 0),
        };
        if staged_count == 0 {
            ToggleState::Unselected
        } else if count == staged_count {
            ToggleState::Selected
        } else {
            ToggleState::Indeterminate
        }
    }

    fn section_for_entry_index(&self, ix: usize) -> Option<Section> {
        self.entries.get(..=ix)?.iter().rev().find_map(|entry| {
            if let GitListEntry::Header(header) = entry {
                Some(header.header)
            } else {
                None
            }
        })
    }

    fn visible_flat_entry_indices(&self) -> Vec<usize> {
        let mut section = None;
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                if let GitListEntry::Header(header) = entry {
                    section = Some(header.header);
                    return Some(index);
                }

                if section.is_some_and(|section| self.collapsed_sections.contains(&section)) {
                    None
                } else {
                    Some(index)
                }
            })
            .collect()
    }

    fn toggle_section_collapsed(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.collapsed_sections.remove(&section) {
            self.collapsed_sections.insert(section);
        }
        self.update_visible_entries(window, cx);
    }

    fn stage_intent_for_entry_index(&self, ix: usize) -> StageIntent {
        self.section_for_entry_index(ix)
            .map_or(StageIntent::Toggle, StageIntent::for_section)
    }

    // A conflict that has been marked resolved (fully staged) is locked
    // against toggling: unstaging would rebuild the index entry from HEAD,
    // silently discarding the unmerged (base/ours/theirs) stages — a
    // round-trip git can't actually perform. The explicit git::UnstageFile
    // action remains as an escape hatch.
    fn is_resolved_conflict(&self, ix: usize, cx: &App) -> bool {
        if self.section_for_entry_index(ix) != Some(Section::Conflict) {
            return false;
        }
        let Some(entry) = self.entries.get(ix) else {
            return false;
        };
        let Some(repo) = self.active_repository.as_ref() else {
            return false;
        };
        let repo = repo.read(cx);
        match entry {
            GitListEntry::Directory(directory) => {
                self.stage_status_for_directory(directory, repo) == StageStatus::Staged
            }
            entry => entry.status_entry().is_some_and(|status_entry| {
                GitPanel::stage_status_for_entry(status_entry, repo) == StageStatus::Staged
            }),
        }
    }

    fn diff_target_for_section(section: Option<Section>) -> DiffTarget {
        match section {
            Some(Section::Staged) => DiffTarget::Staged,
            Some(Section::Unstaged) => DiffTarget::Unstaged,
            _ => DiffTarget::Uncommitted,
        }
    }

    fn diff_base_for_section(section: Option<Section>) -> DiffBase {
        match section {
            Some(Section::Staged) => DiffBase::Staged,
            Some(Section::Unstaged) => DiffBase::Index,
            _ => DiffBase::Head,
        }
    }

    fn update_counts(&mut self, repo: &Repository) {
        self.show_placeholders = false;
        self.conflicted_count = 0;
        self.conflicted_staged_count = 0;
        self.new_count = 0;
        self.tracked_count = 0;
        self.new_staged_count = 0;
        self.tracked_staged_count = 0;
        self.entry_count = 0;
        self.diff_stat_total = DiffStat::default();

        let change_entries = self.change_entries.iter().cloned().collect::<Vec<_>>();
        for status_entry in change_entries {
            self.entry_count += 1;
            if let Some(diff_stat) = status_entry.diff_stat {
                self.diff_stat_total.added =
                    self.diff_stat_total.added.saturating_add(diff_stat.added);
                self.diff_stat_total.deleted = self
                    .diff_stat_total
                    .deleted
                    .saturating_add(diff_stat.deleted);
            }

            let stage_status = GitPanel::stage_status_for_entry(&status_entry, repo);

            if repo.had_conflict_on_last_merge_head_change(&status_entry.repo_path) {
                self.conflicted_count += 1;
                if stage_status.has_staged() {
                    self.conflicted_staged_count += 1;
                }
            } else if status_entry.status.is_created() {
                self.new_count += 1;
                if stage_status.has_staged() {
                    self.new_staged_count += 1;
                }
            } else {
                self.tracked_count += 1;
                if stage_status.has_staged() {
                    self.tracked_staged_count += 1;
                }
            }
        }
    }

    pub(crate) fn has_staged_changes(&self) -> bool {
        self.tracked_staged_count > 0
            || self.new_staged_count > 0
            || self.conflicted_staged_count > 0
    }

    pub(crate) fn has_unstaged_changes(&self) -> bool {
        self.change_entries
            .iter()
            .any(|entry| entry.staging.has_unstaged())
    }

    fn primary_changes_action_stages(&self) -> bool {
        self.entry_count == 0 || self.has_unstaged_changes()
    }

    fn has_tracked_changes(&self) -> bool {
        self.tracked_count > 0
    }

    fn has_staged_tracked_changes(&self) -> bool {
        Self::contains_staged_tracked_entry(self.change_entries.iter())
    }

    pub fn has_unstaged_conflicts(&self) -> bool {
        self.change_entries
            .iter()
            .any(|entry| entry.status.is_conflicted() && entry.staging.has_unstaged())
    }

    fn show_error_toast(&self, action: impl Into<SharedString>, e: anyhow::Error, cx: &mut App) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        show_error_toast(workspace, action, e, cx)
    }

    fn show_git_job_queue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.active_repository.as_ref() else {
            let workspace = self.workspace.clone();
            cx.defer(move |cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        struct GitJobQueueToast;
                        workspace.show_toast(
                            workspace::Toast::new(
                                NotificationId::unique::<GitJobQueueToast>(),
                                "No active repository",
                            )
                            .autohide(),
                            cx,
                        );
                    });
                }
            });
            return;
        };

        let repo_path = repo.read(cx).work_directory_abs_path.display().to_string();
        let queue_value = repo.read(cx).job_debug_queue().to_debug_value();
        let title = format!("Git Job Queue: {repo_path}");

        let json_language = self.project.read(cx).languages().language_for_name("JSON");
        let project = self.project.clone();
        let workspace = self.workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let json_language = json_language.await.ok();

                // Best-effort: gather runtime diagnostics off the main thread.
                // Any failure inside `gather` is logged and produces an empty
                // section; this `.await` itself cannot meaningfully fail and
                // must never prevent us from showing the queue dump.
                let diagnostics = cx
                    .background_spawn(crate::git_runtime_diagnostics::gather())
                    .await;

                let mut combined = queue_value;
                if let serde_json::Value::Object(ref mut map) = combined
                    && let serde_json::Value::Object(diag_map) = diagnostics
                    && !diag_map.is_empty()
                {
                    map.insert(
                        "runtime_diagnostics".into(),
                        serde_json::Value::Object(diag_map),
                    );
                }

                let text = serde_json::to_string_pretty(&combined).unwrap_or_default();

                let buffer = project
                    .update(cx, |project, cx| {
                        project.create_buffer(json_language, false, cx)
                    })
                    .await?;

                buffer.update(cx, |buffer, cx| {
                    buffer.set_text(text, cx);
                    buffer.set_capability(language::Capability::ReadWrite, cx);
                });

                workspace.update_in(cx, |workspace, window, cx| {
                    let buffer =
                        cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title.clone()));

                    workspace.add_item_to_active_pane(
                        Box::new(cx.new(|cx| {
                            let mut editor =
                                Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                            editor.set_breadcrumb_header(title);
                            editor.disable_mouse_wheel_zoom();
                            editor
                        })),
                        None,
                        true,
                        window,
                        cx,
                    );
                })?;

                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    }

    fn show_commit_message_error<E>(weak_this: &WeakEntity<Self>, err: &E, cx: &mut AsyncApp)
    where
        E: std::fmt::Debug + std::fmt::Display,
    {
        if let Ok(Some(workspace)) = weak_this.update(cx, |this, _cx| this.workspace.upgrade()) {
            workspace.update(cx, |workspace, cx| {
                workspace.show_error(format!("Failed to generate commit message: {err}"), cx);
            });
        }
    }

    fn show_remote_output(
        &mut self,
        action: RemoteAction,
        info: RemoteCommandOutput,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let is_push = matches!(action, RemoteAction::Push(_, _));
        let git_panel = cx.weak_entity();

        workspace.update(cx, |workspace, cx| {
            let SuccessMessage { message, style } = remote_output::format_output(&action, info);
            let workspace_weak = cx.weak_entity();
            let operation = action.name();

            let status_toast = StatusToast::new(message, cx, move |this, _cx| {
                use remote_output::SuccessStyle::*;
                let this = this.icon(
                    Icon::new(IconName::GitBranch)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                );
                match (style, is_push) {
                    (
                        CreatePullRequest {
                            label,
                            fallback_url,
                        },
                        _,
                    ) => this.action(label, move |_window, cx| {
                        // Prefer the URL built from the git hosting provider,
                        // matching the `CreatePullRequest` action, and only
                        // fall back to the link printed by the remote.
                        let url = git_panel
                            .read_with(cx, |panel, cx| panel.create_pull_request_url(cx))
                            .ok()
                            .and_then(|url| url.log_err());
                        cx.open_url(url.as_ref().map_or(fallback_url.as_str(), Url::as_str));
                    }),
                    (OpenPullRequest { label, url }, _) => {
                        this.action(label, move |_window, cx| cx.open_url(&url))
                    }
                    (Toast | ToastWithLog { .. }, true) => {
                        // If we were not able to parse a valid URL from the
                        // output of a push command, we'll simply dispatch the
                        // generic `CreatePullRequest` action when the toast
                        // button is pressed.
                        this.action("Create Pull Request", move |window, cx| {
                            window
                                .dispatch_action(Box::new(zed_actions::git::CreatePullRequest), cx);
                        })
                    }
                    (Toast, false) => this,
                    (ToastWithLog { output }, false) => {
                        this.action("View Log", move |window, cx| {
                            let output = output.clone();
                            let output =
                                format!("stdout:\n{}\nstderr:\n{}", output.stdout, output.stderr);
                            workspace_weak
                                .update(cx, move |workspace, cx| {
                                    open_output(operation, workspace, &output, window, cx)
                                })
                                .ok();
                        })
                    }
                }
                .dismiss_button(true)
            });
            workspace.toggle_status_toast(status_toast, cx)
        });
    }

    pub fn can_commit(&self) -> bool {
        (self.has_staged_changes() || self.has_tracked_changes()) && !self.has_unstaged_conflicts()
    }

    pub fn can_stage_all(&self) -> bool {
        self.has_unstaged_changes()
    }

    pub fn can_unstage_all(&self) -> bool {
        self.has_staged_changes()
    }

    /// Computes tree indentation depths for visible entries in the given range.
    /// Used by indent guides to render vertical connector lines in tree view.
    fn compute_visible_depths(&self, range: Range<usize>) -> SmallVec<[usize; 64]> {
        let GitPanelViewMode::Tree(state) = &self.view_mode else {
            return SmallVec::new();
        };

        range
            .map(|ix| {
                state
                    .logical_indices
                    .get(ix)
                    .and_then(|&entry_ix| self.entries.get(entry_ix))
                    .map_or(0, |entry| entry.depth())
            })
            .collect()
    }

    fn status_width_estimate(
        tree_view: bool,
        entry: &GitStatusEntry,
        path_style: PathStyle,
        depth: usize,
    ) -> usize {
        if tree_view {
            Self::item_width_estimate(0, entry.display_name(path_style).len(), depth)
        } else {
            Self::item_width_estimate(
                entry.parent_dir(path_style).map(|s| s.len()).unwrap_or(0),
                entry.display_name(path_style).len(),
                0,
            )
        }
    }

    fn width_estimate_for_list_entry(
        &self,
        tree_view: bool,
        entry: &GitListEntry,
        path_style: PathStyle,
    ) -> Option<usize> {
        match entry {
            GitListEntry::Status(status) => Some(Self::status_width_estimate(
                tree_view, status, path_style, 0,
            )),
            GitListEntry::TreeStatus(status) => Some(Self::status_width_estimate(
                tree_view,
                &status.entry,
                path_style,
                status.depth,
            )),
            GitListEntry::Directory(dir) => {
                Some(Self::item_width_estimate(0, dir.name.len(), dir.depth))
            }
            GitListEntry::Header(_) | GitListEntry::EmptySection(_) => None,
        }
    }

    fn item_width_estimate(path: usize, file_name: usize, depth: usize) -> usize {
        path + file_name + depth * 2
    }

    fn render_view_options_menu(&self, id: impl Into<ElementId>) -> impl IntoElement {
        let focus_handle = self.list_focus_handle.clone();
        // The branch list has a single section, so grouping doesn't apply.
        let show_group_by = !self.is_branch_mode();

        PopoverMenu::new(id.into())
            .trigger_with_tooltip(
                IconButton::new("view-options-menu-trigger", IconName::Filter)
                    .icon_size(IconSize::Small),
                Tooltip::text("View Options"),
            )
            .menu(move |window, cx| {
                Some(git_panel_view_options_menu(
                    focus_handle.clone(),
                    show_group_by,
                    window,
                    cx,
                ))
            })
            .anchor(Anchor::TopRight)
    }

    pub(crate) fn render_generate_commit_message_button(
        &self,
        model_selector_enabled: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !agent_settings::AgentSettings::get_global(cx).enabled(cx) {
            return None;
        }

        if self.generate_commit_message_task.is_some() {
            return Some(
                h_flex()
                    .gap_1()
                    .child(
                        IconButton::new("cancel-generate-commit-message", IconName::Stop)
                            .icon_color(Color::Error)
                            .icon_size(IconSize::Small)
                            .style(ButtonStyle::Tinted(TintColor::Error))
                            .tooltip(Tooltip::text("Cancel Commit Message Generation"))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.generate_commit_message_task.take();
                                cx.notify();
                            })),
                    )
                    .child(
                        Label::new("Generating Commit…")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element(),
            );
        }

        let model_registry = LanguageModelRegistry::read_global(cx);
        let has_commit_model_configuration_error = model_registry
            .configuration_error(model_registry.commit_message_model(cx), cx)
            .is_some();
        let can_commit = self.can_commit();

        let editor_focus_handle = self.commit_editor.focus_handle(cx);

        let button = IconButton::new("generate-commit-message", IconName::AiEdit)
            .shape(ui::IconButtonShape::Square)
            .icon_color(if has_commit_model_configuration_error {
                Color::Disabled
            } else {
                Color::Muted
            })
            .disabled(!can_commit || has_commit_model_configuration_error)
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.generate_commit_message(cx);
            }));

        let button = if can_commit && has_commit_model_configuration_error {
            button.hoverable_tooltip(move |_window, cx| {
                cx.new(|cx| GenerateCommitMessageConfigurationTooltip::new(cx))
                    .into()
            })
        } else {
            button.tooltip(move |_window, cx| {
                if !can_commit {
                    Tooltip::simple("No Changes to Commit", cx)
                } else {
                    Tooltip::for_action_in(
                        "Generate Commit Message",
                        &git::GenerateCommitMessage,
                        &editor_focus_handle,
                        cx,
                    )
                }
            })
        };

        if !model_selector_enabled {
            return Some(button.into_any_element());
        }

        Some(
            h_flex()
                .gap_0p5()
                .child(button)
                .child(Divider::vertical())
                .child(self.commit_message_model_selector.clone())
                .into_any_element(),
        )
    }

    pub(crate) fn render_co_authors(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let potential_co_authors = self.potential_co_authors(cx);

        let (tooltip_label, icon) = if self.add_coauthors {
            ("Remove co-authored-by", IconName::Person)
        } else {
            ("Add co-authored-by", IconName::UserCheck)
        };

        if potential_co_authors.is_empty() {
            None
        } else {
            Some(
                IconButton::new("co-authors", icon)
                    .shape(ui::IconButtonShape::Square)
                    .icon_color(Color::Disabled)
                    .selected_icon_color(Color::Selected)
                    .toggle_state(self.add_coauthors)
                    .tooltip(move |_, cx| {
                        let title = format!(
                            "{}:{}{}",
                            tooltip_label,
                            if potential_co_authors.len() == 1 {
                                ""
                            } else {
                                "\n"
                            },
                            potential_co_authors
                                .iter()
                                .map(|(name, email)| format!(" {} <{}>", name, email))
                                .join("\n")
                        );
                        Tooltip::simple(title, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.add_coauthors = !this.add_coauthors;
                        cx.notify();
                    }))
                    .into_any_element(),
            )
        }
    }

    fn render_git_commit_menu(
        &self,
        id: impl Into<ElementId>,
        disabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let menu_open = self.commit_menu_handle.is_deployed();

        PopoverMenu::new(id.into())
            .trigger(
                crate::render_split_button_chevron_trigger("commit-split-button-right", menu_open)
                    .disabled(disabled),
            )
            .with_handle(self.commit_menu_handle.clone())
            .menu({
                let git_panel = cx.weak_entity();
                let list_focus_handle = self.list_focus_handle.clone();
                let has_previous_commit = self.head_commit(cx).is_some();
                let amend = self.amend_pending();
                let signoff = self.signoff_enabled;
                let skip_hooks = self.skip_hooks_enabled;

                move |window, cx| {
                    Some(ContextMenu::build(window, cx, |context_menu, _, cx| {
                        context_menu
                            .parent_key_context(Self::list_key_context(GitPanelTab::Changes, cx))
                            // Resolve labels from the list context the menu dispatches in.
                            .context(list_focus_handle.clone())
                            .when(has_previous_commit, |this| {
                                this.toggleable_entry(
                                    "Amend",
                                    amend,
                                    IconPosition::Start,
                                    Some(Box::new(Amend)),
                                    {
                                        let git_panel = git_panel.clone();
                                        move |_, cx| {
                                            git_panel
                                                .update(cx, |git_panel, cx| {
                                                    git_panel.toggle_amend_pending(cx);
                                                })
                                                .ok();
                                        }
                                    },
                                )
                            })
                            .toggleable_entry(
                                "Signoff",
                                signoff,
                                IconPosition::Start,
                                Some(Box::new(Signoff)),
                                move |window, cx| window.dispatch_action(Box::new(Signoff), cx),
                            )
                            .item(
                                ContextMenuEntry::new("Skip Hooks")
                                    .toggleable(IconPosition::Start, skip_hooks)
                                    .action(Box::new(SkipHooks))
                                    .handler(move |window, cx| {
                                        window.dispatch_action(Box::new(SkipHooks), cx)
                                    })
                                    .documentation_aside(DocumentationSide::Left, |_| {
                                        Label::new("git commit --no-verify").into_any_element()
                                    }),
                            )
                    }))
                }
            })
            .anchor(Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.),
                y: px(2.),
            })
    }

    pub fn is_generating_commit_message(&self) -> bool {
        self.generate_commit_message_task.is_some()
    }

    pub fn configure_commit_button(&self, cx: &mut Context<Self>) -> (bool, &'static str) {
        if self.generate_commit_message_task.is_some() {
            (false, "Generating commit message...")
        } else if self.has_unstaged_conflicts() {
            (false, "You must resolve conflicts before committing")
        } else if !self.has_staged_changes() && !self.has_tracked_changes() && !self.amend_pending {
            (false, "No changes to commit")
        } else if self.pending_commit.is_some() {
            (false, "Commit in progress")
        } else if !self.has_commit_message(cx) {
            (false, "No commit message")
        } else if !self.has_write_access(cx) {
            (false, "You do not have write access to this project")
        } else {
            (true, self.commit_button_title())
        }
    }

    pub fn commit_button_title(&self) -> &'static str {
        if self.amend_pending {
            if self.has_staged_changes() {
                "Amend"
            } else if self.has_tracked_changes() {
                "Amend Tracked"
            } else {
                "Amend"
            }
        } else if self.has_staged_changes() {
            "Commit"
        } else {
            "Commit Tracked"
        }
    }

    fn toggle_fill_commit_editor(
        &mut self,
        _: &ToggleFillCommitEditor,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_collapsed = self.commit_editor_layout.is_collapsed();
        self.commit_editor_layout = match self.commit_editor_layout {
            CommitEditorLayout::Expanded => CommitEditorLayout::Embedded,
            CommitEditorLayout::Embedded | CommitEditorLayout::Collapsed => {
                CommitEditorLayout::Expanded
            }
        };
        self.commit_editor.update(cx, |editor, _cx| {
            editor.set_mode(self.commit_editor_layout.editor_mode())
        });
        if was_collapsed {
            self.commit_editor_toggled = true;
            self.serialize(cx);
        }
        cx.notify();
    }

    fn toggle_commit_editor(
        &mut self,
        _: &ToggleCommitEditor,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_expanded = self.commit_editor_layout.is_expanded();
        self.commit_editor_layout = match self.commit_editor_layout {
            CommitEditorLayout::Collapsed => CommitEditorLayout::Embedded,
            CommitEditorLayout::Embedded | CommitEditorLayout::Expanded => {
                CommitEditorLayout::Collapsed
            }
        };
        self.commit_editor_toggled = true;

        if was_expanded {
            self.commit_editor.update(cx, |editor, _cx| {
                editor.set_mode(self.commit_editor_layout.editor_mode());
            });
        }

        self.serialize(cx);
        cx.notify();
    }

    fn expand_commit_editor(
        &mut self,
        _: &ExpandCommitEditor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    CommitModal::toggle(workspace, None, window, cx)
                })
                .ok();
        })
    }

    fn render_git_changes_actions_menu(
        &self,
        id: impl Into<ElementId>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let has_tracked_changes = self.has_tracked_changes();
        let has_staged_tracked_changes = self.has_staged_tracked_changes();
        let has_staged_changes = self.has_staged_changes();
        let has_unstaged_changes = self.has_unstaged_changes();
        let has_new_changes = self.new_count > 0;
        let has_untracked_files = self.has_untracked_files();
        let has_stash_items = self.stash_entries.entries.len() > 0;
        let group_by = GitPanelSettings::get_global(cx).group_by;

        let focus_handle = self.list_focus_handle.clone();
        let menu_open = self.changes_actions_menu_handle.is_deployed();

        PopoverMenu::new(id.into())
            .trigger(crate::render_split_button_chevron_trigger(
                "changes-actions-split-button-right",
                menu_open,
            ))
            .with_handle(self.changes_actions_menu_handle.clone())
            .menu(move |window, cx| {
                Some(git_panel_context_menu(
                    has_tracked_changes,
                    has_staged_tracked_changes,
                    has_staged_changes,
                    has_unstaged_changes,
                    has_new_changes,
                    has_untracked_files,
                    has_stash_items,
                    group_by,
                    false,
                    focus_handle.clone(),
                    window,
                    cx,
                ))
            })
            .anchor(Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.),
                y: px(2.),
            })
    }

    fn render_git_changes_actions_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (text, action, stage, tooltip) = if self.primary_changes_action_stages() {
            ("Stage All", StageAll.boxed_clone(), true, "git add --all")
        } else {
            ("Unstage All", UnstageAll.boxed_clone(), false, "git reset")
        };

        SplitButton::new(
            ButtonLike::new_rounded_left("git-changes-actions-split-button-left")
                .layer(ElevationIndex::ModalSurface)
                .size(ButtonSize::Compact)
                .child(Label::new(text).size(LabelSize::Small).mr_0p5())
                .tooltip(Tooltip::for_action_title_in(
                    tooltip,
                    action.as_ref(),
                    &self.list_focus_handle,
                ))
                .disabled(self.entry_count == 0)
                .on_click({
                    let git_panel = cx.weak_entity();
                    move |_, _, cx| {
                        git_panel
                            .update(cx, |git_panel, cx| {
                                git_panel.change_all_files_stage(stage, cx);
                            })
                            .ok();
                    }
                }),
            self.render_git_changes_actions_menu("git-changes-actions-split-button-menu", cx)
                .into_any_element(),
        )
    }

    fn render_changes_header(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if matches!(self.git_access, Some(Ok(GitAccess::No) | Err(_))) {
            return None;
        }

        self.active_repository.as_ref()?;

        let is_branch_mode = self.is_branch_mode();
        let diff_stat_total = self.diff_stat_total;
        let show_diff_stat = !is_branch_mode
            && GitPanelSettings::get_global(cx).diff_stats
            && diff_stat_total != DiffStat::default();
        let focus_handle = self.list_focus_handle.clone();

        Some(
            h_flex()
                .debug_selector(|| "git-panel-changes-header".into())
                .min_h(Tab::container_height(cx))
                .w_full()
                .pl_1()
                .pr_2()
                .py(DynamicSpacing::Base04.rems(cx))
                .flex_none()
                .flex_wrap()
                .gap_1()
                .justify_between()
                .child(
                    h_flex()
                        .gap_1()
                        .child(self.render_changes_mode_menu(cx))
                        .child(
                            ButtonLike::new("diff-button")
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            Icon::new(IconName::Diff)
                                                .size(IconSize::Small)
                                                .color(Color::Muted),
                                        )
                                        .child(
                                            Label::new("View Diff")
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                        .when(show_diff_stat, |this| {
                                            this.child(ui::DiffStat::new(
                                                "changes-diff-stat-total",
                                                diff_stat_total.added as usize,
                                                diff_stat_total.deleted as usize,
                                            ))
                                        }),
                                )
                                .tooltip(move |_window, cx| {
                                    if is_branch_mode {
                                        Tooltip::simple("View Branch Diff", cx)
                                    } else {
                                        Tooltip::for_action_in(
                                            "View Diff",
                                            &Diff,
                                            &focus_handle,
                                            cx,
                                        )
                                    }
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.is_branch_mode() {
                                        this.open_branch_diff(None, window, cx);
                                    } else {
                                        cx.defer(|cx| {
                                            cx.dispatch_action(&Diff);
                                        })
                                    }
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .child(self.render_view_options_menu("view_options_menu"))
                        .when(!is_branch_mode, |this| {
                            this.child(self.render_git_changes_actions_button(cx))
                        }),
                ),
        )
    }

    pub(crate) fn render_remote_button(
        &self,
        keybinding_target: FocusHandle,
        menu_key_context: Option<KeyContext>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let branch = self.active_repository.as_ref()?.read(cx).branch.clone();
        if !self.can_push_and_pull(cx) {
            return None;
        }
        Some(
            h_flex()
                .debug_selector(|| "git-panel-remote-button".into())
                .gap_1()
                .flex_shrink_0()
                .when_some(branch, |this, branch| {
                    this.child(render_remote_button(
                        "remote-button",
                        &branch,
                        keybinding_target,
                        menu_key_context,
                        self.pending_remote_operation,
                        self.remote_action_menu_handle.clone(),
                    ))
                })
                .into_any_element(),
        )
    }

    pub fn render_footer(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let active_repository = self.active_repository.clone()?;
        let settings = ThemeSettings::get_global(cx);
        let panel_editor_style =
            git_commit_editor_style(settings.git_commit_buffer_font_size(cx), cx);
        let enable_coauthors = self.render_co_authors(cx);
        let editor_focus_handle = self.commit_editor.focus_handle(cx);
        let branch = active_repository.read(cx).branch.clone();
        let head_commit = active_repository.read(cx).head_commit.clone();

        let git_panel = cx.entity();
        let display_name = repository_display_name(Some(&active_repository), &self.project, cx);
        let editor_is_long = self.commit_editor.update(cx, |editor, cx| {
            editor.max_point(cx).row().0 >= MAX_PANEL_EDITOR_LINES as u32
        });

        let max_title_length = GitPanelSettings::get_global(cx).commit_title_max_length;
        let title_exceeds_limit = if max_title_length > 0 {
            self.commit_editor
                .read(cx)
                .text(cx)
                .lines()
                .next()
                .is_some_and(|title| commit_title_exceeds_limit(title, max_title_length))
        } else {
            false
        };

        let vertical_buttons = v_flex()
            .h_full()
            .gap_px()
            .p_1p5()
            .child(
                IconButton::new("expand-commit-editor", IconName::MaximizeAlt)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Hidden)
                    .hover_color(Color::Muted)
                    .tooltip({
                        move |_window, cx| {
                            Tooltip::for_action_in(
                                "Open Commit Modal",
                                &git::ExpandCommitEditor,
                                &editor_focus_handle,
                                cx,
                            )
                        }
                    })
                    .on_click(cx.listener({
                        move |_, _, window, cx| {
                            window.dispatch_action(git::ExpandCommitEditor.boxed_clone(), cx)
                        }
                    })),
            )
            .child({
                let (icon, label) = if self.commit_editor_layout.is_expanded() {
                    (IconName::Minimize, "Collapse Commit Editor")
                } else {
                    (IconName::Maximize, "Expand Commit Editor")
                };
                let focus_handle = self.list_focus_handle.clone();

                IconButton::new("fill-commit-editor", icon)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Hidden)
                    .hover_color(Color::Muted)
                    .tooltip({
                        move |_window, cx| {
                            Tooltip::for_action_in(
                                label,
                                &git::ToggleFillCommitEditor,
                                &focus_handle,
                                cx,
                            )
                        }
                    })
                    .on_click(cx.listener({
                        move |_, _, window, cx| {
                            window.dispatch_action(git::ToggleFillCommitEditor.boxed_clone(), cx)
                        }
                    }))
            });

        let collapsed = self.commit_editor_layout.is_collapsed();
        let toggle_commit_editor_button = {
            let (icon, label) = if collapsed {
                (IconName::ChevronUp, "Show Commit Editor")
            } else {
                (IconName::ChevronDown, "Hide Commit Editor")
            };
            let focus_handle = self.list_focus_handle.clone();

            IconButton::new("toggle-commit-editor", icon)
                .icon_size(IconSize::Small)
                .tooltip(move |_window, cx| {
                    Tooltip::for_action_in(label, &git::ToggleCommitEditor, &focus_handle, cx)
                })
                .on_click(cx.listener(move |_, _, window, cx| {
                    window.dispatch_action(git::ToggleCommitEditor.boxed_clone(), cx)
                }))
        };

        let history_status = (!collapsed && self.commit_history_loading(&self.commit_editor))
            .then(|| div().px_2().child(loading_commit_messages()));
        let footer = v_flex()
            .when(self.commit_editor_layout.is_expanded(), |this| {
                this.flex_1().min_h_0()
            })
            .child(PanelRepoFooter::new(
                display_name,
                branch,
                head_commit,
                Some(git_panel),
            ))
            .when(title_exceeds_limit, |this| {
                this.child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .gap_1()
                        .border_t_1()
                        .border_color(cx.theme().status().warning_border)
                        .bg(cx.theme().status().warning_background.opacity(0.5))
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::XSmall)
                                .color(Color::Warning),
                        )
                        .child(
                            Label::new(format!(
                                "Commit message title exceeds {max_title_length}-character limit."
                            ))
                            .size(LabelSize::Small),
                        ),
                )
            })
            .child(
                panel_editor_container(window, cx)
                    .id("commit-editor-container")
                    .w_full()
                    .when(self.commit_editor_layout.is_expanded(), |this| {
                        this.flex_1().min_h_0()
                    })
                    .border_t_1()
                    .border_color(if title_exceeds_limit {
                        cx.theme().status().warning_border
                    } else {
                        cx.theme().colors().border
                    })
                    .when(!collapsed, |this| {
                        this.on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            window.focus(&this.commit_editor.focus_handle(cx), cx);
                        }))
                        .child(
                            h_flex()
                                .size_full()
                                .child(
                                    div()
                                        .pt_2()
                                        .px_2()
                                        .h_full()
                                        .flex_grow_1()
                                        .cursor_text()
                                        .on_action(|&zed_actions::editor::MoveUp, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_action(|&zed_actions::editor::MoveDown, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(EditorElement::new(
                                            &self.commit_editor,
                                            panel_editor_style,
                                        )),
                                )
                                .child(vertical_buttons),
                        )
                    })
                    .children(history_status)
                    .child(
                        h_flex()
                            .id("commit-footer")
                            .w_full()
                            .p_1p5()
                            .border_t_1()
                            .when(editor_is_long, |el| {
                                el.border_color(cx.theme().colors().border_variant)
                            })
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .child(toggle_commit_editor_button)
                                    .children(self.render_generate_commit_message_button(true, cx)),
                            )
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .children(enable_coauthors)
                                    .child(self.render_commit_button(cx)),
                            ),
                    ),
            );

        Some(footer)
    }

    fn render_commit_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (can_commit, tooltip) = self.configure_commit_button(cx);
        let title = self.commit_button_title();
        let commit_tooltip_focus_handle = self.commit_editor.focus_handle(cx);
        let options = self.commit_options();
        let amend = options.amend;
        let signoff = options.signoff;
        let no_verify = options.no_verify;

        let label_color = if self.pending_commit.is_some() {
            Color::Disabled
        } else {
            Color::Default
        };

        h_flex()
            .id("commit-wrapper")
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                this.show_placeholders =
                    *hovered && !this.has_staged_changes() && !this.has_unstaged_conflicts();
                cx.notify()
            }))
            .child(SplitButton::new(
                ButtonLike::new_rounded_left(format!("split-button-left-{}", title))
                    .layer(ElevationIndex::ModalSurface)
                    .size(ButtonSize::Compact)
                    .disabled(!can_commit || self.modal_open)
                    .child(
                        Label::new(title)
                            .size(LabelSize::Small)
                            .color(label_color)
                            .mr_0p5(),
                    )
                    .on_click({
                        let git_panel = cx.weak_entity();
                        move |_, window, cx| {
                            telemetry::event!("Git Committed", source = "Git Panel");
                            git_panel
                                .update(cx, |git_panel, cx| {
                                    let options = git_panel.commit_options();
                                    git_panel.commit_changes(options, window, cx);
                                })
                                .ok();
                        }
                    })
                    .tooltip({
                        let handle = commit_tooltip_focus_handle;
                        move |_window, cx| {
                            if can_commit {
                                Tooltip::with_meta_in(
                                    tooltip,
                                    Some(&git::Commit),
                                    format!(
                                        "git commit{}{}{}",
                                        if amend { " --amend" } else { "" },
                                        if signoff { " --signoff" } else { "" },
                                        if no_verify { " --no-verify" } else { "" }
                                    ),
                                    &handle.clone(),
                                    cx,
                                )
                            } else {
                                Tooltip::simple(tooltip, cx)
                            }
                        }
                    }),
                self.render_git_commit_menu(
                    ElementId::Name(format!("split-button-right-{}", title).into()),
                    self.generate_commit_message_task.is_some(),
                    cx,
                )
                .into_any_element(),
            ))
    }

    fn render_pending_amend(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .py_1p5()
            .px_2()
            .gap_1p5()
            .justify_between()
            .border_t_1()
            .border_color(cx.theme().colors().border.opacity(0.8))
            .child(
                div()
                    .flex_grow_1()
                    .overflow_hidden()
                    .max_w(relative(0.85))
                    .child(
                        Label::new("This will update your most recent commit.")
                            .size(LabelSize::Small)
                            .truncate(),
                    ),
            )
            .child(
                Button::new("cancel", "Cancel")
                    .label_size(LabelSize::Small)
                    .layer(ElevationIndex::ModalSurface)
                    .on_click(cx.listener(|this, _, _, cx| this.set_amend_pending(false, cx))),
            )
    }

    fn render_previous_commit(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let active_repository = self.active_repository.as_ref()?;
        let branch = active_repository.read(cx).branch.as_ref()?;
        let commit = branch.most_recent_commit.as_ref()?.clone();
        let workspace = self.workspace.clone();
        let this = cx.entity();

        Some(
            h_flex()
                .p_1p5()
                .gap_1p5()
                .justify_between()
                .border_t_1()
                .border_color(cx.theme().colors().border.opacity(0.8))
                .child(
                    div()
                        .id("commit-msg-hover")
                        .cursor_pointer()
                        .px_1()
                        .rounded_sm()
                        .line_clamp(1)
                        .hover(|s| s.bg(cx.theme().colors().element_hover))
                        .child(
                            Label::new(commit.subject.clone())
                                .size(LabelSize::Small)
                                .truncate(),
                        )
                        .on_click({
                            let commit = commit.clone();
                            let repo = active_repository.downgrade();
                            move |_, window, cx| {
                                CommitView::open(
                                    commit.sha.to_string(),
                                    repo.clone(),
                                    workspace.clone(),
                                    Default::default(),
                                    window,
                                    cx,
                                );
                            }
                        })
                        .hoverable_tooltip({
                            let repo = active_repository.clone();
                            move |window, cx| {
                                GitPanelMessageTooltip::new(
                                    this.clone(),
                                    commit.sha.clone(),
                                    repo.clone(),
                                    window,
                                    cx,
                                )
                                .into()
                            }
                        }),
                )
                .child(
                    h_flex()
                        .gap_0p5()
                        .when(commit.has_parent, |this| {
                            let has_unstaged = self.has_unstaged_changes();
                            this.child(
                                IconButton::new("undo", IconName::Undo)
                                    .icon_size(IconSize::Small)
                                    .tooltip(move |_window, cx| {
                                        Tooltip::with_meta(
                                            "Uncommit",
                                            Some(&git::Uncommit),
                                            if has_unstaged {
                                                "git reset HEAD^ --soft"
                                            } else {
                                                "git reset HEAD^"
                                            },
                                            cx,
                                        )
                                    })
                                    .on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.uncommit(window, cx)
                                        }),
                                    ),
                            )
                        })
                        .child(
                            IconButton::new("git-graph-button", IconName::GitGraph)
                                .icon_size(IconSize::Small)
                                .tooltip(|_window, cx| {
                                    Tooltip::for_action(
                                        "Open Git Graph",
                                        &crate::git_graph::Open,
                                        cx,
                                    )
                                })
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(crate::git_graph::Open.boxed_clone(), cx)
                                }),
                        ),
                ),
        )
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_tab = self.active_tab;
        let changes_count = if self.is_branch_mode() {
            self.section_file_counts
                .get(&Section::Branch)
                .copied()
                .unwrap_or_default()
        } else {
            self.changes_count
        };

        let focus_handle = self.list_focus_handle.clone();
        let tab = |id: ElementId,
                   active: bool,
                   show_changes: bool,
                   label: SharedString,
                   set_active_tab: GitPanelTab,
                   tooltip_action: Box<dyn Action>| {
            let focus_handle = focus_handle.clone();

            h_flex()
                .cursor_pointer()
                .id(id)
                .h_full()
                .py_1()
                .gap_1()
                .flex_1()
                .justify_center()
                .hover(|s| s.bg(cx.theme().colors().element_hover))
                .border_b_1()
                .when(!active, |s| {
                    s.bg(cx.theme().colors().editor_background.opacity(0.6))
                        .border_color(cx.theme().colors().border.opacity(0.6))
                })
                .child(Label::new(label.clone()).when(!active, |this| this.color(Color::Muted)))
                .when(show_changes && changes_count > 0, |this| {
                    this.child(
                        Label::new(format!("({})", changes_count))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                })
                .tooltip(Tooltip::for_action_title_in(
                    format!("Toggle {} Tab", label),
                    tooltip_action.as_ref(),
                    &focus_handle,
                ))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_active_tab(set_active_tab, window, cx)
                }))
        };

        h_flex()
            .relative()
            .h(Tab::container_height(cx))
            .w_full()
            .child(tab(
                ElementId::Name("changes-tab".into()),
                active_tab == GitPanelTab::Changes,
                true,
                "Changes".into(),
                GitPanelTab::Changes,
                ActivateChangesTab.boxed_clone(),
            ))
            .child(
                Divider::vertical()
                    .color(ui::DividerColor::BorderFaded)
                    .h_full(),
            )
            .child(tab(
                ElementId::Name("history-tab".into()),
                active_tab != GitPanelTab::Changes,
                false,
                "History".into(),
                GitPanelTab::History,
                ActivateHistoryTab.boxed_clone(),
            ))
    }

    fn render_history_tab(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("git-panel-history-list")
            .key_context(self.list_dispatch_context(cx))
            .track_focus(&self.list_focus_handle)
            .flex_1()
            .size_full()
            .overflow_hidden()
            .map(|this| {
                let has_repo = self.active_repository.is_some();
                match &self.commit_history {
                    _ if !has_repo => {
                        this.child(Self::render_history_placeholder("No repository found"))
                    }
                    CommitHistory::Error(_) => this.child(Self::render_history_placeholder(
                        "Failed to load commit history",
                    )),
                    CommitHistory::Loading => {
                        this.child(Self::render_history_placeholder("Loading Commit History…"))
                    }
                    CommitHistory::Loaded(entries) if entries.is_empty() => {
                        this.child(Self::render_history_placeholder("No commits yet"))
                    }
                    CommitHistory::Loaded(_) => match self.render_commit_history(window, cx) {
                        Some(history) => this.child(history),
                        None => {
                            this.child(Self::render_history_placeholder("Failed to load commits"))
                        }
                    },
                }
            })
    }

    fn render_history_placeholder(message: &'static str) -> impl IntoElement {
        h_flex()
            .flex_1()
            .justify_center()
            .child(Label::new(message).color(Color::Muted))
    }

    fn commit_history_entries(&self) -> &[CommitHistoryEntry] {
        match &self.commit_history {
            CommitHistory::Loaded(entries) => entries,
            CommitHistory::Loading | CommitHistory::Error(_) => &[],
        }
    }

    fn active_history_entry_index(&self) -> Option<usize> {
        let active_history_sha = self.active_history_sha?;
        self.commit_history_entries()
            .iter()
            .position(|entry| entry.sha == active_history_sha)
    }

    fn update_active_history_sha(&mut self, cx: &mut Context<Self>) {
        let active_history_sha = maybe!({
            let repository = self.active_repository.as_ref()?;
            let commit_view = self
                .workspace
                .upgrade()?
                .read(cx)
                .active_item_as::<CommitView>(cx)?;
            let commit_view = commit_view.read(cx);
            if commit_view.repository() != repository {
                return None;
            }
            commit_view.commit_sha().parse().ok()
        });
        if self.active_history_sha == active_history_sha {
            return;
        }
        self.active_history_sha = active_history_sha;
        if let Some(index) = self.active_history_entry_index() {
            self.focused_history_entry = Some(index);
        }
        cx.notify();
    }

    fn select_next_history_entry(&mut self, cx: &mut Context<Self>) {
        let count = self.commit_history_entries().len();
        if count == 0 {
            return;
        }
        let new_index = match self.focused_history_entry {
            None => 0,
            Some(i) => (i + 1).min(count - 1),
        };
        self.focused_history_entry = Some(new_index);
        self.history_keyboard_nav = true;
        self.commit_history_scroll_handle
            .scroll_to_item(new_index, ScrollStrategy::Top);
        cx.notify();
    }

    fn select_previous_history_entry(&mut self, cx: &mut Context<Self>) {
        let count = self.commit_history_entries().len();
        if count == 0 {
            return;
        }
        let new_index = match self.focused_history_entry {
            None => 0,
            Some(i) => i.saturating_sub(1),
        };
        self.focused_history_entry = Some(new_index);
        self.history_keyboard_nav = true;
        self.commit_history_scroll_handle
            .scroll_to_item(new_index, ScrollStrategy::Top);
        cx.notify();
    }

    fn open_selected_history_commit(&self, window: &mut Window, cx: &mut App) {
        let Some(index) = self.focused_history_entry else {
            return;
        };
        let Some(entry) = self.commit_history_entries().get(index) else {
            return;
        };
        let Some(active_repository) = self.active_repository.as_ref() else {
            return;
        };
        CommitView::open(
            entry.sha.to_string(),
            active_repository.downgrade(),
            self.workspace.clone(),
            Default::default(),
            window,
            cx,
        );
    }

    fn deploy_history_context_menu(
        &mut self,
        position: Point<Pixels>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(commit) = self.commit_history_entries().get(index).cloned() else {
            return;
        };
        let Some(repository) = self.active_repository.as_ref() else {
            return;
        };
        let context_menu = commit_context_menu(
            CommitContextMenuData {
                sha: commit.sha,
                tag_names: commit.tag_names,
            },
            CommitContextMenuSource::GitPanel,
            None,
            self.list_focus_handle.clone(),
            Some(Self::list_key_context(GitPanelTab::History, cx)),
            Some(repository.downgrade()),
            self.workspace.clone(),
            window,
            cx,
        );
        self.focused_history_entry = Some(index);
        self.history_keyboard_nav = false;
        self.set_context_menu(context_menu, position, Some(index), window, cx);
    }

    fn activate_changes_tab(
        &mut self,
        _: &ActivateChangesTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_active_tab(GitPanelTab::Changes, window, cx);
    }

    fn activate_history_tab(
        &mut self,
        _: &ActivateHistoryTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_active_tab(GitPanelTab::History, window, cx);
    }

    fn set_active_tab(&mut self, tab: GitPanelTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tab == tab {
            return;
        }
        self.active_tab = tab;
        self.activation_focus_handle(cx).focus(window, cx);
        match tab {
            GitPanelTab::History => {
                self.cancel_pending_branch_changes();
                self.load_commit_history(cx);
            }
            GitPanelTab::Changes => {
                self.set_commit_history(CommitHistory::Loading, cx);
                self._repo_subscriptions.clear();
            }
        }
        cx.notify();
    }

    fn preload_commit_history(&mut self, cx: &mut Context<Self>) {
        if !self.project.read(cx).is_local() {
            return;
        }

        let Some(active_repository) = self.active_repository.as_ref() else {
            return;
        };

        let Some(log_source) = Self::commit_history_log_source(active_repository, cx) else {
            return;
        };
        let log_order = LogOrder::DateOrder;

        // Kick off the git log fetch so data is ready when the user switches to History.
        // graph_data() is idempotent — if already loading/loaded, this is a no-op.
        active_repository.update(cx, |repository, cx| {
            repository.graph_data(log_source, log_order, 0..0, cx);
        });
    }

    fn load_commit_history(&mut self, cx: &mut Context<Self>) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        if self._repo_subscriptions.is_empty() {
            self._repo_subscriptions.push(cx.subscribe(
                &active_repository,
                |this, _repo, event, cx| {
                    if matches!(
                        event,
                        RepositoryEvent::GraphEvent(_, _) | RepositoryEvent::TagsChanged
                    ) {
                        if this.active_tab == GitPanelTab::History {
                            this.fetch_commit_history_entries(cx);
                        }
                    }
                },
            ));
            self._repo_subscriptions
                .push(cx.observe(&active_repository, |_this, _repo, cx| {
                    cx.notify();
                }));
        }

        self.fetch_commit_history_entries(cx);
    }

    fn fetch_commit_history_entries(&mut self, cx: &mut Context<Self>) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        let Some(log_source) = Self::commit_history_log_source(&active_repository, cx) else {
            // No HEAD commit at all (unborn/empty repository).
            self.set_commit_history(CommitHistory::Loaded(Rc::from([])), cx);
            return;
        };
        let log_order = LogOrder::DateOrder;

        let (entries, is_loading, error) = active_repository.update(cx, |repository, cx| {
            let response = repository.graph_data(log_source, log_order, 0..usize::MAX, cx);
            let entries: Rc<[CommitHistoryEntry]> = response
                .commits
                .iter()
                .map(CommitHistoryEntry::from)
                .collect();
            (entries, response.is_loading, response.error)
        });

        self.set_commit_history(commit_history_from_response(entries, is_loading, error), cx);
    }

    fn set_commit_history(&mut self, commit_history: CommitHistory, cx: &mut Context<Self>) {
        let changed = self.commit_history != commit_history;
        self.commit_history = commit_history;
        // Keep the focused entry within range as the history grows or clears,
        // starting from the active commit when nothing is focused yet.
        let count = self.commit_history_entries().len();
        let focused = self
            .focused_history_entry
            .or_else(|| self.active_history_entry_index());
        self.focused_history_entry =
            focused.and_then(|focused| (count > 0).then(|| focused.min(count - 1)));
        if changed {
            cx.notify();
        }
    }

    fn commit_history_log_source(
        active_repository: &Entity<Repository>,
        cx: &App,
    ) -> Option<LogSource> {
        let repository = active_repository.read(cx);
        let head_commit = repository.head_commit.as_ref()?;
        if let Some(branch) = repository.branch.as_ref() {
            Some(LogSource::Branch(branch.name().to_string().into()))
        } else {
            Some(LogSource::Sha(head_commit.sha.as_ref().parse().ok()?))
        }
    }

    fn git_remote(&self, cx: &mut App) -> Option<GitRemote> {
        let repo = self.active_repository.as_ref()?;
        let remote_url = repo.read(cx).default_remote_url()?;
        let provider_registry = GitHostingProviderRegistry::default_global(cx);
        let (provider, parsed) = parse_git_remote_url(provider_registry, &remote_url)?;
        Some(GitRemote {
            host: provider,
            owner: parsed.owner.into(),
            repo: parsed.repo.into(),
        })
    }

    fn render_commit_history(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let CommitHistory::Loaded(entries) = &self.commit_history else {
            return None;
        };
        let entries = entries.clone();
        let active_repository = self.active_repository.as_ref()?;
        let workspace = self.workspace.clone();
        let repo_weak = active_repository.downgrade();
        let item_count = entries.len();
        let commit_history_scroll_handle = self.commit_history_scroll_handle.clone();
        let remote = self.git_remote(cx);

        let focused_history_entry = self.focused_history_entry;
        let active_history_sha = self.active_history_sha;
        let is_panel_focused = self.is_list_focused(window);
        let show_focus_border = self.history_keyboard_nav;
        let has_context_menu = self.context_menu.is_some();
        let context_menu_target_index = self
            .context_menu
            .as_ref()
            .and_then(|context_menu| context_menu.target_entry_index);

        let ahead_count = active_repository
            .read(cx)
            .branch
            .as_ref()
            .and_then(|b| b.upstream.as_ref())
            .and_then(|u| u.tracking.status())
            .map(|s| s.ahead as usize)
            .unwrap_or(0);

        Some(
            v_flex()
                .flex_1()
                .size_full()
                .overflow_hidden()
                .child(
                    uniform_list("commit_history_list", item_count, {
                        let workspace = workspace;
                        let repo_weak = repo_weak;
                        let git_panel = cx.weak_entity();
                        move |range, window, cx| {
                            let date_style = GitPanelSettings::get_global(cx).date_style;
                            let visible_data: Vec<Option<Arc<CommitData>>> = repo_weak
                                .update(cx, |repository, cx| {
                                    entries[range.clone()]
                                        .iter()
                                        .map(|entry| {
                                            match repository.fetch_commit_data(entry.sha, false, cx)
                                            {
                                                CommitDataState::Loaded(data) => Some(data.clone()),
                                                CommitDataState::Loading(_) => None,
                                            }
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();

                            entries[range.clone()]
                                .iter()
                                .zip(visible_data)
                                .enumerate()
                                .map(|(ix, (entry, data))| {
                                    let index = range.start + ix;
                                    let sha_string = entry.sha.to_string();
                                    let sha_shared: SharedString = sha_string.clone().into();
                                    let short_sha: SharedString =
                                        sha_string[..7.min(sha_string.len())].to_string().into();
                                    let tag_names = entry.tag_names.clone();

                                    let (subject, author_name, author_email, timestamp): (
                                        SharedString,
                                        SharedString,
                                        Option<SharedString>,
                                        Option<i64>,
                                    ) = match &data {
                                        Some(data) => (
                                            data.subject.clone(),
                                            data.author_name.clone(),
                                            Some(data.author_email.clone()),
                                            Some(data.commit_timestamp),
                                        ),
                                        None => ("Loading…".into(), "".into(), None, None),
                                    };

                                    let formatted_time: SharedString = timestamp
                                        .and_then(|ts| {
                                            time::OffsetDateTime::from_unix_timestamp(ts).ok()
                                        })
                                        .map(|dt| {
                                            crate::git_timestamp::format_git_date(
                                                dt, date_style, cx,
                                            )
                                            .into()
                                        })
                                        .unwrap_or_else(|| "".into());

                                    let avatar = CommitAvatar::new(
                                        &sha_shared,
                                        author_email,
                                        remote.as_ref(),
                                    )
                                    .size(px(14.))
                                    .render(window, cx);

                                    let is_unpushed = index < ahead_count;
                                    let is_focused = focused_history_entry == Some(index);
                                    let is_active = active_history_sha == Some(entry.sha);
                                    let is_context_menu_target =
                                        context_menu_target_index == Some(index);
                                    let workspace = workspace.clone();
                                    let repo = repo_weak.clone();
                                    let sha_for_click = sha_string;

                                    let dot_separator = || {
                                        Label::new("•")
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .alpha(0.5)
                                            .flex_none()
                                    };

                                    v_flex()
                                        .id(("commit-history-item", index))
                                        .cursor_pointer()
                                        .w_full()
                                        .py_1()
                                        .px_2()
                                        .gap_0p5()
                                        .border_1()
                                        .border_color(gpui::transparent_black())
                                        .when(
                                            is_focused && is_panel_focused && show_focus_border,
                                            |this| {
                                                this.border_color(
                                                    cx.theme().colors().panel_focused_border,
                                                )
                                            },
                                        )
                                        .when_else(
                                            is_active,
                                            |this| this.bg(cx.theme().colors().element_selected),
                                            |this| {
                                                this.hover(|s| {
                                                    s.bg(cx.theme().colors().element_hover)
                                                })
                                                .when(is_context_menu_target, |this| {
                                                    this.bg(cx.theme().colors().element_hover)
                                                })
                                            },
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1()
                                                .w_full()
                                                .min_w_0()
                                                .child(Label::new(subject).truncate())
                                                .children((!tag_names.is_empty()).then(|| {
                                                    let hidden_tag_count = tag_names
                                                        .len()
                                                        .saturating_sub(MAX_HISTORY_TAG_CHIPS);
                                                    h_flex()
                                                        .gap_1()
                                                        .min_w_0()
                                                        .children(
                                                            tag_names
                                                                .iter()
                                                                .take(MAX_HISTORY_TAG_CHIPS)
                                                                .map(|tag_name| {
                                                                    let tag_name = tag_name.clone();
                                                                    Chip::new(tag_name.clone())
                                                                        .truncate()
                                                                        .when(
                                                                            !has_context_menu,
                                                                            |chip| {
                                                                                chip.tooltip(
                                                                                    Tooltip::text(
                                                                                        tag_name,
                                                                                    ),
                                                                                )
                                                                            },
                                                                        )
                                                                }),
                                                        )
                                                        .when(hidden_tag_count > 0, |this| {
                                                            let hidden_tag_names = tag_names
                                                                [MAX_HISTORY_TAG_CHIPS..]
                                                                .join(", ");
                                                            this.child(
                                                                Chip::new(format!(
                                                                    "+{hidden_tag_count}"
                                                                ))
                                                                .bg_color(
                                                                    cx.theme()
                                                                        .colors()
                                                                        .element_active
                                                                        .opacity(0.8),
                                                                )
                                                                .when(!has_context_menu, |chip| {
                                                                    chip.tooltip(Tooltip::text(
                                                                        hidden_tag_names,
                                                                    ))
                                                                }),
                                                            )
                                                        })
                                                }))
                                                .when(is_unpushed, |this| {
                                                    this.child(
                                                        h_flex()
                                                            .size_4()
                                                            .flex_none()
                                                            .justify_center()
                                                            .rounded_sm()
                                                            .border_1()
                                                            .border_color(
                                                                cx.theme().colors().border,
                                                            )
                                                            .bg(cx
                                                                .theme()
                                                                .colors()
                                                                .element_background)
                                                            .child(
                                                                Icon::new(IconName::ArrowUp)
                                                                    .size(IconSize::XSmall),
                                                            ),
                                                    )
                                                }),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .gap_1p5()
                                                .child(div().flex_none().child(avatar))
                                                .when(!author_name.is_empty(), |this| {
                                                    this.child(
                                                        Label::new(author_name)
                                                            .size(LabelSize::Small)
                                                            .color(Color::Muted)
                                                            .truncate(),
                                                    )
                                                    .child(dot_separator())
                                                })
                                                .when(!formatted_time.is_empty(), |this| {
                                                    this.child(
                                                        Label::new(formatted_time)
                                                            .size(LabelSize::Small)
                                                            .color(Color::Muted)
                                                            .flex_none(),
                                                    )
                                                    .child(dot_separator())
                                                })
                                                .child(
                                                    Label::new(short_sha.clone())
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted)
                                                        .flex_none(),
                                                ),
                                        )
                                        .when(!has_context_menu, |this| {
                                            this.tooltip(move |_, cx| {
                                                let description = if is_unpushed {
                                                    SharedString::from(format!(
                                                        "Contains Unpushed Changes — {}",
                                                        short_sha.clone(),
                                                    ))
                                                } else {
                                                    short_sha.clone()
                                                };

                                                Tooltip::with_meta(
                                                    "View Commit Diff",
                                                    None,
                                                    description,
                                                    cx,
                                                )
                                            })
                                        })
                                        .on_mouse_down(gpui::MouseButton::Left, {
                                            let git_panel = git_panel.clone();
                                            move |_, _, cx| {
                                                git_panel
                                                    .update(cx, |panel, cx| {
                                                        panel.focused_history_entry = Some(index);
                                                        panel.history_keyboard_nav = false;
                                                        cx.notify();
                                                    })
                                                    .ok();
                                            }
                                        })
                                        .on_mouse_down(MouseButton::Right, {
                                            let git_panel = git_panel.clone();
                                            move |event, window, cx| {
                                                git_panel
                                                    .update(cx, |panel, cx| {
                                                        panel.deploy_history_context_menu(
                                                            event.position,
                                                            index,
                                                            window,
                                                            cx,
                                                        );
                                                    })
                                                    .ok();
                                                cx.stop_propagation();
                                            }
                                        })
                                        .on_click(move |_, window, cx| {
                                            CommitView::open(
                                                sha_for_click.clone(),
                                                repo.clone(),
                                                workspace.clone(),
                                                Default::default(),
                                                window,
                                                cx,
                                            );
                                        })
                                        .into_any_element()
                                })
                                .collect()
                        }
                    })
                    .size_full()
                    .track_scroll(&commit_history_scroll_handle),
                )
                .vertical_scrollbar_for(&commit_history_scroll_handle, window, cx),
        )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match (&self.git_access, &self.active_repository) {
            (Some(Ok(GitAccess::No)), Some(repository)) => {
                self.render_unsafe_repo_ui(repository, cx)
            }
            (Some(Err(error)), Some(_)) => Self::render_repository_error_ui(error),
            (_, None) => self.render_uninitialized_ui(cx),
            (_, Some(_)) if self.is_branch_mode() => self.render_no_branch_changes_ui(cx),
            (_, Some(_)) => self.render_no_changes_ui(cx),
        };

        v_flex()
            .id("git-panel-empty-state")
            .key_context(self.list_dispatch_context(cx))
            .track_focus(&self.list_focus_handle)
            .gap_1p5()
            .flex_1()
            .items_center()
            .justify_center()
            .child(content)
    }

    fn render_no_changes_ui(&self, cx: &Context<Self>) -> AnyElement {
        let show_branch_diff = self.changes_count == 0 && !self.is_on_main_branch(cx);

        v_flex()
            .gap_1()
            .items_center()
            .child(Label::new("No changes to commit").color(Color::Muted))
            .when(show_branch_diff, |this| {
                this.child(
                    Button::new("view_branch_diff", "View Branch Diff")
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Outlined)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_branch_changes_and_open_diff(window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    fn render_repository_error_ui(error: &SharedString) -> AnyElement {
        v_flex()
            .px_4()
            .gap_1()
            .child(Label::new("Failed to open the repository").color(Color::Muted))
            .child(
                Label::new(error.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .into_any_element()
    }

    fn render_unsafe_repo_ui(
        &self,
        active_repository: &Entity<Repository>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let directory = active_repository.update(cx, |repository, _cx| {
            repository.snapshot().work_directory_abs_path
        });

        let message = format!(
            "Detected dubious ownership in repository at {}. \
            This happens when the .git/ directory is not owned by the current user. \
            If you want to learn more about safe directories, visit git's documentation.",
            directory.display()
        );

        v_flex()
                .px_4()
                .gap_1()
                .child(Label::new(message).color(Color::Muted))
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            Button::new("trust_directory", "Trust Directory")
                            .label_size(LabelSize::Small)
                            .layer(ElevationIndex::ModalSurface)
                            .style(ButtonStyle::Filled)
                            .tooltip(Tooltip::text(
                                format!("git config --global --add safe.directory {}", directory.display())
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.add_safe_directory(window, cx);
                                })
                            )
                    )
                    .child(
                        Button::new("learn_more", "Learn More")
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Outlined)
                            .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small).color(Color::Muted))
                            .on_click(move |_, _, cx| cx.open_url("https://git-scm.com/docs/git-config#Documentation/git-config.txt-safedirectory"))
                    )
                )
                .into_any_element()
    }

    fn render_uninitialized_ui(&self, cx: &mut Context<Self>) -> AnyElement {
        let project = self.project.read(cx);
        let worktree_count = project.visible_worktrees(cx).count();
        // `git init` can't run inside a worktree whose root is a single file.
        let has_directory_worktree = project
            .visible_worktrees(cx)
            .any(|worktree| !worktree.read(cx).is_single_file());
        if worktree_count > 0 && self.active_repository.is_none() {
            v_flex()
                .gap_1()
                .items_center()
                .child(Label::new("No Git Repositories").color(Color::Muted))
                .when(has_directory_worktree, |this| {
                    this.child(
                        Button::new("initialize_repository", "Initialize Repository")
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Outlined)
                            .tooltip(Tooltip::for_action_title_in(
                                "git init",
                                &git::Init,
                                &self.focus_handle,
                            ))
                            .on_click(move |_, _, cx| {
                                cx.defer(move |cx| {
                                    cx.dispatch_action(&git::Init);
                                })
                            }),
                    )
                })
                .into_any_element()
        } else if worktree_count == 0 {
            let focus_handle = self.focus_handle.clone();
            ProjectEmptyState::new(
                "Git Panel",
                focus_handle.clone(),
                KeyBinding::for_action_in(&workspace::Open::default(), &focus_handle, cx),
            )
            .on_open_project(|_, window, cx| {
                telemetry::event!("Git Panel Add Project Clicked");
                window.dispatch_action(workspace::Open::default().boxed_clone(), cx);
            })
            .on_clone_repo(|_, window, cx| {
                telemetry::event!("Git Panel Clone Repo Clicked");
                window.dispatch_action(git::Clone.boxed_clone(), cx);
            })
            .into_any_element()
        } else {
            Empty.into_any_element()
        }
    }

    fn is_on_main_branch(&self, cx: &Context<Self>) -> bool {
        let Some(repo) = self.active_repository.as_ref() else {
            return false;
        };

        let Some(branch) = repo.read(cx).branch.as_ref() else {
            return false;
        };

        let branch_name = branch.name();
        matches!(branch_name, "main" | "master")
    }

    fn render_buffer_header_controls(
        &self,
        entity: &Entity<Self>,
        file: &Arc<dyn File>,
        _: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let repo = self.active_repository.as_ref()?.read(cx);
        let project_path = (file.worktree_id(cx), file.path().clone()).into();
        let repo_path = repo.project_path_to_repo_path(&project_path, cx)?;
        let entry = GitListEntry::Status(self.change_entry_by_path(&repo_path)?.clone());

        let is_staging_or_staged = repo
            .pending_ops_for_path(&repo_path)
            .filter(|ops| !last_op_keeps_staged_changes(ops))
            .map(|ops| !ops.last_op_errored() && (ops.staging() || ops.staged()))
            .or_else(|| {
                repo.status_for_path(&repo_path)
                    .and_then(|status| status.status.staging().as_bool())
            })
            .or_else(|| {
                entry
                    .status_entry()
                    .and_then(|entry| entry.staging.as_bool())
            });

        let checkbox = Checkbox::new("stage-file", is_staging_or_staged.into())
            .disabled(!self.has_write_access(cx))
            .fill()
            .elevation(ElevationIndex::Surface)
            .on_click({
                let git_panel = entity.downgrade();
                move |_, window, cx| {
                    git_panel
                        .update(cx, |this, cx| {
                            this.toggle_staged_for_entry(&entry, StageIntent::Toggle, window, cx);
                            cx.stop_propagation();
                        })
                        .ok();
                }
            });
        Some(
            h_flex()
                .id("start-slot")
                .text_lg()
                .child(checkbox)
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    // prevent the list item active state triggering when toggling checkbox
                    cx.stop_propagation();
                })
                .into_any_element(),
        )
    }

    fn render_entries(
        &self,
        has_write_access: bool,
        repo: Entity<Repository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (is_tree_view, entry_count) = match &self.view_mode {
            GitPanelViewMode::Tree(state) => (true, state.logical_indices.len()),
            GitPanelViewMode::Flat if self.collapsed_sections.is_empty() => {
                (false, self.entries.len())
            }
            GitPanelViewMode::Flat => (false, self.visible_flat_entry_indices().len()),
        };
        let repo = repo.downgrade();
        let show_checkbox = !self.is_branch_mode();

        v_flex()
            .id("git-panel-changes-list")
            .key_context(self.list_dispatch_context(cx))
            .track_focus(&self.list_focus_handle)
            .flex_1()
            .size_full()
            .overflow_hidden()
            .relative()
            .child(
                h_flex()
                    .flex_1()
                    .size_full()
                    .relative()
                    .overflow_hidden()
                    .child(
                        uniform_list(
                            "entries",
                            entry_count,
                            cx.processor(move |this, range: Range<usize>, window, cx| {
                                let Some(repo) = repo.upgrade() else {
                                    return Vec::new();
                                };
                                let repo = repo.read(cx);

                                let mut items = Vec::with_capacity(range.end - range.start);

                                let visible_flat_entry_indices =
                                    (matches!(this.view_mode, GitPanelViewMode::Flat)
                                        && !this.collapsed_sections.is_empty())
                                    .then(|| this.visible_flat_entry_indices());
                                for ix in range.into_iter().filter_map(|ix| match &this.view_mode {
                                    GitPanelViewMode::Tree(state) => {
                                        state.logical_indices.get(ix).copied()
                                    }
                                    GitPanelViewMode::Flat => match &visible_flat_entry_indices {
                                        Some(indices) => indices.get(ix).copied(),
                                        None => Some(ix),
                                    },
                                }) {
                                    match &this.entries.get(ix) {
                                        Some(GitListEntry::Status(entry)) => {
                                            items.push(this.render_status_entry(
                                                ix,
                                                entry,
                                                0,
                                                has_write_access,
                                                show_checkbox,
                                                repo,
                                                window,
                                                cx,
                                            ));
                                        }
                                        Some(GitListEntry::TreeStatus(entry)) => {
                                            items.push(this.render_status_entry(
                                                ix,
                                                &entry.entry,
                                                entry.depth,
                                                has_write_access,
                                                show_checkbox,
                                                repo,
                                                window,
                                                cx,
                                            ));
                                        }
                                        Some(GitListEntry::Directory(entry)) => {
                                            items.push(this.render_directory_entry(
                                                ix,
                                                entry,
                                                has_write_access,
                                                show_checkbox,
                                                window,
                                                cx,
                                            ));
                                        }
                                        Some(GitListEntry::Header(header)) => {
                                            items.push(this.render_list_header(
                                                ix,
                                                header,
                                                has_write_access,
                                                window,
                                                cx,
                                            ));
                                        }
                                        Some(GitListEntry::EmptySection(section)) => {
                                            items.push(this.render_empty_section(*section));
                                        }
                                        None => {}
                                    }
                                }

                                items
                            }),
                        )
                        .when(is_tree_view, |list| {
                            list.with_decoration(
                                ui::indent_guides(px(TREE_INDENT), IndentGuideColors::panel(cx))
                                    .with_left_offset(INDENT_GUIDE_LEFT_OFFSET)
                                    .with_compute_indents_fn(
                                        cx.entity(),
                                        |this, range, _window, _cx| {
                                            this.compute_visible_depths(range)
                                        },
                                    ),
                            )
                        })
                        .group("entries")
                        .size_full()
                        .flex_grow_1()
                        .with_width_from_item(self.max_width_item_index)
                        .track_scroll(&self.scroll_handle),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.deploy_panel_context_menu(event.position, None, false, window, cx)
                        }),
                    )
                    .custom_scrollbars(
                        Scrollbars::for_settings::<GitPanelScrollbarAccessor>()
                            .tracked_scroll_handle(&self.scroll_handle)
                            .with_track_along(
                                ScrollAxes::Horizontal,
                                cx.theme().colors().panel_background,
                            ),
                        window,
                        cx,
                    ),
            )
    }

    fn entry_label(&self, label: impl Into<SharedString>, color: Color) -> Label {
        Label::new(label.into()).single_line().color(color)
    }

    fn list_item_height(&self) -> Rems {
        rems(1.75)
    }

    fn render_list_header(
        &self,
        ix: usize,
        header: &GitHeaderEntry,
        has_write_access: bool,
        _window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id: ElementId = ElementId::Name(format!("header_{}", ix).into());
        let checkbox_id: ElementId = ElementId::Name(format!("header_{}_checkbox", ix).into());
        let group_name: SharedString = format!("header_{}", ix).into();
        let section = header.header;
        let weak = cx.weak_entity();
        let checkbox_weak = weak.clone();
        let stage_intent = StageIntent::for_section(section);
        let toggle_state = stage_intent.checkbox_state(|| self.header_state(header.header));
        let is_collapsed = self.collapsed_sections.contains(&section);

        let all_conflicts_resolved = section == Section::Conflict
            && self.conflicted_count > 0
            && self.conflicted_staged_count == self.conflicted_count;

        let section_is_empty = !self
            .entries
            .get(ix + 1)
            .is_some_and(GitListEntry::is_selectable);
        let file_count = self
            .section_file_counts
            .get(&section)
            .copied()
            .unwrap_or_default();

        h_flex()
            .id(id)
            .group(group_name)
            .h(self.list_item_height())
            .w_full()
            .pl_2p5()
            .pr_1()
            .gap_2()
            .justify_between()
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
            .border_1()
            .border_r_2()
            .child(
                h_flex()
                    .flex_1()
                    .gap_1()
                    .child(
                        Icon::new(if is_collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Label::new(header.title())
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    ),
            )
            .when(file_count > 0, |this| {
                this.child(Chip::new(file_count.to_string()).label_color(Color::Muted))
            })
            .child(if section_is_empty {
                gpui::Empty.into_any_element()
            } else {
                let checkbox = Checkbox::new(checkbox_id, toggle_state)
                    .disabled(!has_write_access || all_conflicts_resolved)
                    .fill()
                    .elevation(ElevationIndex::Surface)
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        if !has_write_access || all_conflicts_resolved {
                            return;
                        }

                        checkbox_weak
                            .update(cx, |this, cx| {
                                this.toggle_staged_for_entry(
                                    &GitListEntry::Header(GitHeaderEntry { header: section }),
                                    stage_intent,
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    });
                let tooltip_label = if all_conflicts_resolved {
                    Some("All conflicts marked as resolved")
                } else {
                    match stage_intent {
                        StageIntent::Stage => Some("Stage All"),
                        StageIntent::Unstage => Some("Unstage All"),
                        StageIntent::Toggle => None,
                    }
                };
                if let Some(label) = tooltip_label {
                    checkbox
                        .tooltip(move |_window, cx| Tooltip::simple(label, cx))
                        .into_any_element()
                } else {
                    checkbox.into_any_element()
                }
            })
            .on_click(move |_, window, cx| {
                weak.update(cx, |this, cx| {
                    this.toggle_section_collapsed(section, window, cx);
                })
                .ok();
            })
            .into_any_element()
    }

    fn render_empty_section(&self, section: Section) -> AnyElement {
        let message = match section {
            Section::Staged => "No staged changes yet",
            Section::Unstaged => "No unstaged changes",
            _ => "No changes",
        };
        h_flex()
            .h(self.list_item_height())
            .w_full()
            .pl_2p5()
            .pr_1()
            .opacity(0.8)
            .child(
                Label::new(message)
                    .color(Color::Placeholder)
                    .size(LabelSize::Small),
            )
            .into_any_element()
    }

    pub fn load_commit_details(
        &self,
        sha: String,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<CommitDetails>> {
        let Some(repo) = self.active_repository.clone() else {
            return Task::ready(Err(anyhow::anyhow!("no active repo")));
        };
        repo.update(cx, |repo, cx| repo.show_commit(sha, cx))
    }

    fn build_context_menu(
        &self,
        will_unstage: bool,
        all_created: bool,
        all_trashed: bool,
        all_deleted: bool,
        file_count: usize,
        target_kind: SelectionTargetKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        // It is possible for the `target_kind` to be `Multiple` but
        // `file_count` to be 1, for example, in the case where a marked
        // directory and its only single descendant are marked. In that case,
        // even though there's two rows marked, there's a single file that is
        // being affected.
        // As such, we need to ensure we show the correct label, depending on
        // the actual `file_count`.
        let file_label = if file_count == 1 { "File" } else { "Files" };

        let stage_title = match (target_kind, will_unstage) {
            (SelectionTargetKind::Directory, true) => "Unstage Folder",
            (SelectionTargetKind::Directory, false) => "Stage Folder",
            (SelectionTargetKind::File, true) => "Unstage File",
            (SelectionTargetKind::File, false) => "Stage File",
            (SelectionTargetKind::Multiple, true) => &format!("Unstage {file_count} {file_label}"),
            (SelectionTargetKind::Multiple, false) => &format!("Stage {file_count} {file_label}"),
        };

        let restore_title = match (target_kind, all_trashed, all_deleted) {
            (SelectionTargetKind::Directory, true, _) => "Trash Folder",
            (SelectionTargetKind::Directory, false, _) => "Discard Changes",
            (SelectionTargetKind::File, true, _) => "Trash File",
            (SelectionTargetKind::File, _, true) => "Restore File",
            (SelectionTargetKind::File, _, _) => "Discard Changes",
            (SelectionTargetKind::Multiple, true, _) => &format!("Trash {file_count} {file_label}"),
            (SelectionTargetKind::Multiple, _, true) => {
                &format!("Restore {file_count} {file_label}")
            }
            (SelectionTargetKind::Multiple, _, _) => {
                &format!("Discard Changes to {file_count} {file_label}")
            }
        };
        let is_bulk = matches!(target_kind, SelectionTargetKind::Multiple);
        let is_file_or_bulk = !matches!(target_kind, SelectionTargetKind::Directory);
        let has_tracked = !all_created;
        let plural = file_count > 1;
        let titles = EntryMenuTitles::new(file_count);
        ContextMenu::build(window, cx, |context_menu, _, cx| {
            context_menu
                .parent_key_context(Self::list_key_context(GitPanelTab::Changes, cx))
                .context(self.list_focus_handle.clone())
                .action(stage_title, ToggleStaged.boxed_clone())
                .action(restore_title, RestoreFile::default().boxed_clone())
                .separator()
                .action("Unstaged Changes", ViewUnstagedChanges.boxed_clone())
                .action("Staged Changes", ViewStagedChanges.boxed_clone())
                .separator()
                .action(titles.copy_path, CopyPath.boxed_clone())
                .action(titles.copy_relative_path, CopyRelativePath.boxed_clone())
                .separator()
                .action_disabled_when(
                    !all_created,
                    if is_bulk && plural {
                        "Add Files to .gitignore"
                    } else {
                        "Add to .gitignore"
                    },
                    git::AddToGitignore.boxed_clone(),
                )
                .action_disabled_when(
                    !all_created,
                    if is_bulk && plural {
                        "Add Files to .git/info/exclude"
                    } else {
                        "Add to .git/info/exclude"
                    },
                    git::AddToGitInfoExclude.boxed_clone(),
                )
                .when(is_file_or_bulk, |context_menu| {
                    context_menu
                        .separator()
                        .action(titles.open_diff, menu::Confirm.boxed_clone())
                        .action(titles.open_file_diff, menu::SecondaryConfirm.boxed_clone())
                        .action(titles.view_file, ViewFile.boxed_clone())
                })
                .when(is_file_or_bulk && has_tracked, |context_menu| {
                    context_menu
                        .separator()
                        .action(titles.view_file_history, Box::new(git::FileHistory))
                })
        })
    }

    fn deploy_entry_context_menu(
        &mut self,
        position: Point<Pixels>,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.row_is_marked(ix) {
            self.clear_marks();
        }

        self.selected_entry = Some(ix);

        let Some(target_kind) = self.selection_target_kind() else {
            return;
        };

        let entries = self.effective_status_entries();

        if entries.is_empty() {
            return;
        }

        if self.is_branch_mode() {
            let has_history = entries.iter().any(|entry| self.has_file_history(entry));
            self.set_context_menu(
                self.build_branch_context_menu(entries.len(), target_kind, has_history, window, cx),
                position,
                None,
                window,
                cx,
            );
            return;
        }

        let all_created = entries.iter().all(|entry| entry.status.is_created());
        let all_deleted = entries.iter().all(|entry| entry.status.is_deleted());
        let will_unstage = self.should_unstage(target_kind, &entries, cx);
        let discard_targets = self.discard_targets();
        let all_trashed = discard_targets.iter().all(DiscardTarget::is_trashed);

        self.set_context_menu(
            self.build_context_menu(
                will_unstage,
                all_created,
                all_trashed,
                all_deleted,
                entries.len(),
                target_kind,
                window,
                cx,
            ),
            position,
            None,
            window,
            cx,
        );
    }

    fn deploy_panel_context_menu(
        &mut self,
        position: Point<Pixels>,
        target_entry_index: Option<usize>,
        include_copy_paths: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Every action in this menu acts on uncommitted changes, which the
        // branch list doesn't show.
        if self.is_branch_mode() {
            return;
        }
        let has_stash_items = self.stash_entries.entries.len() > 0;
        let has_tracked_changes = self.has_tracked_changes();
        let has_staged_changes = self.has_staged_changes();
        let has_unstaged_changes = self.has_unstaged_changes();
        let has_new_changes = self.new_count > 0;
        let has_untracked_files = self.has_untracked_files();
        let has_staged_tracked_changes = target_entry_index
            .and_then(|entry_index| self.directory_descendants(entry_index))
            .map_or_else(
                || self.has_staged_tracked_changes(),
                |entries| Self::contains_staged_tracked_entry(entries),
            );

        let context_menu = git_panel_context_menu(
            has_tracked_changes,
            has_staged_tracked_changes,
            has_staged_changes,
            has_unstaged_changes,
            has_new_changes,
            has_untracked_files,
            has_stash_items,
            GitPanelSettings::get_global(cx).group_by,
            include_copy_paths,
            self.list_focus_handle.clone(),
            window,
            cx,
        );

        self.set_context_menu(context_menu, position, target_entry_index, window, cx);
    }

    fn set_context_menu(
        &mut self,
        context_menu: Entity<ContextMenu>,
        position: Point<Pixels>,
        target_entry_index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus_handle = context_menu.focus_handle(cx);
        window.defer(cx, move |window, cx| {
            window.focus(&focus_handle, cx);
        });

        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                if this.context_menu.as_ref().is_some_and(|context_menu| {
                    context_menu
                        .menu
                        .focus_handle(cx)
                        .contains_focused(window, cx)
                }) {
                    this.activation_focus_handle(cx).focus(window, cx);
                }
                this.context_menu.take();
                cx.notify();
            },
        );
        self.context_menu = Some(GitPanelContextMenu {
            menu: context_menu,
            position,
            target_entry_index,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn render_status_entry(
        &self,
        ix: usize,
        entry: &GitStatusEntry,
        depth: usize,
        has_write_access: bool,
        show_checkbox: bool,
        repo: &Repository,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let settings = GitPanelSettings::get_global(cx);
        let tree_view = settings.tree_view;
        let path_style = self.project.read(cx).path_style(cx);
        let git_path_style = ProjectSettings::get_global(cx).git.path_style;
        let display_name = entry.display_name(path_style);

        let selected = self.selected_entry == Some(ix);
        let marked = self.row_is_marked(ix);
        let status_style = settings.status_style;
        let status = entry.status;
        let file_icon = if settings.file_icons {
            FileIcons::get_icon(entry.repo_path.as_std_path(), cx)
        } else {
            None
        };

        let has_conflict = status.is_conflicted();
        let is_modified = status.is_modified();
        let is_deleted = status.is_deleted();
        let is_created = status.is_created();

        let label_color = if status_style == StatusStyle::LabelColor {
            if has_conflict {
                Color::VersionControlConflict
            } else if is_created {
                Color::VersionControlAdded
            } else if is_modified {
                Color::VersionControlModified
            } else if is_deleted {
                // We don't want a bunch of red labels in the list
                Color::Disabled
            } else {
                Color::VersionControlAdded
            }
        } else {
            Color::Default
        };

        let path_color = if status.is_deleted() {
            Color::Disabled
        } else {
            Color::Muted
        };

        let id: ElementId = ElementId::Name(format!("entry_{}_{}", display_name, ix).into());
        let checkbox_wrapper_id: ElementId =
            ElementId::Name(format!("entry_{}_{}_checkbox_wrapper", display_name, ix).into());
        let checkbox_id: ElementId =
            ElementId::Name(format!("entry_{}_{}_checkbox", display_name, ix).into());

        let stage_status = GitPanel::stage_status_for_entry(entry, &repo);
        let stage_intent = self.stage_intent_for_entry_index(ix);
        let resolved_conflict = self.is_resolved_conflict(ix, cx);
        let toggle_state = stage_intent.checkbox_state(|| {
            if self.show_placeholders && !self.has_staged_changes() && !entry.status.is_created() {
                ToggleState::Selected
            } else {
                match stage_status {
                    StageStatus::Staged => ToggleState::Selected,
                    StageStatus::Unstaged => ToggleState::Unselected,
                    StageStatus::PartiallyStaged => ToggleState::Indeterminate,
                }
            }
        });

        let handle = cx.weak_entity();

        let selected_bg_alpha = 0.08;
        let marked_bg_alpha = 0.12;
        let state_opacity_step = 0.04;

        let info_color = cx.theme().status().info;

        let base_bg = match (selected, marked) {
            (true, true) => info_color.alpha(selected_bg_alpha + marked_bg_alpha),
            (true, false) => info_color.alpha(selected_bg_alpha),
            (false, true) => info_color.alpha(marked_bg_alpha),
            _ => cx.theme().colors().ghost_element_background,
        };

        let (hover_bg, active_bg) = if selected {
            (
                info_color.alpha(selected_bg_alpha + state_opacity_step),
                info_color.alpha(selected_bg_alpha + state_opacity_step * 2.0),
            )
        } else {
            (
                cx.theme().colors().ghost_element_hover,
                cx.theme().colors().ghost_element_active,
            )
        };

        let dragged_selection = self.dragged_selection(ix, entry, repo, cx);
        let dragged_icon = file_icon.clone();
        let dragged_filename: SharedString = display_name.clone().into();

        let folder_indicator = settings.folder_indicator;
        let name_row = h_flex()
            .min_w_0()
            .flex_1()
            .gap_1()
            .when(settings.file_icons, |this| {
                let icon = file_icon
                    .map(Icon::from_path)
                    .unwrap_or_else(|| Icon::new(IconName::File))
                    .size(IconSize::Small)
                    .color(Color::Muted);
                let reserves_chevron_slot =
                    tree_view && folder_indicator.shows_chevron() && folder_indicator.shows_icon();
                if reserves_chevron_slot {
                    this.child(
                        h_flex()
                            .flex_none()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .size(IconSize::Small.rems())
                                    .invisible()
                                    .flex_none(),
                            )
                            .child(icon),
                    )
                } else {
                    this.child(icon)
                }
            })
            .when(status_style != StatusStyle::LabelColor, |el| {
                el.child(git_status_icon(status))
            })
            .map(|this| {
                if tree_view {
                    this.pl(px(depth as f32 * TREE_INDENT)).child(
                        self.entry_label(display_name, label_color)
                            .when(status.is_deleted(), Label::strikethrough)
                            .truncate(),
                    )
                } else {
                    this.child(self.path_formatted(
                        entry.parent_dir(path_style),
                        path_color,
                        display_name,
                        label_color,
                        path_style,
                        git_path_style,
                        status.is_deleted(),
                    ))
                }
            });

        let id_for_diff_stat = id.clone();

        h_flex()
            .id(id)
            .h(self.list_item_height())
            .w_full()
            .pl_2p5()
            .pr_1()
            .gap_1p5()
            .border_1()
            .border_r_2()
            .when(selected && self.is_list_focused(window), |el| {
                el.border_color(cx.theme().colors().panel_focused_border)
            })
            .bg(base_bg)
            .hover(|s| s.bg(hover_bg))
            .active(|s| s.bg(active_bg))
            .child(
                h_flex()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(name_row),
            )
            .when(GitPanelSettings::get_global(cx).diff_stats, |el| {
                el.when_some(entry.diff_stat, move |this, stat| {
                    let id = format!("diff-stat-{}", id_for_diff_stat);
                    this.child(ui::DiffStat::new(
                        id,
                        stat.added as usize,
                        stat.deleted as usize,
                    ))
                })
            })
            .when(show_checkbox, |this| {
                this.child(
                    div()
                        .id(checkbox_wrapper_id)
                        .flex_none()
                        .occlude()
                        .cursor_pointer()
                        .child(
                            Checkbox::new(checkbox_id, toggle_state)
                                .fill()
                                .elevation(ElevationIndex::Surface)
                                .disabled(!has_write_access || resolved_conflict)
                                .on_click_ext({
                                    let entry = entry.clone();
                                    let this = cx.weak_entity();
                                    move |_, click, window, cx| {
                                        this.update(cx, |this, cx| {
                                            if !has_write_access || resolved_conflict {
                                                return;
                                            }
                                            if click.modifiers().shift {
                                                this.stage_bulk(
                                                    ix,
                                                    stage_intent != StageIntent::Unstage,
                                                    cx,
                                                );
                                            } else {
                                                let list_entry = if GitPanelSettings::get_global(cx)
                                                    .tree_view
                                                {
                                                    GitListEntry::TreeStatus(GitTreeStatusEntry {
                                                        entry: entry.clone(),
                                                        depth,
                                                    })
                                                } else {
                                                    GitListEntry::Status(entry.clone())
                                                };
                                                this.toggle_staged_for_entry(
                                                    &list_entry,
                                                    stage_intent,
                                                    window,
                                                    cx,
                                                );
                                            }
                                            cx.stop_propagation();
                                        })
                                        .ok();
                                    }
                                })
                                .tooltip(move |_window, cx| {
                                    if resolved_conflict {
                                        Tooltip::simple("Conflict marked as resolved", cx)
                                    } else {
                                        let action = stage_intent.label(|| stage_status);
                                        Tooltip::for_action(action, &ToggleStaged, cx)
                                    }
                                }),
                        ),
                )
            })
            .when_some(dragged_selection, |this, dragged_selection| {
                this.on_drag(dragged_selection, move |selection, click_offset, _, cx| {
                    cx.new(|_| DraggedGitEntryView {
                        icon: dragged_icon.clone(),
                        filename: dragged_filename.clone(),
                        entry_count: selection.items().count(),
                        click_offset,
                    })
                })
            })
            .on_click({
                cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.modifiers().shift {
                        let anchor_ix = this.selected_entry.unwrap_or(ix);
                        this.apply_range_gesture(anchor_ix, ix);
                        this.selected_entry = Some(ix);
                        cx.notify();
                    } else if event.modifiers().secondary(cx) {
                        this.toggle_mark(ix, cx);
                    } else {
                        this.clear_marks_and_select(ix, cx);
                        this.open_selected_entry_on_click(event.click_count() > 1, window, cx);
                    }
                })
            })
            .on_mouse_down(
                MouseButton::Right,
                move |event: &MouseDownEvent, window, cx| {
                    // why isn't this happening automatically? we are passing MouseButton::Right to `on_mouse_down`?
                    if event.button != MouseButton::Right {
                        return;
                    }

                    let Some(this) = handle.upgrade() else {
                        return;
                    };
                    this.update(cx, |this, cx| {
                        this.deploy_entry_context_menu(event.position, ix, window, cx);
                    });
                    cx.stop_propagation();
                },
            )
            .into_any_element()
    }

    fn render_directory_entry(
        &self,
        ix: usize,
        entry: &GitTreeDirEntry,
        has_write_access: bool,
        show_checkbox: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let selected = self.selected_entry == Some(ix);
        let marked = self.marked_directories.contains(&entry.key);
        let label_color = Color::Muted;
        let id: ElementId = ElementId::Name(format!("dir_{}_{}", entry.name, ix).into());
        let checkbox_id: ElementId =
            ElementId::Name(format!("dir_checkbox_{}_{}", entry.name, ix).into());
        let checkbox_wrapper_id: ElementId =
            ElementId::Name(format!("dir_checkbox_wrapper_{}_{}", entry.name, ix).into());

        let selected_bg_alpha = 0.08;
        let marked_bg_alpha = 0.12;
        let state_opacity_step = 0.04;

        let info_color = cx.theme().status().info;
        let colors = cx.theme().colors();

        let base_bg = match (selected, marked) {
            (true, true) => info_color.alpha(selected_bg_alpha + marked_bg_alpha),
            (true, false) => info_color.alpha(selected_bg_alpha),
            (false, true) => info_color.alpha(marked_bg_alpha),
            _ => colors.ghost_element_background,
        };

        let (hover_bg, active_bg) = if selected {
            (
                info_color.alpha(selected_bg_alpha + state_opacity_step),
                info_color.alpha(selected_bg_alpha + state_opacity_step * 2.0),
            )
        } else {
            (colors.ghost_element_hover, colors.ghost_element_active)
        };

        let settings = GitPanelSettings::get_global(cx);
        let folder_indicator = settings.folder_indicator;
        let folder_indicators = FileIcons::get_folder_indicators(
            folder_indicator,
            entry.expanded,
            entry.key.path.as_std_path(),
            cx,
        );
        let fallback_chevron = if entry.expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        let fallback_folder_icon = if entry.expanded {
            IconName::FolderOpen
        } else {
            IconName::Folder
        };

        let stage_status = if let Some(repo) = &self.active_repository {
            self.stage_status_for_directory(entry, repo.read(cx))
        } else {
            util::debug_panic!(
                "Won't have entries to render without an active repository in Git Panel"
            );
            StageStatus::PartiallyStaged
        };

        let stage_intent = StageIntent::for_section(entry.key.section);
        let resolved_conflict = self.is_resolved_conflict(ix, cx);
        let toggle_state = stage_intent.checkbox_state(|| match stage_status {
            StageStatus::Staged => ToggleState::Selected,
            StageStatus::Unstaged => ToggleState::Unselected,
            StageStatus::PartiallyStaged => ToggleState::Indeterminate,
        });

        let name_row = h_flex()
            .min_w_0()
            .gap_1()
            .pl(px(entry.depth as f32 * TREE_INDENT))
            .child(h_flex().flex_none().gap_0p5().children({
                let render_indicator = |themed: Option<SharedString>, fallback: IconName| {
                    themed
                        .map(Icon::from_path)
                        .unwrap_or_else(|| Icon::new(fallback))
                        .size(IconSize::Small)
                        .color(Color::Muted)
                };

                let mut indicators = Vec::new();
                if folder_indicator.shows_chevron() {
                    indicators.push(render_indicator(
                        folder_indicators.chevron,
                        fallback_chevron,
                    ));
                }
                if folder_indicator.shows_icon() {
                    indicators.push(render_indicator(
                        folder_indicators.icon,
                        fallback_folder_icon,
                    ));
                }
                indicators
            }))
            .child(self.entry_label(entry.name.clone(), label_color).truncate());
        h_flex()
            .id(id)
            .h(self.list_item_height())
            .min_w_0()
            .w_full()
            .pl_2p5()
            .pr_1()
            .gap_1p5()
            .justify_between()
            .border_1()
            .border_r_2()
            .when(selected && self.is_list_focused(window), |el| {
                el.border_color(cx.theme().colors().panel_focused_border)
            })
            .bg(base_bg)
            .hover(|s| s.bg(hover_bg))
            .active(|s| s.bg(active_bg))
            .child(name_row)
            .when(show_checkbox, |this| {
                this.child(
                    div()
                        .id(checkbox_wrapper_id)
                        .flex_none()
                        .occlude()
                        .cursor_pointer()
                        .child(
                            Checkbox::new(checkbox_id, toggle_state)
                                .disabled(!has_write_access || resolved_conflict)
                                .fill()
                                .elevation(ElevationIndex::Surface)
                                .on_click({
                                    let entry = entry.clone();
                                    let this = cx.weak_entity();
                                    move |_, window, cx| {
                                        this.update(cx, |this, cx| {
                                            if !has_write_access || resolved_conflict {
                                                return;
                                            }
                                            this.toggle_staged_for_entry(
                                                &GitListEntry::Directory(entry.clone()),
                                                stage_intent,
                                                window,
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        })
                                        .ok();
                                    }
                                })
                                .tooltip(move |_window, cx| {
                                    if resolved_conflict {
                                        Tooltip::simple("Conflicts marked as resolved", cx)
                                    } else {
                                        let action = stage_intent.label(|| stage_status);
                                        Tooltip::simple(format!("{action} Folder"), cx)
                                    }
                                }),
                        ),
                )
            })
            .on_click({
                let key = entry.key.clone();
                cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.modifiers().shift {
                        let anchor_ix = this.selected_entry.unwrap_or(ix);
                        this.apply_range_gesture(anchor_ix, ix);
                        this.selected_entry = Some(ix);
                        cx.notify();
                    } else if event.modifiers().secondary(cx) {
                        this.toggle_mark(ix, cx);
                    } else {
                        this.clear_marks();
                        this.selected_entry = Some(ix);
                        this.toggle_directory(&key, window, cx);
                    }
                })
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.deploy_entry_context_menu(event.position, ix, window, cx);
                }),
            )
            .into_any_element()
    }

    fn path_formatted(
        &self,
        directory: Option<String>,
        path_color: Color,
        file_name: String,
        label_color: Color,
        path_style: PathStyle,
        git_path_style: GitPathStyle,
        strikethrough: bool,
    ) -> Div {
        let file_name_first = git_path_style == GitPathStyle::FileNameFirst;
        let file_path_first = git_path_style == GitPathStyle::FilePathFirst;

        let file_name = format!("{} ", file_name);

        h_flex()
            .min_w_0()
            .overflow_hidden()
            .when(file_path_first, |this| this.flex_row_reverse())
            .child(
                div().flex_none().child(
                    self.entry_label(file_name, label_color)
                        .when(strikethrough, Label::strikethrough),
                ),
            )
            .when_some(directory, |this, dir| {
                let path_name = if file_name_first {
                    dir
                } else {
                    format!("{dir}{}", path_style.primary_separator())
                };

                this.child(
                    self.entry_label(path_name, path_color)
                        .truncate_start()
                        .when(strikethrough, Label::strikethrough),
                )
            })
    }

    fn has_write_access(&self, cx: &App) -> bool {
        !self.project.read(cx).is_read_only(cx)
    }

    pub fn load_commit_template(
        &self,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Option<GitCommitTemplate>>> {
        let Some(repo) = self.active_repository.clone() else {
            return Task::ready(Err(anyhow::anyhow!("no active repo")));
        };
        repo.update(cx, |repo, cx| {
            let rx = repo.load_commit_template_text();
            cx.background_spawn(async move { rx.await.unwrap_or(Ok(None)) })
        })
    }

    pub fn amend_pending(&self) -> bool {
        self.amend_pending
    }

    /// Sets the pending amend state, ensuring that the original commit message
    /// is either saved, when `value` is `true` and there's no pending amend, or
    /// restored, when `value` is `false` and there's a pending amend.
    pub fn set_amend_pending(&mut self, value: bool, cx: &mut Context<Self>) {
        if value && !self.amend_pending {
            self.cancel_editor_history(cx);
            let current_message = self.commit_message_buffer(cx).read(cx).text();
            self.original_commit_message = if current_message.trim().is_empty() {
                None
            } else {
                Some(current_message)
            };
        } else if !value && self.amend_pending {
            let message = self.original_commit_message.take().unwrap_or_default();
            self.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, message)], None, cx);
            });
        }

        self.amend_pending = value;
        self.serialize(cx);
        cx.notify();
    }

    pub fn signoff_enabled(&self) -> bool {
        self.signoff_enabled
    }

    pub fn skip_hooks_enabled(&self) -> bool {
        self.skip_hooks_enabled
    }

    fn set_skip_hooks_enabled(&mut self, value: bool, cx: &mut Context<Self>) {
        if self.skip_hooks_enabled != value {
            self.skip_hooks_enabled = value;
            cx.notify();
        }
    }

    pub fn toggle_skip_hooks(
        &mut self,
        _: &SkipHooks,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_skip_hooks_enabled(!self.skip_hooks_enabled, cx);
    }

    pub fn set_signoff_enabled(&mut self, value: bool, cx: &mut Context<Self>) {
        self.signoff_enabled = value;
        self.serialize(cx);
        cx.notify();
    }

    pub fn toggle_signoff_enabled(
        &mut self,
        _: &Signoff,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_signoff_enabled(!self.signoff_enabled, cx);
    }

    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        let serialized_panel = match workspace
            .read_with(&cx, |workspace, cx| {
                Self::serialization_key(workspace).map(|key| (key, KeyValueStore::global(cx)))
            })
            .ok()
            .flatten()
        {
            Some((serialization_key, kvp)) => cx
                .background_spawn(async move { kvp.read_kvp(&serialization_key) })
                .await
                .context("loading git panel")
                .log_err()
                .flatten()
                .map(|panel| serde_json::from_str::<SerializedGitPanel>(&panel))
                .transpose()
                .log_err()
                .flatten(),
            None => None,
        };

        workspace.update_in(&mut cx, |workspace, window, cx| {
            GitPanel::new_with_serialized_panel(workspace, serialized_panel, window, cx)
        })
    }

    fn stage_bulk(&mut self, mut index: usize, stage: bool, cx: &mut Context<'_, Self>) {
        let Some(op) = self.bulk_staging.as_ref() else {
            return;
        };
        let Some(mut anchor_index) = self.entry_by_path(&op.anchor) else {
            return;
        };
        // Only a staged anchor survives the next entries refresh, so there's no
        // point re-anchoring on the entry we're about to unstage.
        if stage
            && let Some(entry) = self.entries.get(index)
            && let Some(entry) = entry.status_entry()
        {
            self.set_bulk_staging_anchor(entry.repo_path.clone(), cx);
        }
        if index < anchor_index {
            std::mem::swap(&mut index, &mut anchor_index);
        }
        let Some(repo) = self.active_repository.clone() else {
            return;
        };
        let repo = repo.read(cx);
        // Conflicts only change staging via their own explicit controls; a
        // range sweep must neither mark them resolved nor un-resolve them.
        let entries = self
            .entries
            .get(anchor_index..=index)
            .unwrap_or_default()
            .iter()
            .filter_map(|entry| entry.status_entry().cloned())
            .filter(|entry| !repo.had_conflict_on_last_merge_head_change(&entry.repo_path))
            .collect::<Vec<_>>();
        self.change_file_stage(stage, entries, cx);
    }

    fn set_bulk_staging_anchor(&mut self, path: RepoPath, cx: &mut Context<'_, GitPanel>) {
        let Some(repo) = self.active_repository.as_ref() else {
            return;
        };
        self.bulk_staging = Some(BulkStaging {
            repo_id: repo.read(cx).id,
            anchor: path,
        });
    }

    pub(crate) fn toggle_amend_pending(&mut self, cx: &mut Context<Self>) {
        self.set_amend_pending(!self.amend_pending, cx);
        if self.amend_pending {
            self.load_last_commit_message(cx);
        }
    }
}

enum GenerateCommitMessageConfigurationTooltip {
    ConfigureProvider,
    SavedModelUnavailable,
}

impl GenerateCommitMessageConfigurationTooltip {
    fn new(cx: &App) -> Self {
        let registry = LanguageModelRegistry::read_global(cx);
        if registry.commit_message_model(cx).is_some() {
            return Self::ConfigureProvider;
        }
        let Some(agent) = SettingsStore::global(cx)
            .raw_user_settings()
            .and_then(|settings| settings.content.agent.as_ref())
        else {
            return Self::ConfigureProvider;
        };

        let mut saved_model_unavailable = false;
        for selection in [
            agent.commit_message_model.as_ref(),
            agent.default_model.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            let provider_id =
                language_model::LanguageModelProviderId(selection.provider.0.clone().into());
            let Some(provider) = registry.provider(&provider_id) else {
                return Self::ConfigureProvider;
            };
            if !provider.is_authenticated(cx) {
                return Self::ConfigureProvider;
            }
            saved_model_unavailable |= !provider
                .provided_models(cx)
                .iter()
                .any(|model| model.id().0.as_ref() == selection.model.as_str());
        }

        if saved_model_unavailable {
            Self::SavedModelUnavailable
        } else {
            Self::ConfigureProvider
        }
    }
}

impl Render for GenerateCommitMessageConfigurationTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let description = match self {
            Self::ConfigureProvider => "Configure an LLM provider to generate commit messages.",
            Self::SavedModelUnavailable => {
                "Your saved model is unavailable. Choose another model in the Agent panel."
            }
        };
        ui::tooltip_container(cx, move |container, _cx| {
            container.gap_1p5().child(Label::new(description)).child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("configure-commit-message-provider", "Configure Provider")
                            .style(ButtonStyle::Filled)
                            .layer(ElevationIndex::ModalSurface)
                            .label_size(LabelSize::Small)
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    zed_actions::OpenSettingsAt {
                                        path: "llm_providers".to_string(),
                                        target: None,
                                    }
                                    .boxed_clone(),
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new("llm-provider-docs", "See Docs")
                            .style(ButtonStyle::OutlinedGhost)
                            .end_icon(
                                Icon::new(IconName::ArrowUpRight)
                                    .color(Color::Muted)
                                    .size(IconSize::Small),
                            )
                            .label_size(LabelSize::Small)
                            .on_click(move |_, _, cx| {
                                cx.open_url(&zed_urls::llm_provider_docs(cx))
                            }),
                    ),
            )
        })
    }
}

impl GitPanel {
    pub fn selected_file_history_target(&self) -> Option<(Entity<Repository>, RepoPath)> {
        let entry = self.get_selected_entry()?.status_entry()?;
        let repository = self.active_repository.clone()?;
        if !self.has_file_history(entry) {
            return None;
        }
        Some((repository, entry.repo_path.clone()))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl GitPanel {
    pub fn new_test(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        Self::new(workspace, window, cx)
    }

    pub fn commit_history_shas(&self) -> Vec<Oid> {
        self.commit_history_entries()
            .iter()
            .map(|entry| entry.sha)
            .collect()
    }

    pub fn active_repository(&self) -> Option<&Entity<Repository>> {
        self.active_repository.as_ref()
    }
}

impl Render for GitPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let project = self.project.read(cx);
        let has_entries = !self.entries.is_empty();
        let has_write_access = self.has_write_access(cx);
        // Branch rows are read-only, so actions on the selected rows only
        // apply to the uncommitted list.
        let can_stage_rows =
            has_write_access && !project.is_read_only(cx) && !self.is_branch_mode();

        #[cfg(feature = "call")]
        let has_co_authors = self
            .workspace
            .upgrade()
            .and_then(|_workspace| {
                call::ActiveCall::try_global(cx).and_then(|call| call.read(cx).room().cloned())
            })
            .is_some_and(|room| {
                self.load_local_committer(cx);
                let room = room.read(cx);
                room.remote_participants()
                    .values()
                    .any(|remote_participant| remote_participant.can_write())
            });
        #[cfg(not(feature = "call"))]
        let has_co_authors = false;

        v_flex()
            .id("git_panel")
            .key_context(self.dispatch_context(window, cx))
            .track_focus(&self.focus_handle)
            .capture_action(
                cx.listener(|panel, _: &zed_actions::editor::MoveUp, window, cx| {
                    panel.on_commit_history_navigation(true, window, cx);
                }),
            )
            .capture_action(
                cx.listener(|panel, _: &zed_actions::editor::MoveDown, window, cx| {
                    panel.on_commit_history_navigation(false, window, cx);
                }),
            )
            .on_action(
                cx.listener(|panel, _: &PrevCommitEditorHistoryEntry, window, cx| {
                    panel.on_commit_history_navigation(true, window, cx);
                }),
            )
            .on_action(
                cx.listener(|panel, _: &NextCommitEditorHistoryEntry, window, cx| {
                    panel.on_commit_history_navigation(false, window, cx);
                }),
            )
            .when(has_write_access && !project.is_read_only(cx), |this| {
                this.on_action(cx.listener(GitPanel::on_commit))
                    .on_action(cx.listener(GitPanel::toggle_skip_hooks))
                    .on_action(cx.listener(GitPanel::on_amend))
                    .on_action(cx.listener(GitPanel::toggle_signoff_enabled))
                    .on_action(cx.listener(Self::stage_all))
                    .on_action(cx.listener(Self::unstage_all))
                    .on_action(cx.listener(Self::restore_tracked_files))
                    .on_action(cx.listener(Self::clean_all))
                    .on_action(cx.listener(Self::generate_commit_message_action))
                    .on_action(cx.listener(Self::stash_all))
                    .on_action(cx.listener(Self::stash_tracked))
                    .on_action(cx.listener(Self::stash_staged))
                    .on_action(cx.listener(Self::stash_pop))
            })
            .when(can_stage_rows, |this| {
                this.on_action(cx.listener(Self::toggle_staged_for_selected))
                    .on_action(cx.listener(Self::stage_range))
                    .on_action(cx.listener(Self::stage_selected))
                    .on_action(cx.listener(Self::unstage_selected))
                    .on_action(cx.listener(Self::stage_section))
                    .on_action(cx.listener(Self::unstage_section))
                    .on_action(cx.listener(Self::revert_selected))
                    .on_action(cx.listener(Self::add_to_gitignore))
                    .on_action(cx.listener(Self::add_to_git_info_exclude))
            })
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::collapse_selected_entry))
            .on_action(cx.listener(Self::expand_selected_entry))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::first_entry))
            .on_action(cx.listener(Self::next_entry))
            .on_action(cx.listener(Self::previous_entry))
            .on_action(cx.listener(Self::last_entry))
            .on_action(cx.listener(Self::close_panel))
            .on_action(cx.listener(Self::open_diff))
            .on_action(cx.listener(Self::open_solo_diff))
            .on_action(cx.listener(Self::view_file))
            .on_action(cx.listener(Self::view_file_history))
            .on_action(cx.listener(Self::copy_path))
            .on_action(cx.listener(Self::copy_relative_path))
            .on_action(cx.listener(Self::view_unstaged_changes))
            .on_action(cx.listener(Self::view_staged_changes))
            .on_action(cx.listener(Self::focus_changes_list))
            .on_action(cx.listener(Self::focus_editor))
            .on_action(cx.listener(Self::expand_commit_editor))
            .on_action(cx.listener(Self::toggle_commit_editor))
            .when(has_write_access && has_co_authors, |git_panel| {
                git_panel.on_action(cx.listener(Self::toggle_fill_co_authors))
            })
            .on_action(cx.listener(Self::set_sort_by_path))
            .on_action(cx.listener(Self::set_sort_by_name))
            .on_action(cx.listener(Self::set_group_by_none))
            .on_action(cx.listener(Self::set_group_by_status))
            .on_action(cx.listener(Self::set_group_by_staging))
            .on_action(cx.listener(Self::toggle_tree_view))
            .on_action(cx.listener(Self::increase_font_size))
            .on_action(cx.listener(Self::decrease_font_size))
            .on_action(cx.listener(Self::reset_font_size))
            .on_action(cx.listener(Self::activate_changes_tab))
            .on_action(cx.listener(Self::activate_history_tab))
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .child(
                v_flex()
                    .size_full()
                    .child(self.render_tab_bar(cx))
                    .map(|this| match self.active_tab {
                        GitPanelTab::Changes => this
                            .children(self.render_changes_header(window, cx))
                            .when(!self.commit_editor_layout.is_expanded(), |this| {
                                this.map(|this| {
                                    if let Some(repo) = self.active_repository.clone()
                                        && has_entries
                                    {
                                        this.child(self.render_entries(
                                            has_write_access,
                                            repo,
                                            window,
                                            cx,
                                        ))
                                    } else {
                                        this.child(self.render_empty_state(cx).into_any_element())
                                    }
                                })
                            })
                            .when(self.commit_editor_layout.is_expanded(), |this| {
                                this.child(
                                    div()
                                        .id("git-panel-list-context")
                                        .size_0()
                                        .key_context(self.list_dispatch_context(cx))
                                        .track_focus(&self.list_focus_handle),
                                )
                            })
                            .children(self.render_footer(window, cx))
                            .when(self.amend_pending, |this| {
                                this.child(self.render_pending_amend(cx))
                            })
                            .when(!self.amend_pending, |this| {
                                this.children(self.render_previous_commit(window, cx))
                            }),
                        GitPanelTab::History => this.child(self.render_history_tab(window, cx)),
                    })
                    .into_any_element(),
            )
            .children(self.context_menu.as_ref().map(|context_menu| {
                deferred(
                    anchored()
                        .position(context_menu.position)
                        .anchor(Anchor::TopLeft)
                        .child(context_menu.menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Focusable for GitPanel {
    fn focus_handle(&self, _cx: &App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<Event> for GitPanel {}

impl EventEmitter<PanelEvent> for GitPanel {}

pub(crate) struct GitPanelAddon {
    pub(crate) workspace: WeakEntity<Workspace>,
}

impl editor::Addon for GitPanelAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn render_buffer_header_controls(
        &self,
        _excerpt_info: &ExcerptBoundaryInfo,
        buffer: &language::BufferSnapshot,
        window: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let file = buffer.file()?;
        let git_panel = self.workspace.upgrade()?.read(cx).panel::<GitPanel>(cx)?;

        git_panel
            .read(cx)
            .render_buffer_header_controls(&git_panel, file, window, cx)
    }
}

impl Panel for GitPanel {
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        let focus_commit_editor = match self.commit_editor_layout {
            CommitEditorLayout::Collapsed => false,
            CommitEditorLayout::Expanded => true,
            CommitEditorLayout::Embedded => self.entries.is_empty(),
        };
        if self.active_tab == GitPanelTab::Changes
            && self.active_repository.is_some()
            && focus_commit_editor
        {
            self.commit_editor.focus_handle(cx)
        } else if self.active_tab == GitPanelTab::Changes && self.active_repository.is_none() {
            self.focus_handle.clone()
        } else {
            self.list_focus_handle.clone()
        }
    }

    fn persistent_name() -> &'static str {
        "GitPanel"
    }

    fn panel_key() -> &'static str {
        GIT_PANEL_KEY
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        GitPanelSettings::get_global(cx).dock
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings.git_panel.get_or_insert_default().dock = Some(position.into())
        });
    }

    fn default_size(&self, _: &Window, cx: &App) -> Pixels {
        GitPanelSettings::get_global(cx).default_width
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<ui::IconName> {
        GitPanelSettings::get_global(cx)
            .button
            .then_some(ui::IconName::GitBranch)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Git Panel")
    }

    fn icon_label(&self, _: &Window, cx: &App) -> Option<String> {
        if !GitPanelSettings::get_global(cx).show_count_badge {
            return None;
        }
        let total = self.changes_count;
        (total > 0).then(|| total.to_string())
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn starts_open(&self, _: &Window, cx: &App) -> bool {
        GitPanelSettings::get_global(cx).starts_open
    }

    fn activation_priority(&self) -> u32 {
        3
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.git_panel.get_or_insert_default().button = Some(false);
        }))
    }
}

pub fn panel_editor_container(_window: &mut Window, cx: &mut App) -> Div {
    v_flex()
        .size_full()
        .bg(cx.theme().colors().editor_background)
}

pub(crate) fn git_commit_editor_style(font_size: gpui::Pixels, cx: &App) -> EditorStyle {
    let settings = ThemeSettings::get_global(cx);

    EditorStyle {
        background: cx.theme().colors().editor_background,
        local_player: cx.theme().players().local(),
        text: TextStyle {
            color: cx.theme().colors().text,
            font_family: settings.buffer_font.family.clone(),
            font_fallbacks: settings.buffer_font.fallbacks.clone(),
            font_features: settings.buffer_font.features.clone(),
            font_size: AbsoluteLength::from(font_size),
            font_weight: settings.buffer_font.weight,
            line_height: (font_size * settings.buffer_line_height.value()).into(),
            ..Default::default()
        },
        syntax: cx.theme().syntax().clone(),
        ..Default::default()
    }
}

struct GitPanelMessageTooltip {
    commit_tooltip: Option<Entity<CommitTooltip>>,
}

impl GitPanelMessageTooltip {
    fn new(
        git_panel: Entity<GitPanel>,
        sha: SharedString,
        repository: Entity<Repository>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let remote_url = repository.read(cx).default_remote_url();
        cx.new(|cx| {
            cx.spawn_in(window, async move |this, cx| {
                let (details, workspace) = git_panel.update(cx, |git_panel, cx| {
                    (
                        git_panel.load_commit_details(sha.to_string(), cx),
                        git_panel.workspace.clone(),
                    )
                });
                let details = details.await?;
                let provider_registry = cx
                    .update(|_, app| GitHostingProviderRegistry::default_global(app))
                    .ok();

                let commit_details = crate::commit_tooltip::CommitDetails {
                    sha: details.sha.clone(),
                    author_name: details.author_name.clone(),
                    author_email: details.author_email.clone(),
                    commit_time: OffsetDateTime::from_unix_timestamp(details.commit_timestamp)?,
                    message: Some(ParsedCommitMessage::parse(
                        details.sha.to_string(),
                        details.message.to_string(),
                        remote_url.as_deref(),
                        provider_registry,
                    )),
                    tag_names: Vec::new(),
                    boundary: false,
                };

                this.update(cx, |this: &mut GitPanelMessageTooltip, cx| {
                    this.commit_tooltip = Some(cx.new(move |cx| {
                        CommitTooltip::new(commit_details, repository, workspace, cx)
                    }));
                    cx.notify();
                })
            })
            .detach();

            Self {
                commit_tooltip: None,
            }
        })
    }
}

impl Render for GitPanelMessageTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(commit_tooltip) = &self.commit_tooltip {
            commit_tooltip.clone().into_any_element()
        } else {
            gpui::Empty.into_any_element()
        }
    }
}

#[derive(IntoElement, RegisterComponent)]
pub struct PanelRepoFooter {
    active_repository: SharedString,
    branch: Option<Branch>,
    head_commit: Option<CommitDetails>,

    // Getting a GitPanel in previews will be difficult.
    //
    // For now just take an option here, and we won't bind handlers to buttons in previews.
    git_panel: Option<Entity<GitPanel>>,
}

impl PanelRepoFooter {
    pub fn new(
        active_repository: SharedString,
        branch: Option<Branch>,
        head_commit: Option<CommitDetails>,
        git_panel: Option<Entity<GitPanel>>,
    ) -> Self {
        Self {
            active_repository,
            branch,
            head_commit,
            git_panel,
        }
    }

    pub fn new_preview(active_repository: SharedString, branch: Option<Branch>) -> Self {
        Self {
            active_repository,
            branch,
            head_commit: None,
            git_panel: None,
        }
    }
}

impl RenderOnce for PanelRepoFooter {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let project = self
            .git_panel
            .as_ref()
            .map(|panel| panel.read(cx).project.clone());

        let (workspace, repo) = self
            .git_panel
            .as_ref()
            .map(|panel| {
                let panel = panel.read(cx);
                (panel.workspace.clone(), panel.active_repository.clone())
            })
            .unzip();

        let single_repo = project
            .as_ref()
            .map(|project| project.read(cx).git_store().read(cx).repositories().len() == 1)
            .unwrap_or(true);

        const MAX_SHORT_SHA_LEN: usize = 8;
        let branch_name = self
            .branch
            .as_ref()
            .map(|branch| branch.name().to_owned())
            .or_else(|| {
                self.head_commit.as_ref().map(|commit| {
                    commit
                        .sha
                        .chars()
                        .take(MAX_SHORT_SHA_LEN)
                        .collect::<String>()
                })
            })
            .unwrap_or_else(|| " (no branch)".to_owned());
        let show_separator = self.branch.is_some() || self.head_commit.is_some();

        let active_repo_name = self.active_repository.clone();

        let repo_selector = PopoverMenu::new("repository-switcher")
            .menu({
                let project = project;
                move |window, cx| {
                    let project = project.clone()?;
                    Some(cx.new(|cx| RepositorySelector::new(project, rems(20.), window, cx)))
                }
            })
            .trigger_with_tooltip(
                Button::new("repo-selector", active_repo_name)
                    .size(ButtonSize::None)
                    .label_size(LabelSize::Small)
                    .truncate(true),
                move |_, cx| {
                    if single_repo {
                        cx.new(|_| Empty).into()
                    } else {
                        Tooltip::simple("Switch Active Repository", cx)
                    }
                },
            )
            .anchor(Anchor::BottomLeft)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(-2.0),
            })
            .into_any_element();

        let branch_selector_button = Button::new("branch-selector", branch_name)
            .size(ButtonSize::None)
            .label_size(LabelSize::Small)
            .truncate(true)
            .on_click(|_, window, cx| {
                window.dispatch_action(zed_actions::git::Switch.boxed_clone(), cx);
            });

        let branch_selector = PopoverMenu::new("popover-button")
            .menu(move |window, cx| {
                let workspace = workspace.clone()?;
                let repo = repo.clone().flatten();
                Some(branch_picker::popover(workspace, false, repo, window, cx))
            })
            .trigger_with_tooltip(
                branch_selector_button,
                Tooltip::for_action_title("Switch Branch", &zed_actions::git::Switch),
            )
            .anchor(Anchor::BottomLeft)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(-2.0),
            });

        h_flex()
            .w_full()
            .px_2()
            .py_1p5()
            .justify_between()
            .gap_1()
            .child(
                h_flex()
                    .flex_1()
                    .overflow_hidden()
                    .gap_px()
                    .child(Icon::new(IconName::GitBranch).size(IconSize::Small).color(
                        if single_repo {
                            Color::Disabled
                        } else {
                            Color::Muted
                        },
                    ))
                    .when(!single_repo, |this| {
                        this.child(div().child(repo_selector).min_w_0()).when(
                            show_separator,
                            |this| {
                                this.child(Label::new("/").size(LabelSize::Small).color(
                                    Color::Custom(cx.theme().colors().text_muted.opacity(0.4)),
                                ))
                            },
                        )
                    })
                    .child(div().child(branch_selector).min_w_0()),
            )
            .children(if let Some(git_panel) = self.git_panel {
                git_panel.update(cx, |git_panel, cx| {
                    git_panel.render_remote_button(
                        git_panel.list_focus_handle.clone(),
                        Some(git_panel.list_dispatch_context(cx)),
                        cx,
                    )
                })
            } else {
                None
            })
    }
}

impl Component for PanelRepoFooter {
    fn scope() -> ComponentScope {
        ComponentScope::VersionControl
    }

    fn description() -> &'static str {
        "The footer shown at the bottom of the git panel."
    }

    fn preview(_window: &mut Window, _cx: &mut App) -> AnyElement {
        let unknown_upstream = None;
        let no_remote_upstream = Some(UpstreamTracking::Gone);
        let ahead_of_upstream = Some(
            UpstreamTrackingStatus {
                ahead: 2,
                behind: 0,
            }
            .into(),
        );
        let behind_upstream = Some(
            UpstreamTrackingStatus {
                ahead: 0,
                behind: 2,
            }
            .into(),
        );
        let ahead_and_behind_upstream = Some(
            UpstreamTrackingStatus {
                ahead: 3,
                behind: 1,
            }
            .into(),
        );

        let not_ahead_or_behind_upstream = Some(
            UpstreamTrackingStatus {
                ahead: 0,
                behind: 0,
            }
            .into(),
        );

        fn branch(upstream: Option<UpstreamTracking>) -> Branch {
            Branch {
                is_head: true,
                ref_name: "some-branch".into(),
                upstream: upstream.map(|tracking| Upstream {
                    ref_name: "origin/some-branch".into(),
                    tracking,
                }),
                most_recent_commit: Some(CommitSummary {
                    sha: "abc123".into(),
                    subject: "Modify stuff".into(),
                    commit_timestamp: 1710932954,
                    author_name: "John Doe".into(),
                    has_parent: true,
                }),
            }
        }

        fn custom(branch_name: &str, upstream: Option<UpstreamTracking>) -> Branch {
            Branch {
                is_head: true,
                ref_name: branch_name.to_string().into(),
                upstream: upstream.map(|tracking| Upstream {
                    ref_name: format!("zed/{}", branch_name).into(),
                    tracking,
                }),
                most_recent_commit: Some(CommitSummary {
                    sha: "abc123".into(),
                    subject: "Modify stuff".into(),
                    commit_timestamp: 1710932954,
                    author_name: "John Doe".into(),
                    has_parent: true,
                }),
            }
        }

        fn active_repository(id: usize) -> SharedString {
            format!("repo-{}", id).into()
        }

        let example_width = px(340.);

        v_flex()
            .gap_6()
            .w_full()
            .flex_none()
            .children(vec![example_group_with_title(
                "Action Button States",
                vec![
                    single_example(
                        "No Branch",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(active_repository(1), None))
                            .into_any_element(),
                    ),
                    single_example(
                        "Remote status unknown",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                active_repository(2),
                                Some(branch(unknown_upstream)),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "No Remote Upstream",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                active_repository(3),
                                Some(branch(no_remote_upstream)),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Not Ahead or Behind",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                active_repository(4),
                                Some(branch(not_ahead_or_behind_upstream)),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Behind remote",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                active_repository(5),
                                Some(branch(behind_upstream)),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Ahead of remote",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                active_repository(6),
                                Some(branch(ahead_of_upstream)),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Ahead and behind remote",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                active_repository(7),
                                Some(branch(ahead_and_behind_upstream)),
                            ))
                            .into_any_element(),
                    ),
                ],
            )])
            .children(vec![example_group_with_title(
                "Labels",
                vec![
                    single_example(
                        "Short Branch & Repo",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                SharedString::from("zed"),
                                Some(custom("main", behind_upstream)),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Long Branch",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                SharedString::from("zed"),
                                Some(custom(
                                    "redesign-and-update-git-ui-list-entry-style",
                                    behind_upstream,
                                )),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Long Repo",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                SharedString::from("zed-industries-community-examples"),
                                Some(custom("gpui", ahead_of_upstream)),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Long Repo & Branch",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                SharedString::from("zed-industries-community-examples"),
                                Some(custom(
                                    "redesign-and-update-git-ui-list-entry-style",
                                    behind_upstream,
                                )),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Uppercase Repo",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                SharedString::from("LICENSES"),
                                Some(custom("main", ahead_of_upstream)),
                            ))
                            .into_any_element(),
                    ),
                    single_example(
                        "Uppercase Branch",
                        div()
                            .w(example_width)
                            .overflow_hidden()
                            .child(PanelRepoFooter::new_preview(
                                SharedString::from("zed"),
                                Some(custom("update-README", behind_upstream)),
                            ))
                            .into_any_element(),
                    ),
                ],
            )])
            .into_any_element()
    }
}

pub(crate) fn commit_title_exceeds_limit(title: &str, max_length: usize) -> bool {
    max_length > 0 && title.chars().count() > max_length
}

#[cfg(test)]
mod tests {
    use editor::SplittableEditor;
    use git::{
        repository::repo_path,
        status::{StatusCode, TrackedStatus, UnmergedStatus, UnmergedStatusCode},
    };
    use gpui::{Modifiers, TestAppContext, UpdateGlobal, VisualTestContext, px};
    use indoc::indoc;
    use project::FakeFs;
    use search::{BufferSearchBar, buffer_search::Deploy};
    use serde_json::json;
    use settings::SettingsStore;
    use std::any::TypeId;
    use theme::LoadThemes;
    use util::path;
    use util::rel_path::rel_path;

    use workspace::{
        ActivatePaneLeft, ActivatePaneRight, ItemHandle as _, MultiWorkspace, ToolbarItemEvent,
        ToolbarItemLocation, item::test::TestItem,
    };

    use super::*;

    fn init_test(cx: &mut gpui::TestAppContext) {
        zlog::init_test();

        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    #[gpui::test]
    fn test_commit_generation_hint_distinguishes_unavailable_saved_model(cx: &mut TestAppContext) {
        use language_model::{
            ZED_CLOUD_PROVIDER_ID, ZED_CLOUD_PROVIDER_NAME,
            fake_provider::FakeLanguageModelProvider,
        };

        init_test(cx);
        cx.update(|cx| {
            assert!(matches!(
                GenerateCommitMessageConfigurationTooltip::new(cx),
                GenerateCommitMessageConfigurationTooltip::ConfigureProvider,
            ));
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(
                    r#"{"agent":{"default_model":{"provider":"zed.dev","model":"claude-opus-4-6"}}}"#,
                    cx,
                ).unwrap();
            });
            assert!(matches!(
                GenerateCommitMessageConfigurationTooltip::new(cx),
                GenerateCommitMessageConfigurationTooltip::ConfigureProvider,
            ), "a missing provider still needs provider setup");

            let provider = Arc::new(FakeLanguageModelProvider::new(
                ZED_CLOUD_PROVIDER_ID, ZED_CLOUD_PROVIDER_NAME,
            ));
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(LanguageModelRegistry::read_global(cx).commit_message_model(cx).is_none());
            assert!(matches!(
                GenerateCommitMessageConfigurationTooltip::new(cx),
                GenerateCommitMessageConfigurationTooltip::SavedModelUnavailable,
            ), "an authenticated provider with a removed saved model needs model recovery, not setup");

            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(
                    r#"{"agent":{"commit_message_model":{"provider":"zed.dev","model":"claude-opus-4-6"}}}"#,
                    cx,
                ).unwrap();
            });
            assert!(matches!(
                GenerateCommitMessageConfigurationTooltip::new(cx),
                GenerateCommitMessageConfigurationTooltip::SavedModelUnavailable,
            ));

            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                let available = registry.provider(&ZED_CLOUD_PROVIDER_ID).unwrap().default_model(cx);
                registry.set_commit_message_model(available, cx);
            });
            assert!(matches!(
                GenerateCommitMessageConfigurationTooltip::new(cx),
                GenerateCommitMessageConfigurationTooltip::ConfigureProvider,
            ), "a working background fallback must not be described as unavailable");
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.set_commit_message_model(None, cx);
            });

            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings("{}", cx).unwrap();
            });
            assert!(matches!(
                GenerateCommitMessageConfigurationTooltip::new(cx),
                GenerateCommitMessageConfigurationTooltip::ConfigureProvider,
            ), "without a saved selection the normal setup hint must remain");
        });
    }

    #[test]
    fn test_tree_view_directory_expansion_is_scoped_to_section() {
        let entry = |path, status| GitStatusEntry {
            repo_path: repo_path(path),
            status,
            staging: StageStatus::Unstaged,
            diff_stat: None,
        };
        let mut state = TreeViewState::default();
        let mut seen_directories = HashSet::default();

        state.build_tree_entries(
            Section::Tracked,
            vec![entry("src/tracked.rs", StatusCode::Modified.worktree())],
            &mut seen_directories,
        );
        state.build_tree_entries(
            Section::New,
            vec![entry("src/new.rs", FileStatus::Untracked)],
            &mut seen_directories,
        );

        let tracked_key = TreeKey {
            section: Section::Tracked,
            path: repo_path("src"),
        };
        let new_key = TreeKey {
            section: Section::New,
            path: repo_path("src"),
        };
        state.expanded_dirs.insert(tracked_key.clone(), false);

        let tracked_entries = state.build_tree_entries(
            Section::Tracked,
            vec![entry("src/tracked.rs", StatusCode::Modified.worktree())],
            &mut seen_directories,
        );
        let new_entries = state.build_tree_entries(
            Section::New,
            vec![entry("src/new.rs", FileStatus::Untracked)],
            &mut seen_directories,
        );

        assert_eq!(state.expanded_dirs.get(&tracked_key), Some(&false));
        assert_eq!(state.expanded_dirs.get(&new_key), Some(&true));
        assert!(matches!(
            tracked_entries.first(),
            Some((GitListEntry::Directory(entry), _)) if !entry.expanded
        ));
        assert!(matches!(
            new_entries.first(),
            Some((GitListEntry::Directory(entry), _)) if entry.expanded
        ));
    }

    fn register_git_commit_language(project: &Entity<Project>, cx: &mut VisualTestContext) {
        project.read_with(cx, |project, _| {
            project.languages().add(Arc::new(language::Language::new(
                language::LanguageConfig {
                    name: "Git Commit".into(),
                    ..Default::default()
                },
                None,
            )));
        });
    }

    fn entry_index_for_repo_path(panel: &GitPanel, repo_path: &RepoPath) -> Option<usize> {
        panel.entries.iter().position(|entry| {
            entry
                .status_entry()
                .is_some_and(|entry| &entry.repo_path == repo_path)
        })
    }

    /// Marks the first row of `path`.
    fn mark_file(panel: &mut GitPanel, path: &str) {
        let index = entry_index_for_repo_path(panel, &repo_path(path))
            .unwrap_or_else(|| panic!("{path} should have a row"));
        mark_file_row(panel, index);
    }

    fn mark_file_in_section(panel: &mut GitPanel, path: &str, section: Section) {
        let index = panel
            .entry_by_path_in_section(&repo_path(path), section)
            .unwrap_or_else(|| panic!("{path} should have a row in {section:?}"));
        mark_file_row(panel, index);
    }

    fn mark_file_row(panel: &mut GitPanel, index: usize) {
        let key = panel.file_row_key(index).expect("row should be a file row");
        panel.marked_entries.insert(key);
    }

    fn marked_paths(panel: &GitPanel) -> HashSet<RepoPath> {
        panel
            .marked_entries
            .iter()
            .map(|key| key.path.clone())
            .collect()
    }

    fn directory_index_for_repo_path(panel: &GitPanel, repo_path: &RepoPath) -> Option<usize> {
        panel.entries.iter().position(|entry| {
            entry
                .directory_entry()
                .is_some_and(|entry| &entry.key.path == repo_path)
        })
    }

    async fn await_git_panel_entries(panel: &Entity<GitPanel>, cx: &mut VisualTestContext) {
        let handle = cx.update_window_entity(panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;
    }

    fn assert_editor_opened_with_path(
        workspace: &Entity<Workspace>,
        expected_path: &Path,
        cx: &mut VisualTestContext,
    ) {
        workspace.update_in(cx, |workspace, _window, cx| {
            let editor = workspace
                .item_of_type::<editor::Editor>(cx)
                .expect("Editor should exist after View File");
            let file_path = editor
                .read(cx)
                .active_buffer(cx)
                .expect("Buffer should have an active buffer")
                .read(cx)
                .file()
                .cloned()
                .expect("Buffer should have a file");
            assert_eq!(file_path.path().as_ref().as_std_path(), expected_path);
        });
    }

    async fn setup_git_panel_with_changes(
        cx: &mut TestAppContext,
        tree: serde_json::Value,
        status_entries: &[(&str, git::status::StatusCode)],
    ) -> (
        Arc<FakeFs>,
        Entity<Project>,
        Entity<Workspace>,
        Entity<GitPanel>,
        VisualTestContext,
    ) {
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/project"), tree).await;

        if !status_entries.is_empty() {
            fs.set_status_for_repo(
                path!("/project/.git").as_ref(),
                &status_entries
                    .iter()
                    .map(|(path, status)| (*path, status.worktree()))
                    .collect::<Vec<_>>(),
            );
        }

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        (fs, project, workspace, panel, cx)
    }

    #[gpui::test]
    async fn test_commit_editor_history_arrows_in_panel_and_modal(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, project, workspace, panel, mut cx) =
            setup_git_panel_with_changes(cx, json!({ ".git": {} }), &[]).await;
        register_git_commit_language(&project, &mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.reopen_commit_buffer(window, cx)
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("up", zed_actions::editor::MoveUp, Some("Editor")),
                gpui::KeyBinding::new("down", zed_actions::editor::MoveDown, Some("Editor")),
            ]);
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
        });

        let editor = panel.update_in(&mut cx, |panel, window, cx| {
            let repository = panel.active_repository.as_ref().expect("active repository");
            let path = repository
                .read(cx)
                .work_directory_abs_path
                .to_string_lossy()
                .into_owned();
            panel.record_commit_history(&path, "Older".into(), cx);
            panel.record_commit_history(&path, "Newer".into(), cx);
            panel.focus_editor(&FocusEditor, window, cx);
            panel.commit_editor.clone()
        });
        let draft = "Draft title\n\nDraft body";
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text(draft, window, cx);
            editor.move_to_beginning(&editor::actions::MoveToBeginning, window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("up");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), draft);

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().commit_history_source =
                        Some(settings::GitCommitHistorySource::InputHistory);
                })
            });
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
        });
        cx.simulate_keystrokes("up");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), draft);
        editor.update_in(&mut cx, |editor, window, cx| {
            let snapshot = editor.display_snapshot(cx);
            let caret = editor.selections.newest::<language::Point>(&snapshot);
            assert_eq!(caret.head().row, 1);
            editor.move_to_beginning(&editor::actions::MoveToBeginning, window, cx);
        });

        cx.simulate_keystrokes("up");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), "Newer");
        cx.simulate_keystrokes("up up");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), "Older");

        panel.update(&mut cx, |panel, cx| {
            panel.set_amend_pending(true, cx);
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                buffer.set_text("HEAD message", cx);
            });
            panel.set_amend_pending(false, cx);
        });
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), draft);

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.move_to_beginning(&editor::actions::MoveToBeginning, window, cx);
        });
        cx.simulate_keystrokes("up up");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), "Older");

        workspace.update_in(&mut cx, |workspace, window, cx| {
            CommitModal::toggle(workspace, None, window, cx);
        });
        let modal = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<CommitModal>(cx)
            })
            .expect("commit modal");
        modal.update_in(&mut cx, |modal, window, cx| {
            modal.focus_handle(cx).focus(window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("down");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), "Older");
        cx.simulate_keystrokes("down down");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), draft);
    }

    #[gpui::test]
    async fn test_commit_editor_history_log_timeout_and_mode_change(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, project, workspace, panel, mut cx) =
            setup_git_panel_with_changes(cx, json!({ ".git": {} }), &[]).await;
        register_git_commit_language(&project, &mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.reopen_commit_buffer(window, cx)
        });
        cx.run_until_parked();
        let dot_git = Path::new(path!("/project/.git"));
        let sha = Oid::from_bytes(&[1; 20]).expect("commit id");
        let message = "External commit\n\nFull message body";
        let commit = CommitData {
            sha,
            parents: SmallVec::new(),
            author_name: "Author".into(),
            author_email: "author@example.com".into(),
            commit_timestamp: 0,
            subject: "External commit".into(),
            message: message.into(),
        };
        fs.with_git_state(dot_git, true, |state| {
            state.current_branch_name = None;
            state.refs.insert("HEAD".into(), sha.to_string());
            state.graph_commits = vec![Arc::new(InitialGraphCommitData {
                sha,
                parents: SmallVec::new(),
                ref_names: Vec::new(),
            })];
        })
        .expect("fake Git repository");
        fs.set_commit_data(dot_git, [(commit.clone(), true)]);

        cx.update(|_, cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "up",
                zed_actions::editor::MoveUp,
                Some("Editor"),
            )]);
        });
        let set_source = |cx: &mut VisualTestContext, source| {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.git.get_or_insert_default().commit_history_source = Some(source);
                    })
                });
            });
        };
        set_source(&mut cx, settings::GitCommitHistorySource::GitLog);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        cx.run_until_parked();

        let editor = panel.update_in(&mut cx, |panel, window, cx| {
            panel.focus_editor(&FocusEditor, window, cx);
            panel.commit_editor.clone()
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Draft", window, cx);
            editor.move_to_beginning(&editor::actions::MoveToBeginning, window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.simulate_keystrokes("up up");
        assert!(panel.read_with(&cx, |panel, _| panel.commit_history_loading(&editor)));
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), "Draft");
        let (resume, paused) = futures::channel::oneshot::channel();
        let settings_save = cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, _| {
                store.enqueue_settings_save(settings::SettingsFile::User, async move |_| {
                    paused.await?;
                    anyhow::Ok(())
                })
            })
        });
        assert!(!panel.read_with(&cx, |panel, _| panel.commit_history_loading(&editor)));
        cx.simulate_keystrokes("up");
        assert!(!panel.read_with(&cx, |panel, _| panel.commit_history_loading(&editor)));
        resume.send(()).expect("resume settings queue");
        settings_save
            .await
            .expect("settings result")
            .expect("settings saved");
        cx.simulate_keystrokes("up");
        assert!(panel.read_with(&cx, |panel, _| panel.commit_history_loading(&editor)));

        cx.executor().advance_clock(Duration::from_millis(750));
        cx.run_until_parked();
        assert!(!panel.read_with(&cx, |panel, _| panel.commit_history_loading(&editor)));
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), "Draft");

        fs.set_commit_data(dot_git, [(commit, false)]);
        // A failed commit-data reader drops the cached pending request when idle.
        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();
        cx.simulate_keystrokes("up");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), message);

        set_source(&mut cx, settings::GitCommitHistorySource::InputHistory);
        cx.run_until_parked();
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), "Draft");
        cx.simulate_keystrokes("up");
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), "Draft");
    }

    #[gpui::test]
    async fn test_commit_editor_history_restores_draft_on_repository_switch(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        let first_path = Path::new(path!("/root/first"));
        let second_path = Path::new(path!("/root/second"));
        fs.insert_tree(
            path!("/root"),
            json!({ "first": { ".git": {} }, "second": { ".git": {} } }),
        )
        .await;
        let project = Project::test(fs, [first_path, second_path], cx).await;
        let find_repository = |path: &Path| {
            project.read_with(cx, |project, cx| {
                project
                    .git_store()
                    .read(cx)
                    .repositories()
                    .values()
                    .find(|repository| repository.read(cx).work_directory_abs_path.as_ref() == path)
                    .expect("test repository")
                    .clone()
            })
        };
        let first_repository = find_repository(first_path);
        let second_repository = find_repository(second_path);
        first_repository.update(cx, |repository, cx| repository.set_as_active_repository(cx));

        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |workspace, _| workspace.workspace().clone())
            .expect("workspace");
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        register_git_commit_language(&project, &mut cx);
        cx.update(|_, cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "up",
                zed_actions::editor::MoveUp,
                Some("Editor"),
            )]);
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().commit_history_source =
                        Some(settings::GitCommitHistorySource::InputHistory);
                })
            });
        });

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
        });
        cx.run_until_parked();

        let focus_editor = |cx: &mut VisualTestContext, draft: &str| {
            let editor = panel.update_in(cx, |panel, window, cx| {
                panel.focus_editor(&FocusEditor, window, cx);
                panel.commit_editor.clone()
            });
            editor.update_in(cx, |editor, window, cx| {
                editor.set_text(draft, window, cx);
                editor.move_to_beginning(&editor::actions::MoveToBeginning, window, cx);
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            editor
        };
        panel.update(&mut cx, |panel, cx| {
            panel.record_commit_history(&first_path.to_string_lossy(), "First history".into(), cx);
            panel.record_commit_history(
                &second_path.to_string_lossy(),
                "Second history".into(),
                cx,
            );
        });
        let first_editor = focus_editor(&mut cx, "First draft");
        cx.simulate_keystrokes("up");
        assert_eq!(
            first_editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "First history"
        );

        second_repository.update(&mut cx, |repository, cx| {
            repository.set_as_active_repository(cx)
        });
        cx.run_until_parked();
        assert_eq!(
            first_editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "First draft"
        );
        let second_editor = focus_editor(&mut cx, "Second draft");
        cx.simulate_keystrokes("up");
        assert_eq!(
            second_editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "Second history"
        );
    }

    #[gpui::test]
    async fn test_commit_editor_history_pauses_until_project_settings_save_applies(
        cx: &mut TestAppContext,
    ) {
        use settings::GitCommitHistorySource;
        init_test(cx);
        let (_, project, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                ".zed": { "settings.json": r#"{ "git": { "commit_history_source": "input_history" } }"# },
            }),
            &[],
        )
        .await;
        register_git_commit_language(&project, &mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.reopen_commit_buffer(window, cx)
        });
        cx.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("up", zed_actions::editor::MoveUp, Some("Editor")),
                gpui::KeyBinding::new("down", zed_actions::editor::MoveDown, Some("Editor")),
            ]);
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().commit_history_source =
                        Some(GitCommitHistorySource::GitLog);
                })
            });
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
        });
        let config = project
            .update(&mut cx, |project, cx| {
                project.open_local_buffer(path!("/project/.zed/settings.json"), cx)
            })
            .await
            .expect("project settings buffer");
        cx.run_until_parked();

        let editor = panel.update_in(&mut cx, |panel, window, cx| {
            assert_eq!(
                panel.commit_history_settings(cx),
                (GitCommitHistorySource::InputHistory, false)
            );
            panel.record_commit_history(path!("/project"), "Previous commit".into(), cx);
            panel.focus_editor(&FocusEditor, window, cx);
            panel.commit_editor.clone()
        });
        let draft = "First line\nSecond line";
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text(draft, window, cx);
            editor.move_to_beginning(&editor::actions::MoveToBeginning, window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("up");
        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "Previous commit"
        );

        let (unblock, blocked) = futures::channel::oneshot::channel();
        let blocker = cx.update(|_, cx| {
            cx.global::<SettingsStore>()
                .enqueue_settings_file_operation(async move |_| {
                    blocked.await?;
                    anyhow::Ok(())
                })
        });
        config.update(&mut cx, |config, cx| {
            config.set_text(r#"{ "git": { "commit_history_source": "off" } }"#, cx);
        });
        let save = project.update(&mut cx, |project, cx| {
            project.save_buffer(config.clone(), cx)
        });
        assert!(panel.read_with(&cx, |panel, cx| panel.commit_history_settings(cx).1));

        cx.simulate_keystrokes("down");
        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "Previous commit"
        );
        editor.update_in(&mut cx, |editor, _, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert_eq!(
                editor
                    .selections
                    .newest::<language::Point>(&snapshot)
                    .head()
                    .column,
                "Previous commit".len() as u32,
            );
        });

        workspace.update_in(&mut cx, |workspace, window, cx| {
            CommitModal::toggle(workspace, None, window, cx);
        });
        let modal = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<CommitModal>(cx)
            })
            .expect("commit modal");
        modal.update_in(&mut cx, |modal, window, cx| {
            modal.focus_handle(cx).focus(window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("down");
        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "Previous commit"
        );

        unblock.send(()).expect("unblock settings queue");
        blocker
            .await
            .expect("blocker received")
            .expect("blocker completed");
        save.await.expect("settings saved");
        assert_eq!(
            panel.read_with(&cx, |panel, cx| panel.commit_history_settings(cx)),
            (GitCommitHistorySource::Off, false),
        );
        assert_eq!(editor.read_with(&cx, |editor, cx| editor.text(cx)), draft);

        config.update(&mut cx, |config, cx| {
            config.set_text("{}", cx);
        });
        project
            .update(&mut cx, |project, cx| {
                project.save_buffer(config.clone(), cx)
            })
            .await
            .expect("settings cleared");
        assert_eq!(
            panel.read_with(&cx, |panel, cx| panel.commit_history_settings(cx)),
            (GitCommitHistorySource::GitLog, false),
        );
    }

    #[gpui::test]
    async fn test_commit_editor_history_keeps_pending_messages_on_storage_error(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (_, _, workspace, panel, mut cx) =
            setup_git_panel_with_changes(cx, json!({ ".git": {} }), &[]).await;
        workspace.update(&mut cx, |workspace, _| workspace.set_random_database_id());
        let (repository_path, key, database) = panel.read_with(&cx, |panel, cx| {
            let repository = panel.active_repository.as_ref().expect("active repository");
            let path = repository
                .read(cx)
                .work_directory_abs_path
                .to_string_lossy()
                .into_owned();
            let key = panel
                .input_history_storage_key(&path, cx)
                .expect("history storage key");
            (path, key, KeyValueStore::global(cx))
        });
        database
            .write_kvp(key.clone(), "invalid JSON".into())
            .await
            .expect("write corrupt history");

        panel.update(&mut cx, |panel, cx| {
            panel.record_commit_history(&repository_path, "First pending message".into(), cx);
        });
        cx.run_until_parked();
        assert!(
            workspace.read_with(&cx, |workspace, _| workspace.has_notification(
                &NotificationId::Named("commit-message-history-save-error".into())
            ))
        );
        assert_eq!(
            database
                .read_kvp(&key)
                .expect("read corrupt history")
                .as_deref(),
            Some("invalid JSON"),
        );

        database
            .write_kvp(key.clone(), r#"["Existing message"]"#.into())
            .await
            .expect("restore valid history");
        panel.update(&mut cx, |panel, cx| {
            panel.record_commit_history(&repository_path, "Second pending message".into(), cx);
        });
        cx.run_until_parked();

        let stored = database
            .read_kvp(&key)
            .expect("read recovered history")
            .expect("stored history");
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&stored).expect("decode recovered history"),
            [
                "Second pending message",
                "First pending message",
                "Existing message"
            ],
        );
    }

    #[gpui::test]
    async fn test_skip_hooks_toggle(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, _, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "file": "modified\n",
            }),
            &[("file", StatusCode::Modified)],
        )
        .await;

        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(!panel.skip_hooks_enabled());
            panel.toggle_skip_hooks(&SkipHooks, window, cx);
            assert!(panel.skip_hooks_enabled());
            assert!(panel.commit_options().no_verify);

            panel.toggle_skip_hooks(&SkipHooks, window, cx);
            assert!(!panel.skip_hooks_enabled());
            assert!(!panel.commit_options().no_verify);
        });
    }

    #[gpui::test]
    async fn test_skip_hooks_clears_after_successful_commit(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, _, _, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "file": "modified\n",
            }),
            &[("file", StatusCode::Modified)],
        )
        .await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .commit_message_buffer(cx)
                .update(cx, |buffer, cx| buffer.set_text("Test commit", cx));
            panel.toggle_skip_hooks(&SkipHooks, window, cx);
            assert!(panel.commit_options().no_verify);

            let focus_handle = panel.commit_editor.focus_handle(cx);
            focus_handle.focus(window, cx);
            assert!(panel.commit(&focus_handle, window, cx));
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _| {
            assert!(!panel.skip_hooks_enabled());
        });
        let commit_count = fs
            .with_git_state(path!("/project/.git").as_ref(), false, |state| {
                state.commit_history.len()
            })
            .expect("fake repository should exist");
        assert_eq!(commit_count, 1);
    }

    #[gpui::test]
    async fn test_skip_hooks_remains_enabled_after_failed_commit(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, _, _, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "file": "modified\n",
            }),
            &[("file", StatusCode::Modified)],
        )
        .await;

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[("file", StatusCode::Modified.index())],
        );
        cx.run_until_parked();
        await_git_panel_entries(&panel, &mut cx).await;
        fs.with_git_state(path!("/project/.git").as_ref(), false, |state| {
            state.index_contents = state.head_contents.clone();
        })
        .expect("fake repository should exist");

        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .commit_message_buffer(cx)
                .update(cx, |buffer, cx| buffer.set_text("Test commit", cx));
            panel.toggle_skip_hooks(&SkipHooks, window, cx);
            assert!(panel.commit_options().no_verify);

            let focus_handle = panel.commit_editor.focus_handle(cx);
            focus_handle.focus(window, cx);
            assert!(panel.commit(&focus_handle, window, cx));
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _| {
            assert!(panel.skip_hooks_enabled());
        });
        let commit_count = fs
            .with_git_state(path!("/project/.git").as_ref(), false, |state| {
                state.commit_history.len()
            })
            .expect("fake repository should exist");
        assert_eq!(commit_count, 0);
    }

    #[gpui::test]
    async fn test_view_file_tracked(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "tracked": "tracked\n",
            }),
        )
        .await;

        fs.set_head_and_index_for_repo(
            path!("/project/.git").as_ref(),
            &[("tracked", "old tracked\n".into())],
        );

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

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

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        let entry_index = panel
            .read_with(&cx, |panel, _| {
                entry_index_for_repo_path(panel, &repo_path("tracked"))
            })
            .expect("tracked file should exist in the changes list");

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = Some(entry_index);
            panel.view_file(&ViewFile, window, cx);
        });
        cx.run_until_parked();

        assert_editor_opened_with_path(&workspace, Path::new("tracked"), &mut cx);
    }

    #[gpui::test]
    async fn test_view_file_untracked(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "tracked": "tracked\n",
                "untracked": "\n",
            }),
        )
        .await;

        fs.set_head_and_index_for_repo(
            path!("/project/.git").as_ref(),
            &[("tracked", "old tracked\n".into())],
        );

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().sort_by = Some(GitPanelSortBy::Path);
                })
            });
        });

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        let entry_index = panel
            .read_with(&cx, |panel, _| {
                entry_index_for_repo_path(panel, &repo_path("untracked"))
            })
            .expect("untracked file should exist in the changes list");

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = Some(entry_index);
            panel.view_file(&ViewFile, window, cx);
        });
        cx.run_until_parked();

        assert_editor_opened_with_path(&workspace, Path::new("untracked"), &mut cx);
    }

    #[gpui::test]
    async fn test_view_file_tree_view(cx: &mut TestAppContext) {
        init_test(cx);

        let (_, _project, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "src": {
                    "a": {
                        "foo.rs": "fn foo() {}",
                    },
                },
            }),
            &[("src/a/foo.rs", StatusCode::Modified)],
        )
        .await;

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });
        await_git_panel_entries(&panel, &mut cx).await;

        let entry_index = panel
            .read_with(&cx, |panel, _| {
                entry_index_for_repo_path(panel, &repo_path("src/a/foo.rs"))
            })
            .expect("foo.rs should exist in the tree view changes list");

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = Some(entry_index);
            panel.view_file(&ViewFile, window, cx);
        });
        cx.run_until_parked();

        assert_editor_opened_with_path(&workspace, Path::new("src/a/foo.rs"), &mut cx);
    }

    #[gpui::test]
    async fn test_file_actions_use_multiple_selected_entries(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "a.txt": "a",
                "b.txt": "b",
                "c.txt": "c",
            }),
            &[
                ("a.txt", StatusCode::Modified),
                ("b.txt", StatusCode::Modified),
                ("c.txt", StatusCode::Modified),
            ],
        )
        .await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = entry_index_for_repo_path(panel, &repo_path("b.txt"));
            mark_file(panel, "a.txt");
            mark_file(panel, "b.txt");
            panel.copy_relative_path(&CopyRelativePath, window, cx);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("a.txt\nb.txt".to_owned())
            );
            panel.copy_path(&CopyPath, window, cx);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some(format!(
                    "{}\n{}",
                    path!("/project/a.txt"),
                    path!("/project/b.txt")
                ))
            );
            panel.view_file(&ViewFile, window, cx);
        });
        cx.run_until_parked();

        workspace.read_with(&cx, |workspace, cx| {
            let opened_paths = workspace
                .items_of_type::<Editor>(cx)
                .filter_map(|editor| {
                    let buffer = editor.read(cx).active_buffer(cx)?;
                    let file = buffer.read(cx).file()?.clone();
                    Some(file.path().as_ref().as_std_path().to_path_buf())
                })
                .collect::<HashSet<_>>();
            assert_eq!(
                opened_paths,
                HashSet::from_iter([
                    Path::new("a.txt").to_path_buf(),
                    Path::new("b.txt").to_path_buf(),
                ])
            );
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_diff(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_solo_diff(&menu::SecondaryConfirm, window, cx);
            panel.view_file_history(&git::FileHistory, window, cx);
        });
        cx.run_until_parked();

        workspace.read_with(&cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 2);
            assert_eq!(
                workspace
                    .items_of_type::<crate::git_graph::GitGraph>(cx)
                    .count(),
                2
            );
        });
    }

    #[gpui::test]
    async fn test_ignore_actions_use_multiple_selected_entries(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, _, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = entry_index_for_repo_path(panel, &repo_path("new1.txt"));
            mark_file(panel, "new1.txt");
            mark_file(panel, "new2.txt");
            panel.add_to_gitignore(&git::AddToGitignore, window, cx);
            panel.add_to_git_info_exclude(&git::AddToGitInfoExclude, window, cx);
        });
        cx.run_until_parked();

        let expected = "new1.txt\nnew2.txt\n";
        assert_eq!(
            fs.load(Path::new(path!("/project/.gitignore")))
                .await
                .expect(".gitignore should exist"),
            expected
        );
        assert_eq!(
            fs.load(Path::new(path!("/project/.git/info/exclude")))
                .await
                .expect(".git/info/exclude should exist"),
            expected
        );
    }

    #[gpui::test]
    async fn test_copy_paths(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });

        let (_, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "src": {
                    "main.rs": "fn main() {}",
                },
                "other.txt": "other",
            }),
            &[
                ("src/main.rs", StatusCode::Modified),
                ("other.txt", StatusCode::Modified),
            ],
        )
        .await;

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            let entry_index = entry_index_for_repo_path(panel, &repo_path("src/main.rs"))
                .expect("main.rs should exist in the changes list");
            panel.selected_entry = Some(entry_index);
            panel.list_focus_handle.focus(window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.dispatch_action(CopyRelativePath);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(path!("src/main.rs").to_owned())
        );

        cx.dispatch_action(CopyPath);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(path!("/project/src/main.rs").to_owned())
        );

        panel.update(&mut cx, |panel, _| {
            let entry_index = panel
                .entries
                .iter()
                .position(|entry| {
                    matches!(entry, GitListEntry::Directory(dir) if dir.key.path == repo_path("src"))
                })
                .expect("src directory should exist in the changes list");
            panel.selected_entry = Some(entry_index);
        });

        cx.dispatch_action(CopyRelativePath);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(path!("src").to_owned())
        );

        cx.dispatch_action(CopyPath);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(path!("/project/src").to_owned())
        );

        panel.update(&mut cx, |panel, _| {
            let directory_key = panel
                .get_selected_entry()
                .and_then(GitListEntry::directory_entry)
                .expect("src directory should be selected")
                .key
                .clone();
            panel.marked_directories.insert(directory_key);
            mark_file(panel, "other.txt");
        });
        cx.dispatch_action(CopyRelativePath);
        let copied_paths = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("selected paths should be copied");
        assert_eq!(
            copied_paths.lines().collect::<HashSet<_>>(),
            HashSet::from_iter([path!("src"), path!("other.txt")]),
        );
    }

    struct HistoryPanelTest {
        workspace: Entity<Workspace>,
        panel: Entity<GitPanel>,
        cx: VisualTestContext,
    }

    async fn history_panel_for_project(
        fs: Arc<FakeFs>,
        cx: &mut TestAppContext,
    ) -> HistoryPanelTest {
        let project = Project::test(fs, [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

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
        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_history_tab(&ActivateHistoryTab, window, cx);
        });
        cx.run_until_parked();
        HistoryPanelTest {
            workspace,
            panel,
            cx,
        }
    }

    async fn wait_for_commit_history_to_settle(panel: &Entity<GitPanel>, cx: &mut TestAppContext) {
        cx.condition(panel, |panel, _| {
            !matches!(panel.commit_history, CommitHistory::Loading)
        })
        .await;
    }

    #[gpui::test]
    async fn test_history_tab_stops_loading_for_unborn_branch(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/root", json!({ "project": { ".git": {} } }))
            .await;

        let dot_git = Path::new(path!("/root/project/.git"));
        fs.set_branch_name(dot_git, Some("main"));
        fs.with_git_state(dot_git, false, |state| {
            state.refs.remove("HEAD");
        })
        .unwrap();

        let panel = history_panel_for_project(fs.clone(), cx).await.panel;

        wait_for_commit_history_to_settle(&panel, cx).await;
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.commit_history, CommitHistory::Loaded(Rc::from([])));
        });
    }

    #[gpui::test]
    async fn test_history_tab_loads_detached_head(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/root", json!({ "project": { ".git": {} } }))
            .await;

        let dot_git = Path::new(path!("/root/project/.git"));
        let sha: Oid = "0123456789012345678901234567890123456789".parse().unwrap();
        fs.with_git_state(dot_git, false, |state| {
            state.current_branch_name = None;
            state.refs.insert("HEAD".into(), sha.to_string());
            state.graph_commits = vec![Arc::new(git::repository::InitialGraphCommitData {
                sha,
                parents: SmallVec::new(),
                ref_names: Vec::new(),
            })];
        })
        .unwrap();

        let panel = history_panel_for_project(fs.clone(), cx).await.panel;

        wait_for_commit_history_to_settle(&panel, cx).await;
        panel.read_with(cx, |panel, _| {
            assert_eq!(
                panel.commit_history,
                CommitHistory::Loaded(Rc::from([CommitHistoryEntry {
                    sha,
                    tag_names: Vec::new(),
                }]))
            );
        });
    }

    #[gpui::test]
    async fn test_history_tab_surfaces_load_error(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/root", json!({ "project": { ".git": {} } }))
            .await;

        let dot_git = Path::new(path!("/root/project/.git"));
        let sha: Oid = "0123456789012345678901234567890123456789".parse().unwrap();
        fs.with_git_state(dot_git, false, |state| {
            state.current_branch_name = None;
            state.refs.insert("HEAD".into(), sha.to_string());
            state.graph_commits = vec![Arc::new(git::repository::InitialGraphCommitData {
                sha,
                parents: SmallVec::new(),
                ref_names: Vec::new(),
            })];
        })
        .unwrap();
        fs.set_graph_error(dot_git, Some("simulated git log failure".into()));

        let panel = history_panel_for_project(fs.clone(), cx).await.panel;

        wait_for_commit_history_to_settle(&panel, cx).await;
        panel.read_with(cx, |panel, _| {
            assert!(matches!(panel.commit_history, CommitHistory::Error(_)));
        });
    }

    #[gpui::test]
    async fn test_history_tab_without_repository(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/root", json!({ "project": {} })).await;

        let panel = history_panel_for_project(fs.clone(), cx).await.panel;

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.commit_history, CommitHistory::Loading);
        });
    }

    #[gpui::test]
    async fn test_git_init_ignores_single_file_worktrees(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/demo"), json!({ "plain.txt": "hello" }))
            .await;

        let project = Project::test(fs.clone(), [Path::new(path!("/demo/plain.txt"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);
        panel.update_in(cx, |panel, window, cx| panel.git_init(window, cx));
        cx.run_until_parked();

        assert!(
            cx.has_pending_prompt(),
            "git init should ask for a directory instead of running in a single-file worktree"
        );
        assert!(
            !fs.is_dir(Path::new(path!("/demo/plain.txt/.git"))).await,
            "git init should not run inside a single-file worktree"
        );
    }

    /// Opens a History tab over three commits, returned newest first.
    async fn history_panel_with_commits(cx: &mut TestAppContext) -> (HistoryPanelTest, [Oid; 3]) {
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/root", json!({ "project": { ".git": {} } }))
            .await;

        let dot_git = Path::new(path!("/root/project/.git"));
        let shas = [3, 2, 1].map(|byte| Oid::from_bytes(&[byte; 20]).unwrap());
        fs.with_git_state(dot_git, false, |state| {
            state.refs.insert("HEAD".into(), shas[0].to_string());
            state.graph_commits = shas
                .into_iter()
                .map(|sha| {
                    Arc::new(git::repository::InitialGraphCommitData {
                        sha,
                        parents: SmallVec::new(),
                        ref_names: Vec::new(),
                    })
                })
                .collect();
        })
        .unwrap();

        let mut test = history_panel_for_project(fs, cx).await;
        wait_for_commit_history_to_settle(&test.panel, &mut test.cx).await;

        (test, shas)
    }

    impl HistoryPanelTest {
        fn history_state(&self) -> (Option<Oid>, Option<usize>) {
            self.panel.read_with(&self.cx, |panel, _| {
                (panel.active_history_sha, panel.focused_history_entry)
            })
        }

        fn open_commit(&mut self, sha: Oid) {
            let repository = self.panel.read_with(&self.cx, |panel, _| {
                panel.active_repository.clone().unwrap()
            });
            let workspace = self.workspace.downgrade();
            self.cx.update(|window, cx| {
                CommitView::open(
                    sha.to_string(),
                    repository.downgrade(),
                    workspace,
                    Default::default(),
                    window,
                    cx,
                );
            });
            self.cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_history_tab_highlights_opened_commit_view(cx: &mut TestAppContext) {
        init_test(cx);

        let (mut test, [_, middle_sha, _]) = history_panel_with_commits(cx).await;

        assert_eq!(
            test.history_state(),
            (None, None),
            "no commit should be highlighted or focused before one is opened"
        );

        test.open_commit(middle_sha);
        assert_eq!(test.history_state(), (Some(middle_sha), Some(1)));
    }

    #[gpui::test]
    async fn test_history_tab_clears_highlight_for_non_commit_tab(cx: &mut TestAppContext) {
        init_test(cx);

        let (mut test, [_, middle_sha, _]) = history_panel_with_commits(cx).await;
        test.open_commit(middle_sha);
        let commit_view = test
            .workspace
            .read_with(&test.cx, |workspace, cx| {
                workspace.active_item_as::<CommitView>(cx)
            })
            .unwrap();

        test.workspace
            .update_in(&mut test.cx, |workspace, window, cx| {
                let test_item = cx.new(TestItem::new);
                workspace.add_item_to_active_pane(Box::new(test_item), None, true, window, cx);
            });
        test.cx.run_until_parked();
        assert_eq!(
            test.history_state(),
            (None, Some(1)),
            "switching to a non-commit tab should clear the highlight but keep the cursor"
        );

        test.workspace
            .update_in(&mut test.cx, |workspace, window, cx| {
                workspace.active_pane().update(cx, |pane, cx| {
                    let index = pane.index_for_item(&commit_view).unwrap();
                    pane.activate_item(index, true, true, window, cx);
                });
            });
        test.cx.run_until_parked();
        assert_eq!(test.history_state(), (Some(middle_sha), Some(1)));
    }

    #[gpui::test]
    async fn test_history_tab_focuses_active_commit_after_reload(cx: &mut TestAppContext) {
        init_test(cx);

        let (mut test, [_, _, oldest_sha]) = history_panel_with_commits(cx).await;
        test.open_commit(oldest_sha);

        test.panel.update_in(&mut test.cx, |panel, window, cx| {
            panel.activate_changes_tab(&ActivateChangesTab, window, cx);
        });
        assert_eq!(test.history_state(), (Some(oldest_sha), None));

        test.panel.update_in(&mut test.cx, |panel, window, cx| {
            panel.activate_history_tab(&ActivateHistoryTab, window, cx);
        });
        wait_for_commit_history_to_settle(&test.panel, &mut test.cx).await;
        assert_eq!(
            test.history_state(),
            (Some(oldest_sha), Some(2)),
            "reloading the history should place the cursor on the active commit"
        );
    }

    #[gpui::test]
    async fn test_history_tab_highlights_next_commit_view_after_close(cx: &mut TestAppContext) {
        init_test(cx);

        let (mut test, [_, middle_sha, oldest_sha]) = history_panel_with_commits(cx).await;
        test.open_commit(middle_sha);
        test.open_commit(oldest_sha);
        assert_eq!(test.history_state(), (Some(oldest_sha), Some(2)));

        test.workspace
            .update_in(&mut test.cx, |workspace, window, cx| {
                workspace.active_pane().update(cx, |pane, cx| {
                    let item_id = pane.active_item().unwrap().item_id();
                    pane.close_item_by_id(item_id, workspace::SaveIntent::Skip, window, cx)
                })
            })
            .await
            .unwrap();
        test.cx.run_until_parked();
        assert_eq!(
            test.history_state(),
            (Some(middle_sha), Some(1)),
            "closing the active commit view should highlight the commit view activated next"
        );
    }

    #[gpui::test]
    async fn test_history_tab_focus_border_only_for_keyboard_focus(cx: &mut TestAppContext) {
        init_test(cx);

        let (mut test, [_, middle_sha, _]) = history_panel_with_commits(cx).await;
        test.workspace
            .update_in(&mut test.cx, |workspace, window, cx| {
                workspace.add_panel(test.panel.clone(), window, cx);
                workspace.open_panel::<GitPanel>(window, cx);
            });
        test.open_commit(middle_sha);
        let commit_view = test
            .workspace
            .read_with(&test.cx, |workspace, cx| {
                workspace.active_item_as::<CommitView>(cx)
            })
            .unwrap();
        let focus_panel = |cx: &mut VisualTestContext| {
            test.panel.update_in(cx, |panel, window, cx| {
                panel.activation_focus_handle(cx).focus(window, cx)
            });
            cx.run_until_parked();
        };
        let focus_commit_view = |cx: &mut VisualTestContext| {
            commit_view.update_in(cx, |commit_view, window, cx| {
                commit_view.focus_handle(cx).focus(window, cx)
            });
            cx.run_until_parked();
        };

        focus_commit_view(&mut test.cx);
        test.cx
            .simulate_mouse_move(gpui::point(px(1.), px(1.)), None, Modifiers::none());
        focus_panel(&mut test.cx);
        assert!(
            !test
                .panel
                .read_with(&test.cx, |panel, _| panel.history_keyboard_nav),
            "focusing the panel after mouse input shouldn't show the focus border"
        );

        focus_commit_view(&mut test.cx);
        test.cx.simulate_keystrokes("f19");
        focus_panel(&mut test.cx);
        assert!(
            test.panel
                .read_with(&test.cx, |panel, _| panel.history_keyboard_nav),
            "focusing the panel after keyboard input should show the focus border"
        );
    }

    #[test]
    fn test_commit_history_from_response() {
        let sha: Oid = "0123456789012345678901234567890123456789".parse().unwrap();
        let error = SharedString::from("git log failed");
        let entries: Rc<[CommitHistoryEntry]> = Rc::from([CommitHistoryEntry {
            sha,
            tag_names: Vec::new(),
        }]);
        let no_entries: Rc<[CommitHistoryEntry]> = Rc::from([]);

        // Commits win even while the fetch task still reports `is_loading`.
        assert_eq!(
            commit_history_from_response(entries.clone(), true, None),
            CommitHistory::Loaded(entries.clone())
        );
        assert_eq!(
            commit_history_from_response(entries.clone(), false, None),
            CommitHistory::Loaded(entries.clone())
        );
        // Commits also take precedence over a concurrently reported error.
        assert_eq!(
            commit_history_from_response(entries.clone(), true, Some(error.clone())),
            CommitHistory::Loaded(entries)
        );

        // With no commits a terminal error beats the loading state.
        assert_eq!(
            commit_history_from_response(no_entries.clone(), true, Some(error.clone())),
            CommitHistory::Error(error.clone())
        );
        assert_eq!(
            commit_history_from_response(no_entries.clone(), false, Some(error.clone())),
            CommitHistory::Error(error)
        );

        // When no commits and no error, loading vs. finished-empty hinges on `is_loading`.
        assert_eq!(
            commit_history_from_response(no_entries.clone(), true, None),
            CommitHistory::Loading
        );
        assert_eq!(
            commit_history_from_response(no_entries.clone(), false, None),
            CommitHistory::Loaded(no_entries)
        );
    }

    #[gpui::test]
    async fn test_entry_worktree_paths(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "zed": {
                    ".git": {},
                    "crates": {
                        "gpui": {
                            "gpui.rs": "fn main() {}"
                        },
                        "util": {
                            "util.rs": "fn do_it() {}"
                        }
                    }
                },
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/root/zed/.git")),
            &[
                ("crates/gpui/gpui.rs", StatusCode::Modified.worktree()),
                ("crates/util/util.rs", StatusCode::Modified.worktree()),
            ],
        );
        let project =
            Project::test(fs.clone(), [path!("/root/zed/crates/gpui").as_ref()], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        pretty_assertions::assert_eq!(
            entries,
            [
                GitListEntry::Header(GitHeaderEntry {
                    header: Section::Tracked
                }),
                GitListEntry::Status(GitStatusEntry {
                    repo_path: repo_path("crates/gpui/gpui.rs"),
                    status: StatusCode::Modified.worktree(),
                    staging: StageStatus::Unstaged,
                    diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                }),
                GitListEntry::Status(GitStatusEntry {
                    repo_path: repo_path("crates/util/util.rs"),
                    status: StatusCode::Modified.worktree(),
                    staging: StageStatus::Unstaged,
                    diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                },),
            ],
        );

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;
        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        pretty_assertions::assert_eq!(
            entries,
            [
                GitListEntry::Header(GitHeaderEntry {
                    header: Section::Tracked
                }),
                GitListEntry::Status(GitStatusEntry {
                    repo_path: repo_path("crates/gpui/gpui.rs"),
                    status: StatusCode::Modified.worktree(),
                    staging: StageStatus::Unstaged,
                    diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                }),
                GitListEntry::Status(GitStatusEntry {
                    repo_path: repo_path("crates/util/util.rs"),
                    status: StatusCode::Modified.worktree(),
                    staging: StageStatus::Unstaged,
                    diff_stat: Some(DiffStat {
                        added: 1,
                        deleted: 1,
                    }),
                },),
            ],
        );
    }

    #[gpui::test]
    async fn test_discard_prompt_escapes_markdown_in_file_name(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    ".git": {},
                    "__somefile__": "modified\n",
                },
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[("__somefile__", StatusCode::Modified.worktree())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(1);
            panel.revert_selected(&RestoreFile::default(), window, cx);
        });

        let (message, _detail) = cx
            .pending_prompt()
            .expect("discard should show a confirmation prompt");

        assert_eq!(
            message,
            "Are you sure you want to discard changes to `__somefile__`?"
        );
    }

    #[gpui::test]
    async fn test_group_by_staging_section_membership_and_order(cx: &mut TestAppContext) {
        use GitListEntry::*;

        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "conflict.rs": "conflicted content",
                "new.rs": "new content",
                "partial.rs": "partial content",
                "partial_new.rs": "partial new content",
                "staged.rs": "staged content",
                "unstaged.rs": "unstaged content",
            }),
        )
        .await;

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                (
                    "conflict.rs",
                    UnmergedStatus {
                        first_head: UnmergedStatusCode::Updated,
                        second_head: UnmergedStatusCode::Updated,
                    }
                    .into(),
                ),
                ("new.rs", FileStatus::Untracked),
                (
                    "partial.rs",
                    TrackedStatus {
                        index_status: StatusCode::Modified,
                        worktree_status: StatusCode::Modified,
                    }
                    .into(),
                ),
                (
                    "partial_new.rs",
                    TrackedStatus {
                        index_status: StatusCode::Added,
                        worktree_status: StatusCode::Modified,
                    }
                    .into(),
                ),
                ("staged.rs", FileStatus::index(StatusCode::Modified)),
                ("unstaged.rs", StatusCode::Modified.worktree()),
            ],
        );
        fs.with_git_state(path!("/project/.git").as_ref(), true, |state| {
            state.head_contents.insert(
                repo_path("partial.rs"),
                "head one\nhead two\nhead three\nhead four".into(),
            );
            state
                .index_contents
                .insert(repo_path("partial.rs"), "index one\nindex two".into());
        })
        .expect("fake repository should exist");

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                })
            });
        });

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        let entries = panel.read_with(&mut cx, |panel, _| {
            assert_eq!(panel.entry_count, 6);
            assert_eq!(
                panel
                    .change_entries
                    .iter()
                    .filter(|entry| entry.status.is_created())
                    .map(|entry| &*entry.repo_path)
                    .sorted()
                    .collect::<Vec<_>>(),
                [rel_path("new.rs"), rel_path("partial_new.rs")]
            );

            let partial_path = repo_path("partial.rs");
            let projections = panel
                .projected_entries_by_path
                .get(&partial_path)
                .expect("partially staged entry should have projections");
            assert_eq!(
                projections.as_slice(),
                &[
                    ProjectedChangeEntry {
                        section: Section::Staged,
                        index: 3,
                    },
                    ProjectedChangeEntry {
                        section: Section::Unstaged,
                        index: 8,
                    },
                ]
            );
            assert_eq!(
                panel.stage_intent_for_entry_index(projections[0].index),
                StageIntent::Unstage
            );
            assert_eq!(
                panel.stage_intent_for_entry_index(projections[1].index),
                StageIntent::Stage
            );
            assert_eq!(
                panel.entries[projections[0].index]
                    .status_entry()
                    .and_then(|entry| entry.diff_stat),
                Some(DiffStat {
                    added: 2,
                    deleted: 4,
                })
            );
            assert_eq!(
                panel.entries[projections[1].index]
                    .status_entry()
                    .and_then(|entry| entry.diff_stat),
                Some(DiffStat {
                    added: 1,
                    deleted: 2,
                })
            );
            assert_eq!(panel.section_file_counts.get(&Section::Conflict), Some(&1));
            assert_eq!(panel.section_file_counts.get(&Section::Staged), Some(&3));
            assert_eq!(panel.section_file_counts.get(&Section::Unstaged), Some(&4));
            panel.entries.clone()
        });

        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Conflict }),
                Status(GitStatusEntry { status: FileStatus::Unmerged(..), staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::Staged }),
                Status(GitStatusEntry { staging: StageStatus::PartiallyStaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::PartiallyStaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Header(GitHeaderEntry { header: Section::Unstaged }),
                Status(GitStatusEntry { status: FileStatus::Untracked, staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::PartiallyStaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::PartiallyStaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
            ],
        );
        assert_entry_paths(
            &entries,
            &[
                None,
                Some("conflict.rs"),
                None,
                Some("partial.rs"),
                Some("partial_new.rs"),
                Some("staged.rs"),
                None,
                Some("new.rs"),
                Some("partial.rs"),
                Some("partial_new.rs"),
                Some("unstaged.rs"),
            ],
        );

        let worktree_id =
            cx.read(|cx| project.read(cx).worktrees(cx).next().unwrap().read(cx).id());
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.select_entry_by_path(
                ProjectPath {
                    worktree_id,
                    path: rel_path("partial.rs").into_arc(),
                },
                window,
                cx,
            );
        });
        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                panel.selected_entry,
                panel.entry_by_path_in_section(&repo_path("partial.rs"), Section::Staged)
            );
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry =
                panel.entry_by_path_in_section(&repo_path("partial.rs"), Section::Unstaged);
            panel.select_entry_by_path(
                ProjectPath {
                    worktree_id,
                    path: rel_path("partial.rs").into_arc(),
                },
                window,
                cx,
            );
        });
        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                panel.selected_entry,
                panel.entry_by_path_in_section(&repo_path("partial.rs"), Section::Unstaged)
            );
        });

        panel.update_in(&mut cx, |panel, _window, _cx| {
            panel.selected_entry =
                panel.entry_by_path_in_section(&repo_path("partial.rs"), Section::Staged);
        });

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                (
                    "conflict.rs",
                    UnmergedStatus {
                        first_head: UnmergedStatusCode::Updated,
                        second_head: UnmergedStatusCode::Updated,
                    }
                    .into(),
                ),
                ("new.rs", FileStatus::Untracked),
                ("partial.rs", StatusCode::Modified.worktree()),
                (
                    "partial_new.rs",
                    TrackedStatus {
                        index_status: StatusCode::Added,
                        worktree_status: StatusCode::Modified,
                    }
                    .into(),
                ),
                ("staged.rs", FileStatus::index(StatusCode::Modified)),
                ("unstaged.rs", StatusCode::Modified.worktree()),
            ],
        );
        cx.run_until_parked();
        await_git_panel_entries(&panel, &mut cx).await;

        panel.read_with(&cx, |panel, _| {
            let selected_entry = panel
                .get_selected_entry()
                .and_then(GitListEntry::status_entry)
                .expect("selected change should remain selected");
            assert_eq!(selected_entry.repo_path, repo_path("partial.rs"));
            assert_eq!(
                panel.selected_entry,
                panel.entry_by_path_in_section(&repo_path("partial.rs"), Section::Unstaged)
            );
        });
    }

    #[gpui::test]
    async fn test_staging_conflict_mark_resolved_transition(cx: &mut TestAppContext) {
        use GitListEntry::*;

        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "conflict.rs": "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\n",
            }),
        )
        .await;

        let unresolved_status = FileStatus::Unmerged(UnmergedStatus {
            first_head: UnmergedStatusCode::Updated,
            second_head: UnmergedStatusCode::Updated,
        });
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[("conflict.rs", unresolved_status)],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                })
            });
        });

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
        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        let conflict_entry = panel.read_with(&cx, |panel, _| {
            pretty_assertions::assert_matches!(
                panel.entries.as_slice(),
                &[
                    Header(GitHeaderEntry {
                        header: Section::Conflict
                    }),
                    Status(GitStatusEntry {
                        status: FileStatus::Unmerged(..),
                        ..
                    }),
                    Header(GitHeaderEntry {
                        header: Section::Staged
                    }),
                    EmptySection(Section::Staged),
                    Header(GitHeaderEntry {
                        header: Section::Unstaged
                    }),
                    EmptySection(Section::Unstaged),
                ],
            );
            panel
                .entries
                .get(1)
                .and_then(GitListEntry::status_entry)
                .cloned()
                .expect("conflict entry should exist")
        });

        panel.update_in(&mut cx, |panel, _window, cx| {
            panel.change_file_stage(true, vec![conflict_entry.clone()], cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _| {
            assert!(matches!(
                panel.entries.as_slice(),
                [
                    Header(GitHeaderEntry {
                        header: Section::Conflict
                    }),
                    Status(GitStatusEntry {
                        status: FileStatus::Unmerged(..),
                        ..
                    }),
                    Header(GitHeaderEntry {
                        header: Section::Staged
                    }),
                    EmptySection(Section::Staged),
                    Header(GitHeaderEntry {
                        header: Section::Unstaged
                    }),
                    EmptySection(Section::Unstaged),
                ]
            ));
        });

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[("conflict.rs", FileStatus::index(StatusCode::Modified))],
        );
        cx.run_until_parked();
        await_git_panel_entries(&panel, &mut cx).await;

        panel.read_with(&cx, |panel, _| {
            pretty_assertions::assert_matches!(
                panel.entries.as_slice(),
                &[
                    Header(GitHeaderEntry {
                        header: Section::Staged
                    }),
                    Status(GitStatusEntry {
                        staging: StageStatus::Staged,
                        ..
                    }),
                    Header(GitHeaderEntry {
                        header: Section::Unstaged
                    }),
                    EmptySection(Section::Unstaged),
                ],
            );
            assert_eq!(panel.entry_count, 1);
        });
    }

    #[gpui::test]
    async fn test_resolved_conflict_is_locked_against_unstaging(cx: &mut TestAppContext) {
        use GitListEntry::*;

        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "conflict.rs": "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\n",
                "staged.rs": "staged content",
                "unstaged.rs": "unstaged content",
            }),
        )
        .await;

        let unresolved_status = FileStatus::Unmerged(UnmergedStatus {
            first_head: UnmergedStatusCode::Updated,
            second_head: UnmergedStatusCode::Updated,
        });
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("conflict.rs", unresolved_status),
                ("staged.rs", FileStatus::index(StatusCode::Modified)),
                ("unstaged.rs", StatusCode::Modified.worktree()),
            ],
        );
        // With MERGE_HEAD present (an in-progress merge), a resolved conflict
        // keeps rendering under the Conflict section instead of moving to Staged.
        fs.with_git_state(path!("/project/.git").as_ref(), true, |state| {
            state.refs.insert("MERGE_HEAD".into(), "merge-sha".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                })
            });
        });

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
        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        fn stage_status_of(
            panel: &Entity<GitPanel>,
            cx: &VisualTestContext,
            path: &str,
        ) -> StageStatus {
            panel.read_with(cx, |panel, cx| {
                let repo = panel
                    .active_repository
                    .as_ref()
                    .expect("active repository should exist")
                    .read(cx);
                let entry = panel
                    .change_entries
                    .iter()
                    .find(|entry| entry.repo_path == repo_path(path))
                    .expect("entry should exist")
                    .clone();
                GitPanel::stage_status_for_entry(&entry, repo)
            })
        }

        let conflict_entry = panel.read_with(&cx, |panel, _| {
            pretty_assertions::assert_matches!(
                panel.entries.as_slice(),
                &[
                    Header(GitHeaderEntry {
                        header: Section::Conflict
                    }),
                    Status(GitStatusEntry {
                        status: FileStatus::Unmerged(..),
                        ..
                    }),
                    Header(GitHeaderEntry {
                        header: Section::Staged
                    }),
                    Status(GitStatusEntry {
                        staging: StageStatus::Staged,
                        ..
                    }),
                    Header(GitHeaderEntry {
                        header: Section::Unstaged
                    }),
                    Status(GitStatusEntry {
                        staging: StageStatus::Unstaged,
                        ..
                    }),
                ],
            );
            panel
                .entries
                .get(1)
                .and_then(GitListEntry::status_entry)
                .cloned()
                .expect("conflict entry should exist")
        });

        // Resolve the conflict: simulate what `git add` does to the status.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(
                &GitListEntry::Status(conflict_entry.clone()),
                StageIntent::Toggle,
                window,
                cx,
            );
        });
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("conflict.rs", FileStatus::index(StatusCode::Modified)),
                ("staged.rs", FileStatus::index(StatusCode::Modified)),
                ("unstaged.rs", StatusCode::Modified.worktree()),
            ],
        );
        cx.run_until_parked();
        await_git_panel_entries(&panel, &mut cx).await;

        // The resolved conflict stays in the Conflict section, staged.
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(
                panel.section_for_entry_index(
                    panel
                        .entry_by_path(&repo_path("conflict.rs"))
                        .expect("conflict entry should exist")
                ),
                Some(Section::Conflict)
            );
            assert!(
                panel.is_resolved_conflict(
                    panel.entry_by_path(&repo_path("conflict.rs")).unwrap(),
                    cx
                )
            );
        });
        assert_eq!(
            stage_status_of(&panel, &cx, "conflict.rs"),
            StageStatus::Staged
        );

        // The keyboard toggle must not unstage a resolved conflict.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = panel.entry_by_path(&repo_path("conflict.rs"));
            panel.toggle_staged_for_selected(&ToggleStaged, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            stage_status_of(&panel, &cx, "conflict.rs"),
            StageStatus::Staged
        );

        // "Unstage All" on the Staged header must skip resolved conflicts while
        // still unstaging regular staged files.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(
                &GitListEntry::Header(GitHeaderEntry {
                    header: Section::Staged,
                }),
                StageIntent::Unstage,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            stage_status_of(&panel, &cx, "staged.rs"),
            StageStatus::Unstaged
        );
        assert_eq!(
            stage_status_of(&panel, &cx, "conflict.rs"),
            StageStatus::Staged
        );

        // A shift-click range sweep anchored at the conflict must skip it too.
        let staged_entry = panel.read_with(&cx, |panel, _| {
            panel
                .change_entries
                .iter()
                .find(|entry| entry.repo_path == repo_path("staged.rs"))
                .cloned()
                .expect("staged entry should exist")
        });
        panel.update_in(&mut cx, |panel, _window, cx| {
            panel.change_file_stage(true, vec![staged_entry], cx);
        });
        cx.run_until_parked();
        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, _window, cx| {
            panel.set_bulk_staging_anchor(repo_path("conflict.rs"), cx);
            let last_index = panel.entries.len() - 1;
            panel.stage_bulk(last_index, false, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            stage_status_of(&panel, &cx, "staged.rs"),
            StageStatus::Unstaged
        );
        assert_eq!(
            stage_status_of(&panel, &cx, "conflict.rs"),
            StageStatus::Staged
        );
    }

    #[gpui::test]
    async fn test_group_by_staging_primary_action_stages_partially_staged_files(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "partial.rs": "partial content",
                "staged.rs": "staged content",
            }),
        )
        .await;

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                (
                    "partial.rs",
                    TrackedStatus {
                        index_status: StatusCode::Modified,
                        worktree_status: StatusCode::Modified,
                    }
                    .into(),
                ),
                ("staged.rs", FileStatus::index(StatusCode::Modified)),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                })
            });
        });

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        panel.read_with(&mut cx, |panel, _| {
            assert_eq!(panel.entry_count, 2);
            assert_eq!(panel.total_staged_count(), panel.entry_count);
            assert!(panel.has_unstaged_changes());
            assert!(panel.primary_changes_action_stages());
        });
    }

    #[gpui::test]
    async fn test_bulk_toggle_staged_respects_staged_section_intent(cx: &mut TestAppContext) {
        init_test(cx);

        // Enable both the Git Panel's Tree View as well as grouping the entries
        // by staging status, so we end up with both "Staged" and "Unstaged"
        // sections.
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let git_panel = settings.git_panel.get_or_insert_default();
                    git_panel.group_by = Some(GitPanelGroupBy::Staging);
                    git_panel.tree_view = Some(true);
                })
            });
        });

        let (fs, project, _workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "src": {
                    "partial.rs": "partial content",
                    "staged.rs": "staged content",
                },
            }),
            &[],
        )
        .await;

        // Set up `src/partial.rs` to be partially staged (shows up on both
        // "Staged" and "Unstaged" sections) while `src/staged.rs` to be
        // staged.
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                (
                    "src/partial.rs",
                    TrackedStatus {
                        index_status: StatusCode::Modified,
                        worktree_status: StatusCode::Modified,
                    }
                    .into(),
                ),
                ("src/staged.rs", FileStatus::index(StatusCode::Modified)),
            ],
        );
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.read_with(&cx, |panel, _| {
            let partial_staging = staging_for(panel, &repo_path("src/partial.rs"));
            let staged_staging = staging_for(panel, &repo_path("src/staged.rs"));
            assert_eq!(partial_staging, StageStatus::PartiallyStaged);
            assert_eq!(staged_staging, StageStatus::Staged);
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            // Mark both entries (`src/partial.rs` and `src/staged.rs`) while
            // setting `src/staged.rs` as the `selected_entry`, simulating the
            // context menu being deployed by right-clicking on `src/partial.rs`.
            //
            // Since the context menu will be deployed from the "Staged"
            // section, we expect the menu to offer the ability to unstage the
            // files.
            let partial_path = repo_path("src/partial.rs");
            mark_file_in_section(panel, "src/partial.rs", Section::Staged);
            mark_file_in_section(panel, "src/staged.rs", Section::Staged);
            panel.selected_entry = panel.entry_by_path_in_section(&partial_path, Section::Staged);

            let entries = panel.effective_status_entries();
            assert_eq!(entries.len(), 2);
            assert!(panel.should_unstage(SelectionTargetKind::Multiple, &entries, cx));

            // Toggle the stage status for the selected entries, so we can later
            // assert that both are now unstaged.
            panel.toggle_staged_for_selected(&git::ToggleStaged, window, cx);
        });
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.read_with(&cx, |panel, _| {
            let partial_staging = staging_for(panel, &repo_path("src/partial.rs"));
            let staged_staging = staging_for(panel, &repo_path("src/staged.rs"));
            assert_eq!(partial_staging, StageStatus::Unstaged);
            assert_eq!(staged_staging, StageStatus::Unstaged);
        });
    }

    #[gpui::test]
    async fn test_open_file_diff_uses_section_of_each_marked_entry(cx: &mut TestAppContext) {
        use workspace::Item as _;

        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                })
            });
        });

        let (fs, project, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "partial.rs": "worktree content\n",
                "unstaged.rs": "worktree content\n",
            }),
            &[],
        )
        .await;
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                (
                    "partial.rs",
                    TrackedStatus {
                        index_status: StatusCode::Modified,
                        worktree_status: StatusCode::Modified,
                    }
                    .into(),
                ),
                (
                    "unstaged.rs",
                    TrackedStatus {
                        index_status: StatusCode::Unmodified,
                        worktree_status: StatusCode::Modified,
                    }
                    .into(),
                ),
            ],
        );
        fs.with_git_state(path!("/project/.git").as_ref(), true, |state| {
            state
                .head_contents
                .insert(repo_path("partial.rs"), "head content\n".into());
            state
                .index_contents
                .insert(repo_path("partial.rs"), "index content\n".into());
            state
                .head_contents
                .insert(repo_path("unstaged.rs"), "head content\n".into());
            state
                .index_contents
                .insert(repo_path("unstaged.rs"), "head content\n".into());
        })
        .expect("fake repository should exist");
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            mark_file_in_section(panel, "partial.rs", Section::Staged);
            mark_file_in_section(panel, "partial.rs", Section::Unstaged);
            mark_file_in_section(panel, "unstaged.rs", Section::Unstaged);
            panel.selected_entry =
                panel.entry_by_path_in_section(&repo_path("partial.rs"), Section::Staged);

            let rows: Vec<(RepoPath, Option<Section>)> = panel
                .effective_file_rows()
                .into_iter()
                .map(|(entry, section)| (entry.repo_path, section))
                .collect();

            assert_eq!(
                rows,
                [
                    (repo_path("partial.rs"), Some(Section::Staged)),
                    (repo_path("partial.rs"), Some(Section::Unstaged)),
                    (repo_path("unstaged.rs"), Some(Section::Unstaged)),
                ]
            );

            panel.open_solo_diff(&menu::SecondaryConfirm, window, cx);
        });
        cx.run_until_parked();

        let mut titles = workspace.read_with(&cx, |workspace, cx| {
            workspace
                .items_of_type::<SoloDiffView>(cx)
                .map(|view| view.read(cx).tab_content_text(0, cx).to_string())
                .collect::<Vec<_>>()
        });
        titles.sort();

        assert_eq!(
            titles,
            [
                "partial.rs (Staged)".to_owned(),
                "partial.rs (Unstaged)".to_owned(),
                "unstaged.rs (Unstaged)".to_owned(),
            ]
        );
    }

    #[gpui::test]
    async fn test_open_file_diff_reuses_staged_and_unstaged_tabs(cx: &mut TestAppContext) {
        use workspace::Item as _;

        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                })
            });
        });

        let (fs, project, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "partial.rs": "worktree content\n",
            }),
            &[],
        )
        .await;
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[(
                "partial.rs",
                TrackedStatus {
                    index_status: StatusCode::Modified,
                    worktree_status: StatusCode::Modified,
                }
                .into(),
            )],
        );
        fs.with_git_state(path!("/project/.git").as_ref(), true, |state| {
            state
                .head_contents
                .insert(repo_path("partial.rs"), "head content\n".into());
            state
                .index_contents
                .insert(repo_path("partial.rs"), "index content\n".into());
        })
        .expect("fake repository should exist");
        settle_git_panel(&project, &panel, &mut cx).await;
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
        });

        let mut opened_views = HashMap::default();
        for (section, title) in [
            (Section::Staged, "partial.rs (Staged)"),
            (Section::Unstaged, "partial.rs (Unstaged)"),
            (Section::Staged, "partial.rs (Staged)"),
            (Section::Unstaged, "partial.rs (Unstaged)"),
        ] {
            panel.update_in(&mut cx, |panel, window, cx| {
                panel.selected_entry =
                    panel.entry_by_path_in_section(&repo_path("partial.rs"), section);
                panel.open_diff(&menu::Confirm, window, cx);
            });
            cx.run_until_parked();
            cx.dispatch_action(git::OpenFileDiff);
            cx.run_until_parked();

            let view = workspace.read_with(&cx, |workspace, cx| {
                workspace
                    .active_item_as::<SoloDiffView>(cx)
                    .expect("OpenFileDiff should activate a solo diff")
            });
            view.read_with(&cx, |view, cx| {
                assert_eq!(view.tab_content_text(0, cx), title);
            });
            if let Some(existing) = opened_views.get(title) {
                assert_eq!(&view, existing);
            } else {
                opened_views.insert(title, view);
            }
            workspace.read_with(&cx, |workspace, cx| {
                assert_eq!(
                    workspace.items_of_type::<SoloDiffView>(cx).count(),
                    opened_views.len()
                );
            });
        }
        assert_eq!(opened_views.len(), 2);

        for (title, view) in &opened_views {
            workspace.update_in(&mut cx, |workspace, window, cx| {
                workspace.activate_item(view, true, true, window, cx);
            });
            cx.run_until_parked();
            workspace.read_with(&cx, |workspace, cx| {
                assert_eq!(
                    workspace.active_item_as::<SoloDiffView>(cx).as_ref(),
                    Some(view)
                );
                assert_eq!(view.read(cx).tab_content_text(0, cx), *title);
                assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 2);
            });

            // With a solo diff tab active, OpenFileDiff must keep reusing that
            // tab even when the panel selection points at the other section.
            cx.dispatch_action(git::OpenFileDiff);
            cx.run_until_parked();
            workspace.read_with(&cx, |workspace, cx| {
                assert_eq!(
                    workspace.active_item_as::<SoloDiffView>(cx).as_ref(),
                    Some(view)
                );
                assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 2);
            });
        }

        let diff_views = workspace.read_with(&cx, |workspace, cx| {
            let staged_diff = workspace
                .item_of_type::<StagedDiff>(cx)
                .expect("StagedDiff should exist");
            let unstaged_diff = workspace
                .item_of_type::<UnstagedDiff>(cx)
                .expect("UnstagedDiff should exist");
            [
                (
                    Box::new(staged_diff) as Box<dyn workspace::ItemHandle>,
                    Section::Unstaged,
                    "partial.rs (Staged)",
                ),
                (
                    Box::new(unstaged_diff) as Box<dyn workspace::ItemHandle>,
                    Section::Staged,
                    "partial.rs (Unstaged)",
                ),
            ]
        });
        for (diff_view, panel_section, title) in diff_views {
            panel.update_in(&mut cx, |panel, _window, cx| {
                let selected_index = panel
                    .entry_by_path_in_section(&repo_path("partial.rs"), panel_section)
                    .expect("partial.rs should exist in both sections");
                panel.clear_marks_and_select(selected_index, cx);
            });
            workspace.update_in(&mut cx, |workspace, window, cx| {
                assert!(workspace.activate_item(diff_view.as_ref(), true, true, window, cx));
            });
            cx.run_until_parked();
            panel.read_with(&cx, |panel, _| {
                assert_eq!(
                    panel
                        .selected_entry
                        .and_then(|index| panel.section_for_entry_index(index)),
                    Some(panel_section)
                );
            });

            cx.dispatch_action(git::OpenFileDiff);
            cx.run_until_parked();
            workspace.read_with(&cx, |workspace, cx| {
                assert_eq!(
                    workspace.active_item_as::<SoloDiffView>(cx).as_ref(),
                    opened_views.get(title),
                    "OpenFileDiff should preserve the active diff's base: {title}"
                );
                assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 2);
            });
        }

        workspace.update_in(&mut cx, |workspace, window, cx| {
            ProjectDiff::deploy_at(workspace, None, window, cx);
        });
        cx.run_until_parked();
        panel.update_in(&mut cx, |panel, _window, cx| {
            let selected_index = panel
                .entry_by_path_in_section(&repo_path("partial.rs"), Section::Staged)
                .expect("partial.rs should have staged changes");
            panel.clear_marks_and_select(selected_index, cx);
        });
        cx.dispatch_action(git::OpenFileDiff);
        cx.run_until_parked();
        workspace.read_with(&cx, |workspace, cx| {
            let view = workspace
                .active_item_as::<SoloDiffView>(cx)
                .expect("OpenFileDiff should activate a solo diff");
            assert_eq!(view.read(cx).tab_content_text(0, cx), "partial.rs");
            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 3);
        });
    }

    #[gpui::test]
    async fn test_group_by_staging_open_diff_uses_section_diff(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(search::buffer_search::init);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "partial.rs": "partial content",
            }),
        )
        .await;

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[(
                "partial.rs",
                TrackedStatus {
                    index_status: StatusCode::Modified,
                    worktree_status: StatusCode::Modified,
                }
                .into(),
            )],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        let project_path = project.read_with(&cx, |project, cx| {
            project
                .find_project_path(path!("/project/partial.rs"), cx)
                .expect("partial.rs should have a project path")
        });

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                })
            });
        });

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
        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry =
                panel.entry_by_path_in_section(&repo_path("partial.rs"), Section::Staged);
            panel.open_diff(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();

        workspace.read_with(&cx, |workspace, cx| {
            let staged_diff = workspace
                .active_item_as::<StagedDiff>(cx)
                .expect("StagedDiff should be active");
            assert_eq!(staged_diff.project_path(cx), Some(project_path.clone()));
            assert_eq!(workspace.items_of_type::<StagedDiff>(cx).count(), 1);
            assert_eq!(workspace.items_of_type::<UnstagedDiff>(cx).count(), 0);
            assert_eq!(workspace.items_of_type::<ProjectDiff>(cx).count(), 0);
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_solo_diff(&menu::SecondaryConfirm, window, cx);
        });
        cx.run_until_parked();

        let search_bar = workspace.update_in(&mut cx, |workspace, window, cx| {
            let search_bar = cx.new(|cx| BufferSearchBar::new(None, window, cx));
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar().update(cx, |toolbar, cx| {
                    toolbar.add_item(search_bar.clone(), window, cx)
                });
            });
            search_bar
        });

        let split_editor = workspace.read_with(&cx, |workspace, cx| {
            let solo_diff = workspace
                .active_item_as::<SoloDiffView>(cx)
                .expect("SoloDiffView should be active");
            assert_eq!(solo_diff.project_path(cx), Some(project_path.clone()));
            let searchable = solo_diff
                .read(cx)
                .as_searchable(&solo_diff, cx)
                .expect("SoloDiffView should expose its editor to buffer search");
            let split_editor = searchable
                .act_as_type(TypeId::of::<SplittableEditor>(), cx)
                .and_then(|entity| entity.downcast::<SplittableEditor>().ok())
                .expect("the split editor should be the searchable item");
            assert_eq!(workspace.items_of_type::<StagedDiff>(cx).count(), 1);
            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 1);
            split_editor
        });

        let mut search_bar_events = cx.events::<ToolbarItemEvent, BufferSearchBar>(&search_bar);
        cx.dispatch_action(Deploy::find());
        cx.run_until_parked();
        cx.read(|cx| assert!(!search_bar.read(cx).is_dismissed()));
        assert_eq!(
            search_bar_events
                .try_recv()
                .expect("search bar location event"),
            ToolbarItemEvent::ChangeLocation(ToolbarItemLocation::Secondary)
        );

        search_bar
            .update_in(&mut cx, |search_bar, window, cx| {
                search_bar.search("partial", None, false, window, cx)
            })
            .await
            .expect("buffer search should complete");

        let focused_editor = cx.read(|cx| split_editor.read(cx).focused_editor().clone());
        focused_editor.update_in(&mut cx, |editor, _window, cx| {
            assert_eq!(editor.search_background_highlights(cx).len(), 1);
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry =
                panel.entry_by_path_in_section(&repo_path("partial.rs"), Section::Unstaged);
            panel.open_diff(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();

        workspace.read_with(&cx, |workspace, cx| {
            let unstaged_diff = workspace
                .active_item_as::<UnstagedDiff>(cx)
                .expect("UnstagedDiff should be active");
            assert_eq!(unstaged_diff.project_path(cx), Some(project_path));
            assert_eq!(workspace.items_of_type::<StagedDiff>(cx).count(), 1);
            assert_eq!(workspace.items_of_type::<UnstagedDiff>(cx).count(), 1);
            assert_eq!(workspace.items_of_type::<ProjectDiff>(cx).count(), 0);
        });
    }

    #[gpui::test]
    async fn test_bulk_staging(cx: &mut TestAppContext) {
        use GitListEntry::*;

        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}",
                        "lib.rs": "pub fn hello() {}",
                        "utils.rs": "pub fn util() {}"
                    },
                    "tests": {
                        "test.rs": "fn test() {}"
                    },
                    "new_file.txt": "new content",
                    "another_new.rs": "// new file",
                    "conflict.txt": "conflicted content"
                }
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[
                ("src/main.rs", StatusCode::Modified.worktree()),
                ("src/lib.rs", StatusCode::Modified.worktree()),
                ("tests/test.rs", StatusCode::Modified.worktree()),
                ("new_file.txt", FileStatus::Untracked),
                ("another_new.rs", FileStatus::Untracked),
                ("src/utils.rs", FileStatus::Untracked),
                (
                    "conflict.txt",
                    UnmergedStatus {
                        first_head: UnmergedStatusCode::Updated,
                        second_head: UnmergedStatusCode::Updated,
                    }
                    .into(),
                ),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.section_file_counts.get(&Section::Conflict), Some(&1));
            assert_eq!(panel.section_file_counts.get(&Section::Tracked), Some(&3));
            assert_eq!(panel.section_file_counts.get(&Section::New), Some(&3));
        });
        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Conflict }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
            ],
        );

        let second_status_entry = entries[3].clone();
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&second_status_entry, StageIntent::Toggle, window, cx);
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(7);
            panel.stage_range(&git::StageRange, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Conflict }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
            ],
        );

        let third_status_entry = entries[4].clone();
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&third_status_entry, StageIntent::Toggle, window, cx);
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(9);
            panel.stage_range(&git::StageRange, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Conflict }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
            ],
        );
    }

    #[gpui::test]
    async fn test_bulk_staging_with_sort_by_paths(cx: &mut TestAppContext) {
        use GitListEntry::*;

        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}",
                        "lib.rs": "pub fn hello() {}",
                        "utils.rs": "pub fn util() {}"
                    },
                    "tests": {
                        "test.rs": "fn test() {}"
                    },
                    "new_file.txt": "new content",
                    "another_new.rs": "// new file",
                    "conflict.txt": "conflicted content"
                }
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[
                ("src/main.rs", StatusCode::Modified.worktree()),
                ("src/lib.rs", StatusCode::Modified.worktree()),
                ("tests/test.rs", StatusCode::Modified.worktree()),
                ("new_file.txt", FileStatus::Untracked),
                ("another_new.rs", FileStatus::Untracked),
                ("src/utils.rs", FileStatus::Untracked),
                (
                    "conflict.txt",
                    UnmergedStatus {
                        first_head: UnmergedStatusCode::Updated,
                        second_head: UnmergedStatusCode::Updated,
                    }
                    .into(),
                ),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Conflict }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
            ],
        );

        assert_entry_paths(
            &entries,
            &[
                None,
                Some("conflict.txt"),
                None,
                Some("src/lib.rs"),
                Some("src/main.rs"),
                Some("tests/test.rs"),
                None,
                Some("another_new.rs"),
                Some("new_file.txt"),
                Some("src/utils.rs"),
            ],
        );

        let second_status_entry = entries[3].clone();
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&second_status_entry, StageIntent::Toggle, window, cx);
        });

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::None);
                })
            });
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(7);
            panel.stage_range(&git::StageRange, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Status(GitStatusEntry { status: FileStatus::Untracked, staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Unmerged(..), staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Untracked, staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Tracked(..), staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { status: FileStatus::Tracked(..), staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Untracked, staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Tracked(..), staging: StageStatus::Unstaged, .. }),
            ],
        );

        assert_entry_paths(
            &entries,
            &[
                Some("another_new.rs"),
                Some("conflict.txt"),
                Some("new_file.txt"),
                Some("src/lib.rs"),
                Some("src/main.rs"),
                Some("src/utils.rs"),
                Some("tests/test.rs"),
            ],
        );

        let third_status_entry = entries[4].clone();
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&third_status_entry, StageIntent::Toggle, window, cx);
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(9);
            panel.stage_range(&git::StageRange, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Status(GitStatusEntry { status: FileStatus::Untracked, staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Unmerged(..), staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Untracked, staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Tracked(..), staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { status: FileStatus::Tracked(..), staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { status: FileStatus::Untracked, staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { status: FileStatus::Tracked(..), staging: StageStatus::Unstaged, .. }),
            ],
        );

        assert_entry_paths(
            &entries,
            &[
                Some("another_new.rs"),
                Some("conflict.txt"),
                Some("new_file.txt"),
                Some("src/lib.rs"),
                Some("src/main.rs"),
                Some("src/utils.rs"),
                Some("tests/test.rs"),
            ],
        );
    }

    #[gpui::test]
    async fn test_amend_commit_message_handling(cx: &mut TestAppContext) {
        init_test(cx);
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

        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[("src/main.rs", StatusCode::Modified.worktree())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let panel = workspace.update_in(cx, GitPanel::new);

        // Test: User has commit message, enables amend (saves message), then disables (restores message)
        panel.update(cx, |panel, cx| {
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, "Initial commit message")], None, cx);
            });

            panel.set_amend_pending(true, cx);
            assert!(panel.original_commit_message.is_some());

            panel.set_amend_pending(false, cx);
            let current_message = panel.commit_message_buffer(cx).read(cx).text();
            assert_eq!(current_message, "Initial commit message");
            assert!(panel.original_commit_message.is_none());
        });

        // Test: User has empty commit message, enables amend, then disables (clears message)
        panel.update(cx, |panel, cx| {
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, "")], None, cx);
            });

            panel.set_amend_pending(true, cx);
            assert!(panel.original_commit_message.is_none());

            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, "Previous commit message")], None, cx);
            });

            panel.set_amend_pending(false, cx);
            let current_message = panel.commit_message_buffer(cx).read(cx).text();
            assert_eq!(current_message, "");
        });
    }

    #[gpui::test]
    async fn test_commit_message_restored_after_reconnect(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project-a": {
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                },
                "project-b": {
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                }
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/root/project-a/.git")),
            &[("src/main.rs", StatusCode::Modified.worktree())],
        );
        fs.set_status_for_repo(
            Path::new(path!("/root/project-b/.git")),
            &[("src/main.rs", StatusCode::Modified.worktree())],
        );

        let project = Project::test(
            fs.clone(),
            [
                Path::new(path!("/root/project-a")),
                Path::new(path!("/root/project-b")),
            ],
            cx,
        )
        .await;
        let (repository_a, repository_b) = project.read_with(cx, |project, cx| {
            let git_store = project.git_store().clone();
            let mut repository_a = None;
            let mut repository_b = None;
            for repository in git_store.read(cx).repositories().values() {
                let work_directory_abs_path = &repository.read(cx).work_directory_abs_path;
                if work_directory_abs_path.as_ref() == Path::new(path!("/root/project-a")) {
                    repository_a = Some(repository.clone());
                } else if work_directory_abs_path.as_ref() == Path::new(path!("/root/project-b")) {
                    repository_b = Some(repository.clone());
                }
            }
            (
                repository_a.expect("should have repository for project-a"),
                repository_b.expect("should have repository for project-b"),
            )
        });
        repository_a.update(cx, |repository, cx| repository.set_as_active_repository(cx));

        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        register_git_commit_language(&project, cx);
        let panel = workspace.update_in(cx, GitPanel::new);
        cx.run_until_parked();

        let message_a = "Restore repository A message";
        panel.update(cx, |panel, cx| {
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, message_a)], None, cx);
            });
        });

        repository_b.update(cx, |repository, cx| repository.set_as_active_repository(cx));
        cx.run_until_parked();

        let message_b = "Restore repository B message";
        let serialized_panel = panel.update(cx, |panel, cx| {
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, message_b)], None, cx);
            });

            SerializedGitPanel {
                signoff_enabled: false,
                commit_messages: panel.serialized_commit_messages(cx),
                commit_editor_collapsed: None,
            }
        });

        for repository in [&repository_a, &repository_b] {
            let buffer = repository.read_with(cx, |repository, _| {
                repository
                    .commit_message_buffer()
                    .expect("repository commit message buffer should be open")
                    .clone()
            });
            buffer.update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, "")], None, cx);
            });
        }

        let restored_panel = workspace.update_in(cx, |workspace, window, cx| {
            GitPanel::new_with_serialized_panel(workspace, Some(serialized_panel), window, cx)
        });
        cx.run_until_parked();

        restored_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.commit_message_buffer(cx).read(cx).text(), message_b);
        });

        repository_a.update(cx, |repository, cx| repository.set_as_active_repository(cx));
        cx.run_until_parked();

        restored_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.commit_message_buffer(cx).read(cx).text(), message_a);
        });

        restored_panel.update(cx, |panel, cx| {
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, "")], None, cx);
            });
        });

        let mismatched_serialized_panel = SerializedGitPanel {
            signoff_enabled: false,
            commit_editor_collapsed: None,
            commit_messages: BTreeMap::from_iter([(
                path!("/root/other-project").to_string(),
                SerializedCommitMessage {
                    message: Some(message_a.to_string()),
                    original_message: None,
                    ..Default::default()
                },
            )]),
        };
        let mismatched_panel = workspace.update_in(cx, |workspace, window, cx| {
            GitPanel::new_with_serialized_panel(
                workspace,
                Some(mismatched_serialized_panel),
                window,
                cx,
            )
        });
        cx.run_until_parked();

        mismatched_panel.read_with(cx, |panel, cx| {
            // The draft is not restored because the serialized work directory
            // does not match the active repository, so it cannot leak across
            // repositories.
            assert_eq!(panel.commit_message_buffer(cx).read(cx).text(), "");
        });
    }

    #[gpui::test]
    async fn test_commit_template_applied_fresh_after_template_file_change(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    ".git": {},
                    "src": { "main.rs": "fn main() {}" }
                }
            }),
        )
        .await;
        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[("src/main.rs", StatusCode::Modified.worktree())],
        );
        fs.with_git_state(Path::new(path!("/root/project/.git")), false, |state| {
            state.commit_template = Some(GitCommitTemplate {
                template: "Template1\n".to_string(),
            })
        })
        .unwrap();

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let repository = project.read_with(cx, |project, cx| {
            project
                .git_store()
                .read(cx)
                .repositories()
                .values()
                .next()
                .unwrap()
                .clone()
        });
        repository.update(cx, |repository, cx| repository.set_as_active_repository(cx));

        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        register_git_commit_language(&project, cx);

        let panel = workspace.update_in(cx, GitPanel::new);
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.commit_message_buffer(cx).read(cx).text(),
                "Template1\n",
                "template should be applied initially"
            );
        });

        // Update the commit template returned by the fake git repository and
        // simulate restart: empty the active commit buffer and reload the panel
        // from the same serialized state the previous session would have written.
        fs.with_git_state(Path::new(path!("/root/project/.git")), false, |state| {
            state.commit_template = Some(GitCommitTemplate {
                template: "Template2\n".to_string(),
            })
        })
        .unwrap();
        let serialized_panel = panel.update(cx, |panel, cx| SerializedGitPanel {
            signoff_enabled: false,
            commit_messages: panel.serialized_commit_messages(cx),
            commit_editor_collapsed: None,
        });
        let buffer = repository.read_with(cx, |repository, _| {
            repository.commit_message_buffer().unwrap().clone()
        });
        buffer.update(cx, |buffer, cx| {
            let start = buffer.anchor_before(0);
            let end = buffer.anchor_after(buffer.len());
            buffer.edit([(start..end, "")], None, cx);
        });

        let restored_panel = workspace.update_in(cx, |workspace, window, cx| {
            GitPanel::new_with_serialized_panel(workspace, Some(serialized_panel), window, cx)
        });
        cx.run_until_parked();

        restored_panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.commit_message_buffer(cx).read(cx).text(),
                "Template2\n",
                "updated commit template should be re-applied across restarts"
            );
        });
    }

    #[gpui::test]
    async fn test_user_draft_preserved_when_template_changes(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    ".git": {},
                    "src": { "main.rs": "fn main() {}" }
                }
            }),
        )
        .await;
        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[("src/main.rs", StatusCode::Modified.worktree())],
        );
        fs.with_git_state(Path::new(path!("/root/project/.git")), false, |state| {
            state.commit_template = Some(GitCommitTemplate {
                template: "Template1\n".to_string(),
            })
        })
        .unwrap();

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let repository = project.read_with(cx, |project, cx| {
            project
                .git_store()
                .read(cx)
                .repositories()
                .values()
                .next()
                .unwrap()
                .clone()
        });
        repository.update(cx, |repository, cx| repository.set_as_active_repository(cx));

        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        register_git_commit_language(&project, cx);

        let panel = workspace.update_in(cx, GitPanel::new);
        cx.run_until_parked();

        // User edits the buffer after the template was applied.
        let user_message = "fix: my actual commit\n";
        panel.update(cx, |panel, cx| {
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, user_message)], None, cx);
            });
        });

        // The commit template returned by the fake git repository changes
        // after the user has already started typing. We must not clobber the
        // user's draft.
        fs.with_git_state(Path::new(path!("/root/project/.git")), false, |state| {
            state.commit_template = Some(GitCommitTemplate {
                template: "Template2\n".to_string(),
            })
        })
        .unwrap();
        let serialized_panel = panel.update(cx, |panel, cx| SerializedGitPanel {
            signoff_enabled: false,
            commit_messages: panel.serialized_commit_messages(cx),
            commit_editor_collapsed: None,
        });

        // Simulate a restart and restore from the serialized state.
        let buffer = repository.read_with(cx, |repository, _| {
            repository.commit_message_buffer().unwrap().clone()
        });
        buffer.update(cx, |buffer, cx| {
            let start = buffer.anchor_before(0);
            let end = buffer.anchor_after(buffer.len());
            buffer.edit([(start..end, "")], None, cx);
        });

        let restored_panel = workspace.update_in(cx, |workspace, window, cx| {
            GitPanel::new_with_serialized_panel(workspace, Some(serialized_panel), window, cx)
        });
        cx.run_until_parked();

        restored_panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.commit_message_buffer(cx).read(cx).text(),
                user_message,
                "user-typed draft must be restored verbatim, never overwritten by a later template"
            );
        });
    }

    #[gpui::test]
    async fn test_pending_commit_state_is_per_repository(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project-a": {
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                },
                "project-b": {
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                }
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/root/project-a/.git")),
            &[("src/main.rs", StatusCode::Modified.worktree())],
        );
        fs.set_status_for_repo(
            Path::new(path!("/root/project-b/.git")),
            &[("src/main.rs", StatusCode::Modified.worktree())],
        );

        let project = Project::test(
            fs.clone(),
            [
                Path::new(path!("/root/project-a")),
                Path::new(path!("/root/project-b")),
            ],
            cx,
        )
        .await;
        let (repository_a, repository_b) = project.read_with(cx, |project, cx| {
            let git_store = project.git_store().clone();
            let mut repository_a = None;
            let mut repository_b = None;
            for repository in git_store.read(cx).repositories().values() {
                let work_directory_abs_path = &repository.read(cx).work_directory_abs_path;
                if work_directory_abs_path.as_ref() == Path::new(path!("/root/project-a")) {
                    repository_a = Some(repository.clone());
                } else if work_directory_abs_path.as_ref() == Path::new(path!("/root/project-b")) {
                    repository_b = Some(repository.clone());
                }
            }
            (
                repository_a.expect("should have repository for project-a"),
                repository_b.expect("should have repository for project-b"),
            )
        });
        repository_a.update(cx, |repository, cx| repository.set_as_active_repository(cx));

        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        register_git_commit_language(&project, cx);
        let panel = workspace.update_in(cx, GitPanel::new);
        cx.run_until_parked();

        // Enter an amend on repository A, then simulate the amend flow loading
        // the last commit message into the editor.
        panel.update(cx, |panel, cx| {
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, "Draft for A")], None, cx);
            });
            panel.set_amend_pending(true, cx);
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                let start = buffer.anchor_before(0);
                let end = buffer.anchor_after(buffer.len());
                buffer.edit([(start..end, "Amended message")], None, cx);
            });
            assert!(panel.amend_pending());
            panel.set_skip_hooks_enabled(true, cx);
            assert!(panel.skip_hooks_enabled());
        });

        // Switching the active repository away exits the amend state instead of
        // carrying it over to repository B.
        repository_b.update(cx, |repository, cx| repository.set_as_active_repository(cx));
        cx.run_until_parked();

        panel.update(cx, |panel, cx| {
            assert!(!panel.amend_pending());
            assert!(!panel.skip_hooks_enabled());
            // Only the active repository may serialize a pending amend, and we
            // just left repository A's amend, so nothing is left pending.
            let serialized = panel.serialized_commit_messages(cx);
            assert!(serialized.values().all(|message| !message.amend_pending));
        });

        // Repository A's pre-amend draft is restored, discarding the amend edit.
        let buffer_a = repository_a.read_with(cx, |repository, _| {
            repository
                .commit_message_buffer()
                .expect("repository commit message buffer should be open")
                .clone()
        });
        buffer_a.read_with(cx, |buffer, _| {
            assert_eq!(buffer.text(), "Draft for A");
        });
    }

    #[gpui::test]
    async fn test_amend(cx: &mut TestAppContext) {
        init_test(cx);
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

        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[("src/main.rs", StatusCode::Modified.worktree())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        // Wait for the project scanning to finish so that `head_commit(cx)` is
        // actually set, otherwise no head commit would be available from which
        // to fetch the latest commit message from.
        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);
        panel.read_with(cx, |panel, cx| {
            assert!(panel.active_repository.is_some());
            assert!(panel.head_commit(cx).is_some());
        });

        panel.update_in(cx, |panel, window, cx| {
            // Update the commit editor's message to ensure that its contents
            // are later restored, after amending is finished.
            panel.commit_message_buffer(cx).update(cx, |buffer, cx| {
                buffer.set_text("refactor: update main.rs", cx);
            });

            // Start amending the previous commit.
            panel.focus_editor(&Default::default(), window, cx);
            panel.on_amend(&Amend, window, cx);
        });

        // Since `GitPanel.amend` attempts to fetch the latest commit message in
        // a background task, we need to wait for it to complete before being
        // able to assert that the commit message editor's state has been
        // updated.
        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            assert_eq!(
                panel.commit_message_buffer(cx).read(cx).text(),
                "initial commit"
            );
            assert_eq!(
                panel.original_commit_message,
                Some("refactor: update main.rs".to_string())
            );

            // Finish amending the previous commit.
            panel.focus_editor(&Default::default(), window, cx);
            panel.on_amend(&Amend, window, cx);
        });

        // Since the actual commit logic is run in a background task, we need to
        // await its completion to actually ensure that the commit message
        // editor's contents are set to the original message and haven't been
        // cleared.
        cx.run_until_parked();

        panel.update_in(cx, |panel, _window, cx| {
            // After amending, the commit editor's message should be restored to
            // the original message.
            assert_eq!(
                panel.commit_message_buffer(cx).read(cx).text(),
                "refactor: update main.rs"
            );
            assert!(panel.original_commit_message.is_none());
        });
    }

    #[gpui::test]
    async fn test_open_diff(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "tracked": "tracked\n",
                "untracked": "\n",
            }),
        )
        .await;

        fs.set_head_and_index_for_repo(
            path!("/project/.git").as_ref(),
            &[("tracked", "old tracked\n".into())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let panel = workspace.update_in(cx, GitPanel::new);

        // Disable status grouping and wait for entries to be updated,
        // as there should no longer be separators between Tracked and Untracked
        // files.
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::None);
                })
            });
        });

        cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        })
        .await;

        // Confirm that `Open Diff` still works for the untracked file, updating
        // the Project Diff's active path.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(1);
            panel.open_diff(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _window, cx| {
            let active_path = workspace
                .item_of_type::<ProjectDiff>(cx)
                .expect("ProjectDiff should exist")
                .read(cx)
                .active_project_path(cx)
                .expect("active_project_path should exist");

            assert_eq!(active_path.path, rel_path("untracked").into_arc());
        });
    }

    #[gpui::test]
    async fn test_remote_operation_serialization(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let panel = workspace.update_in(cx, GitPanel::new);

        panel.update(cx, |panel, cx| {
            // The first remote operation starts and records its kind, which the
            // button uses to render an "in progress" tooltip.
            assert!(panel.start_remote_operation(RemoteOperationKind::Fetch, cx));
            assert!(matches!(
                panel.pending_remote_operation,
                Some(RemoteOperationKind::Fetch)
            ));

            // A second remote operation is refused while one is pending, even a
            // different kind: we serialize all remote ops.
            assert!(!panel.start_remote_operation(RemoteOperationKind::Push, cx));

            // Clearing the pending operation re-opens the gate.
            panel.clear_remote_operation(cx);
            assert!(panel.pending_remote_operation.is_none());
            assert!(panel.start_remote_operation(RemoteOperationKind::Pull, cx));
        });
    }

    #[gpui::test]
    async fn test_tree_view_without_status_grouping_combines_statuses(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "src": {
                    "main.rs": "fn main() {}",
                    "utils.rs": "pub fn util() {}",
                },
                "tests": {
                    "main_test.rs": "#[test] fn test_main() {}",
                },
            }),
        )
        .await;

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("src/main.rs", StatusCode::Modified.worktree()),
                ("src/utils.rs", FileStatus::Untracked),
                ("tests/main_test.rs", StatusCode::Modified.worktree()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let git_panel = settings.git_panel.get_or_insert_default();
                    git_panel.tree_view = Some(true);
                    git_panel.group_by = Some(GitPanelGroupBy::None);
                })
            });
        });

        let panel = workspace.update_in(cx, GitPanel::new);
        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });

        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        panel.read_with(cx, |panel, _| {
            assert!(
                panel
                    .entries
                    .iter()
                    .all(|entry| !matches!(entry, GitListEntry::Header(_))),
                "status headers should not be shown when grouping is disabled",
            );

            let tree_state = panel
                .view_mode
                .tree_state()
                .expect("tree view state should exist");
            let src_key = panel
                .entries
                .iter()
                .find_map(|entry| match entry {
                    GitListEntry::Directory(dir) if dir.key.path == repo_path("src") => {
                        Some(&dir.key)
                    }
                    _ => None,
                })
                .expect("src directory should exist in tree view");
            let src_descendants = tree_state
                .directory_descendants
                .get(src_key)
                .expect("src descendants should be tracked");

            assert!(
                src_descendants
                    .iter()
                    .any(|entry| entry.repo_path == repo_path("src/main.rs"))
            );
            assert!(
                src_descendants
                    .iter()
                    .any(|entry| entry.repo_path == repo_path("src/utils.rs"))
            );
        });
    }

    #[gpui::test]
    async fn test_tree_view_reveals_collapsed_parent_on_select_entry_by_path(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "src": {
                    "a": {
                        "foo.rs": "fn foo() {}",
                    },
                    "b": {
                        "bar.rs": "fn bar() {}",
                    },
                },
            }),
        )
        .await;

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("src/a/foo.rs", StatusCode::Modified.worktree()),
                ("src/b/bar.rs", StatusCode::Modified.worktree()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });

        let panel = workspace.update_in(cx, GitPanel::new);

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let src_key = panel.read_with(cx, |panel, _| {
            panel
                .entries
                .iter()
                .find_map(|entry| match entry {
                    GitListEntry::Directory(dir) if dir.key.path == repo_path("src") => {
                        Some(dir.key.clone())
                    }
                    _ => None,
                })
                .expect("src directory should exist in tree view")
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_directory(&src_key, window, cx);
        });

        panel.read_with(cx, |panel, _| {
            let state = panel
                .view_mode
                .tree_state()
                .expect("tree view state should exist");
            assert_eq!(state.expanded_dirs.get(&src_key).copied(), Some(false));
        });

        let worktree_id =
            cx.read(|cx| project.read(cx).worktrees(cx).next().unwrap().read(cx).id());
        let project_path = ProjectPath {
            worktree_id,
            path: RelPath::from_unix_str("src/a/foo.rs").unwrap().into_arc(),
        };

        panel.update_in(cx, |panel, window, cx| {
            panel.select_entry_by_path(project_path, window, cx);
        });

        panel.read_with(cx, |panel, _| {
            let state = panel
                .view_mode
                .tree_state()
                .expect("tree view state should exist");
            assert_eq!(state.expanded_dirs.get(&src_key).copied(), Some(true));

            let selected_ix = panel.selected_entry.expect("selection should be set");
            assert!(state.logical_indices.contains(&selected_ix));

            let selected_entry = panel
                .entries
                .get(selected_ix)
                .and_then(|entry| entry.status_entry())
                .expect("selected entry should be a status entry");
            assert_eq!(selected_entry.repo_path, repo_path("src/a/foo.rs"));
        });
    }

    #[gpui::test]
    async fn test_tree_view_select_next_at_last_visible_collapsed_directory(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "bar": {
                    "bar1.py": "print('bar1')",
                    "bar2.py": "print('bar2')",
                },
                "foo": {
                    "foo1.py": "print('foo1')",
                    "foo2.py": "print('foo2')",
                },
                "foobar.py": "print('foobar')",
            }),
        )
        .await;

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("bar/bar1.py", StatusCode::Modified.worktree()),
                ("bar/bar2.py", StatusCode::Modified.worktree()),
                ("foo/foo1.py", StatusCode::Modified.worktree()),
                ("foo/foo2.py", StatusCode::Modified.worktree()),
                ("foobar.py", FileStatus::Untracked),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });

        let panel = workspace.update_in(cx, GitPanel::new);
        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });

        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let foo_key = panel.read_with(cx, |panel, _| {
            panel
                .entries
                .iter()
                .find_map(|entry| match entry {
                    GitListEntry::Directory(dir) if dir.key.path == repo_path("foo") => {
                        Some(dir.key.clone())
                    }
                    _ => None,
                })
                .expect("foo directory should exist in tree view")
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_directory(&foo_key, window, cx);
        });

        let foo_idx = panel.read_with(cx, |panel, _| {
            let state = panel
                .view_mode
                .tree_state()
                .expect("tree view state should exist");
            assert_eq!(state.expanded_dirs.get(&foo_key).copied(), Some(false));

            let foo_idx = panel
                .entries
                .iter()
                .enumerate()
                .find_map(|(index, entry)| match entry {
                    GitListEntry::Directory(dir) if dir.key.path == repo_path("foo") => Some(index),
                    _ => None,
                })
                .expect("foo directory should exist in tree view");

            let foo_logical_idx = state
                .logical_indices
                .iter()
                .position(|&index| index == foo_idx)
                .expect("foo directory should be visible");
            let next_logical_idx = state.logical_indices[foo_logical_idx + 1];
            assert!(matches!(
                panel.entries.get(next_logical_idx),
                Some(GitListEntry::Header(GitHeaderEntry {
                    header: Section::New
                }))
            ));

            foo_idx
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(foo_idx);
            panel.select_next(&menu::SelectNext, window, cx);
        });

        panel.read_with(cx, |panel, _| {
            let selected_idx = panel.selected_entry.expect("selection should be set");
            let selected_entry = panel
                .entries
                .get(selected_idx)
                .and_then(|entry| entry.status_entry())
                .expect("selected entry should be a status entry");
            assert_eq!(selected_entry.repo_path, repo_path("foobar.py"));
        });
    }

    #[gpui::test]
    async fn test_tree_view_select_first_skips_collapsed_section(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });

        let (_, _, _, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "modified.rs": "fn main() {}",
            }),
            &[("modified.rs", StatusCode::Modified)],
        )
        .await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = None;
            panel.toggle_section_collapsed(Section::Tracked, window, cx);

            let state = panel
                .view_mode
                .tree_state()
                .expect("tree view state should exist");
            assert_eq!(state.logical_indices, [0]);
            assert!(panel.selected_entry.is_none());

            panel.toggle_section_collapsed(Section::Tracked, window, cx);

            let selected_entry = panel
                .get_selected_entry()
                .and_then(GitListEntry::status_entry)
                .expect("the first visible file should be selected");
            assert_eq!(selected_entry.repo_path, repo_path("modified.rs"));
        });
    }

    fn assert_entry_paths(entries: &[GitListEntry], expected_paths: &[Option<&str>]) {
        assert_eq!(entries.len(), expected_paths.len());
        for (entry, expected_path) in entries.iter().zip(expected_paths) {
            assert_eq!(
                entry.status_entry().map(|status| status
                    .repo_path
                    .as_ref()
                    .as_std_path()
                    .to_string_lossy()
                    .to_string()),
                expected_path.map(|s| s.to_string())
            );
        }
    }

    #[test]
    fn test_compress_diff_no_truncation() {
        let diff = indoc! {"
            --- a/file.txt
            +++ b/file.txt
            @@ -1,2 +1,2 @@
            -old
            +new
        "};
        let result = GitPanel::compress_commit_diff(diff, 1000);
        assert_eq!(result, diff);
    }

    #[test]
    fn test_compress_diff_truncate_long_lines() {
        let long_line = "🦀".repeat(300);
        let diff = indoc::formatdoc! {"
            --- a/file.txt
            +++ b/file.txt
            @@ -1,2 +1,3 @@
             context
            +{}
             more context
        ", long_line};
        let result = GitPanel::compress_commit_diff(&diff, 100);
        assert!(result.contains("...[truncated]"));
        assert!(result.len() < diff.len());
    }

    #[test]
    fn test_compress_diff_truncate_hunks() {
        let diff = indoc! {"
            --- a/file.txt
            +++ b/file.txt
            @@ -1,2 +1,2 @@
             context
            -old1
            +new1
            @@ -5,2 +5,2 @@
             context 2
            -old2
            +new2
            @@ -10,2 +10,2 @@
             context 3
            -old3
            +new3
        "};
        let result = GitPanel::compress_commit_diff(diff, 100);
        let expected = indoc! {"
            --- a/file.txt
            +++ b/file.txt
            @@ -1,2 +1,2 @@
             context
            -old1
            +new1
            [...skipped 2 hunks...]
        "};
        assert_eq!(result, expected);
    }

    #[test]
    fn test_commit_message_prompt_includes_user_agents_md_before_project_rules() {
        let prompt = GitPanel::build_commit_message_prompt(
            "Write a commit message.",
            Some("Use terse commit messages."),
            Some("Use the git_ui prefix."),
            Some("Follow the configured commit message format."),
            &[
                "fix: preserve commit context".to_string(),
                "feat: improve commit generation\n\nRelease Notes:\n\n- Improved commit suggestions"
                    .to_string(),
            ],
            "Update generated message",
            "diff --git a/file b/file",
        );

        assert!(prompt.contains("Use terse commit messages."));
        assert!(prompt.contains("Use the git_ui prefix."));
        assert!(prompt.contains("Follow the configured commit message format."));
        assert!(prompt.contains("fix: preserve commit context"));
        assert!(prompt.contains("- Improved commit suggestions"));
        assert!(prompt.contains("Update generated message"));
        assert!(prompt.contains("diff --git a/file b/file"));

        let user_agents_md_index = prompt.find("<rules>").unwrap();
        let project_rules_index = prompt.find("<project_rules>").unwrap();
        let instructions_index = prompt.find("<commit_message_instructions>").unwrap();
        let recent_commits_index = prompt.find("<recent_commit_messages>").unwrap();
        assert!(user_agents_md_index < project_rules_index);
        assert!(project_rules_index < instructions_index);
        assert!(instructions_index < recent_commits_index);
        assert!(
            prompt.find("fix: preserve commit context").unwrap()
                < prompt.find("feat: improve commit generation").unwrap()
        );
    }

    #[test]
    fn test_commit_message_prompt_omits_blank_instructions() {
        let prompt = GitPanel::build_commit_message_prompt(
            "Write a commit message.",
            None,
            None,
            Some("   \n  "),
            &[],
            "",
            "diff --git a/file b/file",
        );

        assert!(!prompt.contains("<commit_message_instructions>"));
    }

    #[gpui::test]
    async fn test_generate_commit_message_preserves_draft_until_first_text(
        cx: &mut TestAppContext,
    ) {
        use language_model::fake_provider::FakeLanguageModelProvider;

        init_test(cx);
        let (_, _, _workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({".git": {}, "file": "modified"}),
            &[("file", StatusCode::Modified)],
        )
        .await;
        let provider = Arc::new(FakeLanguageModelProvider::default());
        let model = provider.model("fake");
        cx.update(|_, cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
                registry.set_commit_message_model(Some(model.clone()), cx);
            });
        });
        let buffer = panel.read_with(&cx, |panel, cx| panel.commit_message_buffer(cx));
        buffer.update(&mut cx, |buffer, cx| buffer.set_text("Draft subject", cx));

        panel.update(&mut cx, |panel, cx| panel.generate_commit_message(cx));
        cx.executor().run_until_parked();
        provider.send_last_error(&model, anyhow::anyhow!("provider unavailable"));
        provider.end_last(&model);
        cx.executor().run_until_parked();
        assert_eq!(
            buffer.read_with(&cx, |buffer, _| buffer.text()),
            "Draft subject"
        );

        for (initial_draft, current_draft, expected) in [
            (
                "Draft subject",
                "Draft subject",
                "Draft subject\nFirst line",
            ),
            ("Draft subject", "", "First line"),
            ("", "New subject", "New subject\nFirst line"),
        ] {
            buffer.update(&mut cx, |buffer, cx| buffer.set_text(initial_draft, cx));
            panel.update(&mut cx, |panel, cx| panel.generate_commit_message(cx));
            cx.executor().run_until_parked();
            provider.send_last_text(&model, "");
            cx.executor().run_until_parked();
            assert_eq!(
                buffer.read_with(&cx, |buffer, _| buffer.text()),
                initial_draft
            );

            buffer.update(&mut cx, |buffer, cx| buffer.set_text(current_draft, cx));
            provider.send_last_text(&model, "First");
            provider.send_last_text(&model, " line");
            provider.end_last(&model);
            cx.executor().run_until_parked();
            assert_eq!(buffer.read_with(&cx, |buffer, _| buffer.text()), expected);
        }
    }

    #[gpui::test]
    async fn test_suggest_commit_message(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "tracked": "tracked\n",
                "untracked": "\n",
            }),
        )
        .await;

        fs.set_head_and_index_for_repo(
            path!("/project/.git").as_ref(),
            &[("tracked", "old tracked\n".into())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let panel = workspace.update_in(cx, GitPanel::new);

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());

        // GitPanel
        // - Tracked:
        // - [] tracked
        // - Untracked
        // - [] untracked
        //
        // The commit message should now read:
        // "Update tracked"
        let message = panel.update(cx, |panel, cx| panel.suggest_commit_message(cx));
        assert_eq!(message, Some("Update tracked".to_string()));

        let first_status_entry = entries[1].clone();
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&first_status_entry, StageIntent::Toggle, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        // GitPanel
        // - Tracked:
        // - [x] tracked
        // - Untracked
        // - [] untracked
        //
        // The commit message should still read:
        // "Update tracked"
        let message = panel.update(cx, |panel, cx| panel.suggest_commit_message(cx));
        assert_eq!(message, Some("Update tracked".to_string()));

        let second_status_entry = entries[3].clone();
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&second_status_entry, StageIntent::Toggle, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        // GitPanel
        // - Tracked:
        // - [x] tracked
        // - Untracked
        // - [x] untracked
        //
        // The commit message should now read:
        // "Enter commit message"
        // (which means we should see None returned).
        let message = panel.update(cx, |panel, cx| panel.suggest_commit_message(cx));
        assert!(message.is_none());

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&first_status_entry, StageIntent::Toggle, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        // GitPanel
        // - Tracked:
        // - [] tracked
        // - Untracked
        // - [x] untracked
        //
        // The commit message should now read:
        // "Update untracked"
        let message = panel.update(cx, |panel, cx| panel.suggest_commit_message(cx));
        assert_eq!(message, Some("Create untracked".to_string()));

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&second_status_entry, StageIntent::Toggle, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        // GitPanel
        // - Tracked:
        // - [] tracked
        // - Untracked
        // - [] untracked
        //
        // The commit message should now read:
        // "Update tracked"
        let message = panel.update(cx, |panel, cx| panel.suggest_commit_message(cx));
        assert_eq!(message, Some("Update tracked".to_string()));

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                });
            });
        });
        await_git_panel_entries(&panel, cx).await;

        let message = panel.update(cx, |panel, cx| panel.suggest_commit_message(cx));
        assert_eq!(message, Some("Update tracked".to_string()));
    }

    #[test]
    fn test_git_output_handler_strips_ansi_codes() {
        let cases = [
            ("no escape codes here\n", "no escape codes here\n"),
            ("\x1b[31mhello\x1b[0m", "hello"),
            ("\x1b[1;32mfoo\x1b[0m bar", "foo bar"),
            ("progress 10%\rprogress 100%\n", "progress 100%\n"),
        ];

        for (input, expected) in cases {
            assert_eq!(terminal::strip_ansi_text(input.as_bytes()), expected);
        }
    }

    #[test]
    fn test_commit_title_exceeds_limit() {
        // ASCII only
        let within_ascii = "abcde";
        let exceeds_ascii = "abcdef";
        assert!(!commit_title_exceeds_limit(within_ascii, 5));
        assert!(commit_title_exceeds_limit(exceeds_ascii, 5));

        // Multi-byte characters are counted as grapheme clusters
        let within_japanese = "あいうえお"; // 5 chars, 15 bytes
        let exceeds_japanese = "あいうえおか"; // 6 chars, 18 bytes
        assert!(!commit_title_exceeds_limit(within_japanese, 5));
        assert!(commit_title_exceeds_limit(exceeds_japanese, 5));

        // Mixed ASCII + multi-byte
        let within_mixed = "abcあ";
        let exceeds_mixed = "abcああ";
        assert!(!commit_title_exceeds_limit(within_mixed, 4));
        assert!(commit_title_exceeds_limit(exceeds_mixed, 4));

        // Emoji counts as one character each
        let within_emoji = "🚀";
        let exceeds_emoji = "🚀🚀";
        assert!(!commit_title_exceeds_limit(within_emoji, 1));
        assert!(commit_title_exceeds_limit(exceeds_emoji, 1));

        // A max_length of 0 disables the limit check
        assert!(!commit_title_exceeds_limit(
            "anything goes when disabled",
            0
        ));
        assert!(!commit_title_exceeds_limit("", 0));

        // Empty title never exceeds a positive limit
        assert!(!commit_title_exceeds_limit("", 72));
    }

    #[gpui::test]
    async fn test_auto_fetch(cx: &mut TestAppContext) {
        use collections::HashSet;
        use project::trusted_worktrees::{DbTrustedPaths, PathTrust, TrustedWorktrees};

        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "repo": {
                    ".git": {},
                    "file.rs": "fn main() {}"
                }
            }),
        )
        .await;
        fs.set_status_for_repo(
            Path::new(path!("/root/repo/.git")),
            &[("file.rs", StatusCode::Modified.worktree())],
        );
        fs.insert_branches(Path::new(path!("/root/repo/.git")), &["origin/main"]);
        fs.set_remote_for_repo(
            Path::new(path!("/root/repo/.git")),
            "origin",
            "https://example.com/repo.git",
        );

        // Use 20s interval (above the 15s minimum clamp)
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{"git": {"auto_fetch": {"enabled": true, "interval_secs": 20}}}"#,
                        cx,
                    )
                    .unwrap();
            });
            project::trusted_worktrees::init(DbTrustedPaths::default(), cx);
        });

        let project =
            Project::test_with_worktree_trust(fs.clone(), [path!("/root/repo").as_ref()], cx).await;

        cx.run_until_parked();

        let repo = project
            .update(cx, |project, cx| project.active_repository(cx))
            .expect("should have an active repository");
        repo.read_with(cx, |repo, _| {
            assert!(!repo.is_trusted(), "repository should start untrusted");
        });

        let fetch_count = |fs: &FakeFs| {
            fs.with_git_state(Path::new(path!("/root/repo/.git")), false, |state| {
                state.fetches.lock().len()
            })
            .unwrap()
        };

        assert_eq!(fetch_count(&fs), 0, "no fetch before timer fires");

        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(40));
        cx.run_until_parked();
        assert_eq!(
            fetch_count(&fs),
            0,
            "untrusted repository should never be auto-fetched"
        );

        let worktree_store = project.read_with(cx, |project, _| project.worktree_store());
        let worktree_id = worktree_store.read_with(cx, |store, cx| {
            store.worktrees().next().unwrap().read(cx).id()
        });
        let trusted_worktrees = cx
            .update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust global should be set"));
        trusted_worktrees.update(cx, |store, cx| {
            store.trust(
                &worktree_store,
                HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                cx,
            );
        });
        cx.run_until_parked();
        repo.read_with(cx, |repo, _| {
            assert!(
                repo.is_trusted(),
                "repository should be trusted after trusting its worktree"
            );
        });

        // Change an unrelated setting mid-wait — should not reset the timer
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(10));
        cx.run_until_parked();
        assert_eq!(fetch_count(&fs), 0, "no fetch at 10s");

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{"git": {"auto_fetch": {"enabled": true, "interval_secs": 20}, "inline_blame": {"enabled": false}}}"#,
                        cx,
                    )
                    .unwrap();
            });
        });

        // Advance the remaining 10s — fetch should fire on the original schedule
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(10));
        cx.run_until_parked();

        assert!(
            fetch_count(&fs) >= 1,
            "unrelated settings change should not reset auto-fetch timer"
        );

        // Second fetch fires on schedule
        let count_after_first = fetch_count(&fs);
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(20));
        cx.run_until_parked();

        assert!(
            fetch_count(&fs) > count_after_first,
            "auto-fetch should trigger again on next interval"
        );

        // Disable auto-fetch via settings change
        let count_before_disable = fetch_count(&fs);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{"git": {"auto_fetch": {"enabled": false, "interval_secs": 20}}}"#,
                        cx,
                    )
                    .unwrap();
            });
        });
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(30));
        cx.run_until_parked();

        assert_eq!(
            fetch_count(&fs),
            count_before_disable,
            "no fetches should occur after disabling auto-fetch"
        );

        // Re-enable with a longer interval
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{"git": {"auto_fetch": {"enabled": true, "interval_secs": 30}}}"#,
                        cx,
                    )
                    .unwrap();
            });
        });
        let count_before_re_enable = fetch_count(&fs);

        // Advance less than the new interval — should not fetch
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(20));
        cx.run_until_parked();

        assert_eq!(
            fetch_count(&fs),
            count_before_re_enable,
            "should not fetch before new interval elapses"
        );

        // Advance past the new interval — should fetch
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(10));
        cx.run_until_parked();

        assert!(
            fetch_count(&fs) > count_before_re_enable,
            "should fetch after new interval elapses"
        );
    }

    fn load_default_and_vim_keymaps(cx: &mut gpui::App) {
        let mut key_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("default keymap should load");
        key_bindings.extend(
            settings::KeymapFile::load_asset_allow_partial_failure(settings::VIM_KEYMAP_PATH, cx)
                .expect("vim keymap should load"),
        );
        cx.bind_keys(key_bindings);
    }

    fn expected_key_context_os(cx: &gpui::App) -> &'static str {
        match cx.platform_info().os {
            gpui::OperatingSystem::Mac => "macos",
            gpui::OperatingSystem::Linux | gpui::OperatingSystem::FreeBsd => "linux",
            gpui::OperatingSystem::Windows => "windows",
            gpui::OperatingSystem::Ios => "ios",
            gpui::OperatingSystem::Android => "android",
            gpui::OperatingSystem::Unknown => "unknown",
        }
    }

    fn draw_panel_frames(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
            });
            cx.run_until_parked();
        }
    }

    fn mount_git_panel(
        workspace: &Entity<Workspace>,
        panel: &Entity<GitPanel>,
        cx: &mut VisualTestContext,
    ) {
        cx.update(|window, _| window.activate_window());
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
        });
        draw_panel_frames(cx);
    }

    fn capture_first_menu_frame(
        cx: &mut VisualTestContext,
        open_menu: impl FnOnce(&mut Window, &mut App),
    ) -> String {
        cx.update(|window, cx| {
            open_menu(window, cx);
            // Test-mode updates draw dirty windows on return, so capture before this update finishes.
            window.draw(cx).clear(cx);
            window
                .debug_a11y_tree_json()
                .expect("initial menu frame should have an accessibility tree")
        })
    }

    fn assert_menu_shortcut(snapshot: &str, label: &str, expected: Option<&str>) {
        let tree: serde_json::Value =
            serde_json::from_str(snapshot).expect("accessibility tree should be valid JSON");
        let item = tree
            .get("nodes")
            .and_then(serde_json::Value::as_object)
            .expect("accessibility tree should contain nodes")
            .values()
            .find(|node| {
                node["aria"]["label"] == label
                    && matches!(
                        node["aria"]["role"].as_str(),
                        Some("MenuItem" | "MenuItemCheckBox")
                    )
            })
            .expect("rendered menu should contain the requested item");
        assert_eq!(item["aria"]["keyboard_shortcut"].as_str(), expected);
    }

    fn assert_menu_keyboard_navigation(
        panel: &Entity<GitPanel>,
        menu: &Entity<ContextMenu>,
        first_index: usize,
        next_index: usize,
        cx: &mut VisualTestContext,
    ) {
        let selected_entry = panel.read_with(cx, |panel, _| panel.selected_entry);
        for (key, expected_index) in [
            ("home", first_index),
            ("down", next_index),
            ("up", first_index),
            ("tab", next_index),
            ("shift-tab", first_index),
            ("j", next_index),
            ("k", first_index),
        ] {
            cx.simulate_keystrokes(key);
            cx.update(|window, cx| {
                assert_eq!(
                    menu.read(cx).selected_index(),
                    Some(expected_index),
                    "{key}"
                );
                assert_eq!(panel.read(cx).selected_entry, selected_entry, "{key}");
                assert!(menu.focus_handle(cx).is_focused(window), "{key}");
            });
        }
    }

    #[gpui::test]
    async fn test_dispatch_context_with_focus_states(cx: &mut TestAppContext) {
        init_test(cx);

        let (fs, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "tracked": "tracked\n",
            }),
            &[("tracked", StatusCode::Modified)],
        )
        .await;
        let cx = &mut cx;

        cx.update(|_, cx| {
            load_default_and_vim_keymaps(cx);
        });
        mount_git_panel(&workspace, &panel, cx);

        // Case 1: Focus the commit editor — root has "GitPanel" + "CommitEditor", never list contexts.
        panel.update_in(cx, |panel, window, cx| {
            panel.focus_editor(&FocusEditor, window, cx);
            assert!(
                panel.commit_editor.read(cx).is_focused(window),
                "commit editor should be focused after focus_editor action"
            );
            let context = panel.dispatch_context(window, cx);
            assert!(context.contains("GitPanel"));
            assert!(context.contains("CommitEditor"));
            assert!(!context.contains("menu"));
            assert!(!context.contains("ChangesList"));
            assert!(!context.contains("HistoryList"));
        });
        draw_panel_frames(cx);
        cx.update(|window, _| {
            let stack = window.context_stack();
            assert!(stack.iter().any(|context| context.contains("GitPanel") && context.contains("CommitEditor")));
            assert!(!stack.iter().any(|context| context.contains("ChangesList") || context.contains("HistoryList")));
        });

        // Case 2: Focus the list handle directly — list dispatch stack has "GitPanel", "menu", and "ChangesList",
        // while root `dispatch_context` keeps only "GitPanel".
        panel.update_in(cx, |panel, window, cx| {
            panel.focus_changes_list(&FocusChanges, window, cx);
        });
        draw_panel_frames(cx);

        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.list_focus_handle.is_focused(window));
            assert!(panel.focus_handle.contains_focused(window, cx));
            let root_context = panel.dispatch_context(window, cx);
            assert!(panel.is_list_focused(window));
            assert!(root_context.contains("GitPanel"));
            assert!(!root_context.contains("menu"));
            assert!(!root_context.contains("ChangesList"));
            assert!(!root_context.contains("HistoryList"));
            assert!(!root_context.contains("CommitEditor"));

            let stack = window.context_stack();
            let list_context = stack.last().expect("list context should be pushed");
            assert!(list_context.contains("GitPanel"));
            assert!(list_context.contains("menu"));
            assert!(list_context.contains("ChangesList"));
            assert!(!list_context.contains("HistoryList"));
        });

        // Case 3: Switch to the History tab — activates `list_focus_handle` with "HistoryList".
        panel.update_in(cx, |panel, window, cx| {
            panel.activate_history_tab(&ActivateHistoryTab, window, cx);
        });
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.list_focus_handle.is_focused(window));
            assert!(panel.focus_handle.contains_focused(window, cx));
            let stack = window.context_stack();
            let history_context = stack.last().expect("history context should be pushed");
            assert!(history_context.contains("GitPanel"));
            assert!(history_context.contains("menu"));
            assert!(history_context.contains("HistoryList"));
            assert!(!history_context.contains("ChangesList"));
            panel.activate_changes_tab(&ActivateChangesTab, window, cx);
        });
        draw_panel_frames(cx);

        // Case 4: Keep the list target in the dispatch tree when the commit editor is expanded
        // or when Changes is empty (with collapsed/uncollapsed editor) or without a repository.
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_fill_commit_editor(&ToggleFillCommitEditor, window, cx);
            panel.focus_editor(&FocusEditor, window, cx);
            assert!(panel.commit_editor_layout.is_expanded());
            assert_eq!(
                panel.activation_focus_handle(cx),
                panel.commit_editor.focus_handle(cx)
            );
        });
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, cx| {
            assert_eq!(
                ui::KeyBinding::for_action_in(&StageAll, &panel.list_focus_handle, cx)
                    .keyboard_shortcut_text(window, cx),
                Some("Shift-X".into()),
                "expanded commit editor must keep list_focus_handle in rendered dispatch tree"
            );
            panel.toggle_fill_commit_editor(&ToggleFillCommitEditor, window, cx);
        });
        draw_panel_frames(cx);

        // Clear changes to check empty-Changes activation and dispatch-tree presence.
        fs.set_status_for_repo(path!("/project/.git").as_ref(), &[]);
        await_git_panel_entries(&panel, cx).await;
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.entries.is_empty());
            assert_eq!(
                panel.activation_focus_handle(cx),
                panel.commit_editor.focus_handle(cx)
            );
            assert_eq!(
                ui::KeyBinding::for_action_in(&StageAll, &panel.list_focus_handle, cx)
                    .keyboard_shortcut_text(window, cx),
                Some("Shift-X".into()),
                "empty Changes must keep list_focus_handle in rendered dispatch tree"
            );
            panel.toggle_commit_editor(&ToggleCommitEditor, window, cx);
            assert!(panel.commit_editor_layout.is_collapsed());
            assert_eq!(panel.activation_focus_handle(cx), panel.list_focus_handle);
        });
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, cx| {
            assert_eq!(
                ui::KeyBinding::for_action_in(&StageAll, &panel.list_focus_handle, cx)
                    .keyboard_shortcut_text(window, cx),
                Some("Shift-X".into()),
                "collapsed empty Changes must keep list_focus_handle in rendered dispatch tree"
            );

            let saved_repo = panel.active_repository.take();
            assert_eq!(panel.activation_focus_handle(cx), panel.focus_handle);
            panel.active_repository = saved_repo;
            panel.toggle_commit_editor(&ToggleCommitEditor, window, cx);
        });
        draw_panel_frames(cx);
    }

    #[gpui::test]
    async fn test_view_options_menu_preserves_vim_navigation(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({".git": {}, "first": "modified\n", "second": "modified\n"}),
            &[
                ("first", StatusCode::Modified),
                ("second", StatusCode::Modified),
            ],
        )
        .await;
        let cx = &mut cx;
        cx.update(|_, cx| load_default_and_vim_keymaps(cx));
        mount_git_panel(&workspace, &panel, cx);
        let captured_menu = Rc::new(std::cell::RefCell::new(None));
        let _menu_subscription = cx.update({
            let captured_menu = captured_menu.clone();
            move |_, cx| {
                cx.observe_new::<ContextMenu>(move |_, _, cx| {
                    *captured_menu.borrow_mut() = Some(cx.entity());
                })
            }
        });

        for header_popover in [false, true] {
            panel.update_in(cx, |panel, window, cx| {
                panel.focus_changes_list(&FocusChanges, window, cx);
            });
            draw_panel_frames(cx);
            if header_popover {
                let trigger = cx
                    .debug_bounds("ICON-Filter")
                    .expect("View Options should be rendered");
                cx.simulate_click(trigger.center(), Modifiers::none());
            } else {
                panel.update_in(cx, |panel, window, cx| {
                    let menu = git_panel_view_options_menu(
                        panel.list_focus_handle.clone(),
                        true,
                        window,
                        cx,
                    );
                    panel.set_context_menu(menu, gpui::point(px(0.), px(0.)), None, window, cx);
                });
            }
            draw_panel_frames(cx);
            let menu = captured_menu
                .borrow()
                .clone()
                .expect("View Options should be created");
            assert_menu_keyboard_navigation(&panel, &menu, 1, 2, cx);
            cx.dispatch_action(menu::Cancel);
            draw_panel_frames(cx);
            panel.update_in(cx, |panel, window, _| {
                assert!(panel.list_focus_handle.is_focused(window));
            });
        }
    }

    #[gpui::test]
    async fn test_remote_menu_shortcuts_match_list_context(cx: &mut TestAppContext) {
        use git::repository::{Upstream, UpstreamTracking, UpstreamTrackingStatus};

        init_test(cx);
        let (fs, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({".git": {}, "first": "modified\n", "second": "modified\n"}),
            &[
                ("first", StatusCode::Modified),
                ("second", StatusCode::Modified),
            ],
        )
        .await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            load_default_and_vim_keymaps(cx);
            cx.bind_keys([
                gpui::KeyBinding::new(
                    "ctrl-g ctrl-g",
                    git::FetchFrom,
                    Some("GitPanel && ChangesList"),
                ),
                gpui::KeyBinding::new("shift-f12", git::Pull, Some("EmptyPane")),
            ]);
        });
        fs.with_git_state(path!("/project/.git").as_ref(), true, |state| {
            state.current_branch_name = Some("main".into());
            state.branches.insert("main".into());
            state.branch_upstreams.insert(
                "main".into(),
                Upstream {
                    ref_name: "refs/remotes/origin/main".into(),
                    tracking: UpstreamTracking::Tracked(UpstreamTrackingStatus {
                        ahead: 0,
                        behind: 0,
                    }),
                },
            );
        })
        .expect("fake repository should exist");
        cx.run_until_parked();
        mount_git_panel(&workspace, &panel, cx);
        cx.simulate_accessibility_activation();
        panel.update_in(cx, |panel, window, cx| {
            panel.focus_changes_list(&FocusChanges, window, cx)
        });
        draw_panel_frames(cx);
        let captured_menu = Rc::new(std::cell::RefCell::new(None));
        let _menu_subscription = cx.update({
            let captured_menu = captured_menu.clone();
            move |_, cx| {
                cx.observe_new::<ContextMenu>(move |_, _, cx| {
                    *captured_menu.borrow_mut() = Some(cx.entity());
                })
            }
        });

        let click_remote_dropdown = |cx: &mut VisualTestContext| {
            let bounds = cx
                .debug_bounds("git-panel-remote-button")
                .expect("remote button should be rendered");
            let position = gpui::point(bounds.right() - px(5.), bounds.center().y);
            cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
            capture_first_menu_frame(cx, |window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                        position,
                        button: MouseButton::Left,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                    }),
                    cx,
                );
            })
        };
        let fetch_from_shortcut = if cfg!(target_os = "macos") {
            "Control-G Control-G"
        } else {
            "Ctrl-G Ctrl-G"
        };
        let first_frame = click_remote_dropdown(cx);
        assert_menu_shortcut(&first_frame, "Fetch", None);
        assert_menu_shortcut(&first_frame, "Fetch From", Some(fetch_from_shortcut));
        draw_panel_frames(cx);
        let menu = captured_menu
            .borrow()
            .clone()
            .expect("remote menu should be created");
        assert_menu_keyboard_navigation(&panel, &menu, 0, 1, cx);
        cx.dispatch_action(menu::Cancel);
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, _| {
            assert!(panel.list_focus_handle.is_focused(window))
        });

        // With the Git panel closed, the empty Project Diff remote dropdown must not acquire
        // GitPanel && ChangesList bindings, and its first-frame labels must agree.
        fs.set_status_for_repo(path!("/project/.git").as_ref(), &[]);
        await_git_panel_entries(&panel, cx).await;
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<GitPanel>(window, cx);
            ProjectDiff::deploy_at(workspace, None, window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        draw_panel_frames(cx);

        *captured_menu.borrow_mut() = None;
        let outside_first_frame = click_remote_dropdown(cx);
        assert_menu_shortcut(&outside_first_frame, "Fetch From", None);
        assert_menu_shortcut(&outside_first_frame, "Pull", Some("Shift-F12"));
        draw_panel_frames(cx);
        let outside_menu = captured_menu
            .borrow()
            .clone()
            .expect("Project Diff remote menu should be created");
        outside_menu.update_in(cx, |menu, window, cx| {
            assert!(menu.focus_handle(cx).is_focused(window));
            assert!(
                window
                    .highest_precedence_binding_for_action_in(
                        &git::FetchFrom,
                        &menu.focus_handle(cx)
                    )
                    .is_none()
            );
            assert_eq!(
                ui::KeyBinding::for_action_in(&git::Pull, &menu.focus_handle(cx), cx)
                    .keyboard_shortcut_text(window, cx)
                    .as_deref(),
                Some("Shift-F12")
            );
        });
        cx.dispatch_action(menu::Cancel);
        draw_panel_frames(cx);
    }

    #[gpui::test]
    async fn test_closing_window_releases_project(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, project, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({".git": {}, "first": "modified\n"}),
            &[("first", StatusCode::Modified)],
        )
        .await;
        let cx = &mut cx;
        mount_git_panel(&workspace, &panel, cx);
        let weak_project = project.downgrade();
        drop((project, workspace, panel));
        cx.update(|window, _| window.remove_window());
        cx.run_until_parked();
        assert!(weak_project.upgrade().is_none());
    }

    #[gpui::test]
    async fn test_commit_menu_shortcut_labels_match_list_context(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({".git": {}, "first": "modified\n"}),
            &[("first", StatusCode::Modified)],
        )
        .await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            load_default_and_vim_keymaps(cx);
            cx.bind_keys([
                gpui::KeyBinding::new("ctrl-alt-shift-f12", Signoff, Some("GitPanel")),
                gpui::KeyBinding::new(
                    "ctrl-alt-shift-f12",
                    SkipHooks,
                    Some("GitPanel && ChangesList"),
                ),
            ]);
        });
        mount_git_panel(&workspace, &panel, cx);
        cx.simulate_accessibility_activation();
        let captured_menu = Rc::new(std::cell::RefCell::new(None));
        let _menu_subscription = cx.update({
            let captured_menu = captured_menu.clone();
            move |_, cx| {
                cx.observe_new::<ContextMenu>(move |_, _, cx| {
                    *captured_menu.borrow_mut() = Some(cx.entity());
                })
            }
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.focus_editor(&FocusEditor, window, cx);
        });
        draw_panel_frames(cx);

        let skip_hooks_shortcut = if cfg!(target_os = "macos") {
            "Control-Option-Shift-F12"
        } else {
            "Ctrl-Alt-Shift-F12"
        };
        panel.read_with(cx, |panel, _| {
            assert!(!panel.signoff_enabled());
            assert!(!panel.skip_hooks_enabled());
        });
        let first_frame = capture_first_menu_frame(cx, |window, cx| {
            panel.update(cx, |panel, cx| {
                panel.commit_menu_handle.show(window, cx);
            });
        });
        assert_menu_shortcut(&first_frame, "Signoff", None);
        assert_menu_shortcut(&first_frame, "Skip Hooks", Some(skip_hooks_shortcut));
        draw_panel_frames(cx);

        let menu = captured_menu
            .borrow()
            .clone()
            .expect("commit options menu should be created");
        assert_menu_keyboard_navigation(&panel, &menu, 0, 1, cx);
        cx.dispatch_action(menu::Cancel);
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.commit_editor.read(cx).is_focused(window));
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.commit_menu_handle.show(window, cx);
        });
        draw_panel_frames(cx);

        cx.simulate_keystrokes("ctrl-alt-shift-f12");
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            assert!(panel.skip_hooks_enabled());
            assert!(!panel.signoff_enabled());
            assert!(!panel.commit_menu_handle.is_deployed());
        });
    }

    #[gpui::test]
    async fn test_changes_mode_menu_vim_navigation_keeps_list_selection(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "first": "modified\n",
                "second": "modified\n",
            }),
            &[
                ("first", StatusCode::Modified),
                ("second", StatusCode::Modified),
            ],
        )
        .await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            load_default_and_vim_keymaps(cx);
            cx.bind_keys([gpui::KeyBinding::new(
                "ctrl-alt-shift-f11",
                ShowUncommittedChanges,
                Some("GitPanel && ChangesList"),
            )]);
        });
        mount_git_panel(&workspace, &panel, cx);
        cx.simulate_accessibility_activation();

        let captured_menu = Rc::new(std::cell::RefCell::new(None));
        let _menu_subscription = cx.update({
            let captured_menu = captured_menu.clone();
            move |_, cx| {
                cx.observe_new::<ContextMenu>(move |_, _, cx| {
                    *captured_menu.borrow_mut() = Some(cx.entity());
                })
            }
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.focus_changes_list(&FocusChanges, window, cx);
        });
        draw_panel_frames(cx);
        let uncommitted_shortcut = panel.update_in(cx, |panel, window, cx| {
            ui::KeyBinding::for_action_in(&ShowUncommittedChanges, &panel.list_focus_handle, cx)
                .keyboard_shortcut_text(window, cx)
                .expect("custom ShowUncommittedChanges shortcut should resolve")
        });

        let changes_mode_menu_handle =
            panel.read_with(cx, |panel, _| panel.changes_mode_menu_handle.clone());
        let first_frame = capture_first_menu_frame(cx, |window, cx| {
            changes_mode_menu_handle.show(window, cx);
        });
        assert_menu_shortcut(
            &first_frame,
            "Uncommitted",
            Some(uncommitted_shortcut.as_ref()),
        );
        draw_panel_frames(cx);
        let menu = captured_menu
            .borrow()
            .clone()
            .expect("changes mode menu should be created");

        assert_menu_keyboard_navigation(&panel, &menu, 0, 1, cx);
        cx.dispatch_action(menu::Cancel);
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, _| {
            assert!(panel.list_focus_handle.is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_model_picker_input_isolated_from_list_shortcuts(cx: &mut TestAppContext) {
        init_test(cx);

        for custom_binding in [false, true] {
            for empty_changes in [true, false] {
                let status_entries: &[(&str, StatusCode)] = if empty_changes {
                    &[]
                } else {
                    &[("tracked", StatusCode::Modified)]
                };
                let captured_picker = Rc::new(std::cell::RefCell::new(None));
                let _observe = cx.update({
                    let captured_picker = captured_picker.clone();
                    move |cx| {
                        cx.observe_new::<language_model_selector::LanguageModelPicker>(
                            move |_, _, cx| {
                                *captured_picker.borrow_mut() = Some(cx.entity());
                            },
                        )
                    }
                });
                let (_, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
                    cx,
                    json!({
                        ".git": {},
                        "tracked": "modified\n",
                    }),
                    status_entries,
                )
                .await;

                let model_picker = captured_picker
                    .borrow()
                    .clone()
                    .expect("GitPanel should construct a LanguageModelPicker");

                let dismissals = Rc::new(Cell::new(0usize));
                let _dismiss_sub = cx.update({
                    let dismissals = dismissals.clone();
                    let model_picker = model_picker.clone();
                    move |_, cx| {
                        cx.subscribe(&model_picker, move |_, _: &gpui::DismissEvent, _| {
                            dismissals.set(dismissals.get() + 1);
                        })
                    }
                });

                cx.update(|_, cx| {
                    load_default_and_vim_keymaps(cx);
                    if custom_binding {
                        cx.bind_keys([gpui::KeyBinding::new(
                            "i",
                            FocusEditor,
                            Some("GitPanel && ChangesList"),
                        )]);
                    }
                });

                mount_git_panel(&workspace, &panel, &mut cx);

                panel.update_in(&mut cx, |panel, window, cx| {
                    panel
                        .commit_message_model_selector
                        .update(cx, |selector, cx| selector.toggle(window, cx));
                });
                draw_panel_frames(&mut cx);

                cx.update(|window, cx| {
                    assert!(
                        model_picker.focus_handle(cx).is_focused(window),
                        "opening the model selector should focus the picker (empty_changes={empty_changes}, custom_binding={custom_binding})"
                    );
                    let stack = window.context_stack();
                    assert!(stack.iter().any(|ctx| ctx.contains("Picker")));
                    assert!(
                        !stack.iter().any(|ctx| ctx.contains("ChangesList")),
                        "picker dispatch stack must not contain ChangesList: {stack:?}"
                    );
                });

                let window_handle = cx.update(|window, _| window.window_handle());
                // Each key also has a list binding, so the query exercises input isolation.
                for key in ["shift-g", "i", "j", "k", "x", "space", "h", "l"] {
                    cx.dispatch_keystroke(
                        window_handle,
                        gpui::Keystroke::parse(key).unwrap().with_simulated_ime(),
                    );
                    cx.run_until_parked();
                }

                cx.update(|window, cx| {
                    assert_eq!(
                        model_picker.read(cx).query(cx),
                        "Gijkx hl",
                        "empty_changes={empty_changes}, custom_binding={custom_binding}"
                    );
                    assert!(
                        model_picker.focus_handle(cx).is_focused(window),
                        "picker should retain focus while typing keys bound to list actions"
                    );
                    assert_eq!(dismissals.get(), 0, "picker should stay deployed");
                    assert!(
                        window
                            .context_stack()
                            .iter()
                            .any(|ctx| ctx.contains("Picker")),
                        "dropdown should remain deployed in the rendered tree"
                    );
                    assert!(!panel.read(cx).commit_editor.read(cx).is_focused(window));
                });

                if !empty_changes && custom_binding {
                    cx.dispatch_action(menu::Cancel);
                    draw_panel_frames(&mut cx);

                    panel.update_in(&mut cx, |panel, window, cx| {
                        panel.list_focus_handle.focus(window, cx);
                    });
                    draw_panel_frames(&mut cx);

                    cx.simulate_keystrokes("i");
                    cx.run_until_parked();

                    panel.update_in(&mut cx, |panel, window, cx| {
                        assert!(
                            panel.commit_editor.read(cx).is_focused(window),
                            "custom GitPanel && ChangesList binding must still focus commit editor from the list"
                        );
                    });
                }
            }
        }
    }

    #[gpui::test]
    async fn test_changes_header_click_preserves_list_shortcuts(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "first": "modified\n",
                "second": "modified\n",
            }),
            &[
                ("first", StatusCode::Modified),
                ("second", StatusCode::Modified),
            ],
        )
        .await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            load_default_and_vim_keymaps(cx);
        });
        mount_git_panel(&workspace, &panel, cx);
        let (first, second) = panel.update_in(cx, |panel, window, cx| {
            let first = entry_index_for_repo_path(panel, &repo_path("first"))
                .expect("first file should be present");
            let second = entry_index_for_repo_path(panel, &repo_path("second"))
                .expect("second file should be present");
            panel.selected_entry = Some(first);
            panel.focus_editor(&FocusEditor, window, cx);
            (first, second)
        });
        draw_panel_frames(cx);

        let header_bounds = cx
            .debug_bounds("git-panel-changes-header")
            .expect("Changes header should be rendered");
        let header_padding =
            header_bounds.origin + gpui::point(header_bounds.size.width / 2., px(1.));
        cx.simulate_mouse_move(header_padding, None, gpui::Modifiers::none());
        cx.simulate_mouse_down(header_padding, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(header_padding, MouseButton::Left, gpui::Modifiers::none());
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, _| {
            assert!(panel.focus_handle.is_focused(window));
            assert!(panel.is_list_focused(window));
            assert_eq!(panel.selected_entry, Some(first));
        });
        cx.simulate_keystrokes("j");
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.selected_entry, Some(second));
        });
        cx.simulate_keystrokes("i");
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.commit_editor.read(cx).is_focused(window));
            assert_eq!(panel.selected_entry, Some(second));
        });
    }

    #[gpui::test]
    async fn test_changes_context_menu_shortcut_execution_and_first_open_label(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (fs, panel, mut cx) = setup_git_panel_with_index_contents(
            cx,
            &[("tracked", "head\n")],
            &[("tracked", "head\n")],
            json!({
                ".git": {},
                "tracked": "modified\n",
            }),
        )
        .await;
        let workspace = panel.read_with(&cx, |panel, _| panel.workspace.upgrade().unwrap());
        let cx = &mut cx;

        cx.update(|_, cx| {
            load_default_and_vim_keymaps(cx);
            let operating_system = expected_key_context_os(cx);
            cx.bind_keys([gpui::KeyBinding::new(
                "shift-f12",
                StageAll,
                Some(&format!(
                    "GitPanel && ChangesList && os == {operating_system}"
                )),
            )]);
        });
        mount_git_panel(&workspace, &panel, cx);
        cx.simulate_accessibility_activation();
        draw_panel_frames(cx);

        // Focus CommitEditor (outside the list) before opening the context menu.
        panel.update_in(cx, |panel, window, cx| {
            panel.focus_editor(&FocusEditor, window, cx);
            assert!(panel.commit_editor.read(cx).is_focused(window));
        });
        draw_panel_frames(cx);

        let first_frame = capture_first_menu_frame(cx, |window, cx| {
            panel.update(cx, |panel, cx| {
                panel.deploy_panel_context_menu(
                    gpui::point(px(0.), px(0.)),
                    None,
                    false,
                    window,
                    cx,
                );
                let menu = panel
                    .context_menu
                    .as_ref()
                    .expect("context menu should be open")
                    .menu
                    .clone();

                assert!(!menu.focus_handle(cx).is_focused(window));
            });
        });
        assert_menu_shortcut(&first_frame, "Stage All", Some("Shift-F12"));

        draw_panel_frames(cx);
        let menu = panel.update_in(cx, |panel, window, cx| {
            let menu = panel
                .context_menu
                .as_ref()
                .expect("context menu should stay deployed")
                .menu
                .clone();
            assert!(menu.focus_handle(cx).is_focused(window));
            assert_eq!(
                ui::KeyBinding::for_action_in(&StageAll, &menu.focus_handle(cx), cx)
                    .keyboard_shortcut_text(window, cx),
                Some("Shift-F12".into())
            );
            menu
        });
        assert_menu_keyboard_navigation(&panel, &menu, 0, 4, cx);

        cx.simulate_keystrokes("shift-x");
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        cx.run_until_parked();

        assert_eq!(
            worktree_and_index(&fs, "tracked").await,
            ("modified\n".into(), Some("modified\n".into())),
            "pressing shift-x in the Changes context menu should stage all changes"
        );
        panel.update_in(cx, |panel, window, _| {
            assert!(panel.context_menu.is_none(), "menu should dismiss");
            assert!(
                panel.list_focus_handle.is_focused(window),
                "dismissing the list context menu should focus the Changes list"
            );
        });

        // Exercise the header action menu PopoverMenu (both keyboard accelerator and click/confirm).
        fs.write(
            path!("/project/tracked").as_ref(),
            "modified v2\n".as_bytes(),
        )
        .await
        .unwrap();
        await_git_panel_entries(&panel, cx).await;

        panel.update_in(cx, |panel, window, cx| {
            panel.focus_editor(&FocusEditor, window, cx);
        });
        draw_panel_frames(cx);

        let captured_menu = Rc::new(std::cell::RefCell::new(None));
        let _menu_subscription = cx.update({
            let captured_menu = captured_menu.clone();
            move |_, cx| {
                cx.observe_new::<ContextMenu>(move |_, _, cx| {
                    *captured_menu.borrow_mut() = Some(cx.entity());
                })
            }
        });
        let first_frame = capture_first_menu_frame(cx, |window, cx| {
            panel.update(cx, |panel, cx| {
                panel.changes_actions_menu_handle.show(window, cx);
            });
        });
        assert_menu_shortcut(&first_frame, "Stage All", Some("Shift-F12"));
        draw_panel_frames(cx);

        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.changes_actions_menu_handle.is_focused(window, cx));
        });

        let menu = captured_menu
            .borrow()
            .clone()
            .expect("header menu should be created");
        assert_menu_keyboard_navigation(&panel, &menu, 0, 1, cx);

        cx.simulate_keystrokes("shift-f12");
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        cx.run_until_parked();

        assert_eq!(
            worktree_and_index(&fs, "tracked").await,
            ("modified v2\n".into(), Some("modified v2\n".into())),
            "the OS-qualified shortcut in the header actions menu should stage all changes"
        );
        panel.update_in(cx, |panel, window, cx| {
            assert!(!panel.changes_actions_menu_handle.is_deployed());
            assert!(
                panel.commit_editor.read(cx).is_focused(window),
                "popover menu dismissal after keyboard accelerator should restore editor focus"
            );
        });

        // Confirming an item in the header menu (same handler as click) focuses `list_focus_handle`.
        fs.write(
            path!("/project/tracked").as_ref(),
            "modified v3\n".as_bytes(),
        )
        .await
        .unwrap();
        await_git_panel_entries(&panel, cx).await;

        panel.update_in(cx, |panel, window, cx| {
            panel.focus_editor(&FocusEditor, window, cx);
        });
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.changes_actions_menu_handle.show(window, cx);
        });
        draw_panel_frames(cx);
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();

        assert_eq!(
            worktree_and_index(&fs, "tracked").await,
            ("modified v3\n".into(), Some("modified v3\n".into())),
            "confirming Stage All in the header actions menu should stage all changes"
        );
        panel.update_in(cx, |panel, window, _| {
            assert!(!panel.changes_actions_menu_handle.is_deployed());
            assert!(panel.list_focus_handle.is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_history_list_shortcuts_and_menu_dismissal(cx: &mut TestAppContext) {
        init_test(cx);
        let (mut test, _) = history_panel_with_commits(cx).await;

        test.cx.update(|_, cx| {
            load_default_and_vim_keymaps(cx);
        });
        mount_git_panel(&test.workspace, &test.panel, &mut test.cx);
        test.workspace
            .update_in(&mut test.cx, |workspace, window, cx| {
                workspace.focus_panel::<GitPanel>(window, cx);
            });
        draw_panel_frames(&mut test.cx);

        test.panel.update_in(&mut test.cx, |panel, window, cx| {
            assert!(panel.list_focus_handle.is_focused(window));
            assert!(panel.focus_handle.contains_focused(window, cx));
            let stack = window.context_stack();
            let history_context = stack.last().expect("history context should be present");
            assert!(history_context.contains("GitPanel"));
            assert!(history_context.contains("HistoryList"));
            assert!(!history_context.contains("ChangesList"));
        });

        test.panel.read_with(&test.cx, |panel, _| {
            assert_eq!(panel.focused_history_entry, None);
        });

        test.panel.update_in(&mut test.cx, |panel, window, cx| {
            panel.focus_handle.focus(window, cx);
        });
        draw_panel_frames(&mut test.cx);
        test.panel.update_in(&mut test.cx, |panel, window, cx| {
            assert!(panel.focus_handle.is_focused(window));
            assert!(panel.dispatch_context(window, cx).contains("HistoryList"));
            assert!(panel.is_list_focused(window));
        });

        test.cx.simulate_keystrokes("j");
        test.cx.run_until_parked();
        test.panel.read_with(&test.cx, |panel, _| {
            assert_eq!(panel.focused_history_entry, Some(0));
            assert!(panel.history_keyboard_nav);
        });

        test.cx.simulate_keystrokes("j");
        test.cx.run_until_parked();
        test.panel.read_with(&test.cx, |panel, _| {
            assert_eq!(panel.focused_history_entry, Some(1));
        });

        test.cx.simulate_keystrokes("k");
        test.cx.run_until_parked();
        test.panel.read_with(&test.cx, |panel, _| {
            assert_eq!(panel.focused_history_entry, Some(0));
        });

        test.panel.update_in(&mut test.cx, |panel, window, cx| {
            panel.deploy_history_context_menu(gpui::point(px(0.), px(0.)), 1, window, cx);
        });
        draw_panel_frames(&mut test.cx);
        test.cx.update(|window, cx| {
            let stack = window.context_stack();
            assert!(
                stack
                    .last()
                    .expect("history menu should be focused")
                    .contains("menu")
            );
            let menu_context = stack
                .iter()
                .find(|context| context.contains("HistoryList"))
                .expect("history menu should have a list ancestor");
            assert!(menu_context.contains("GitPanel"));
            assert!(menu_context.contains("menu"));
            assert!(menu_context.contains("HistoryList"));
            assert!(!menu_context.contains("ChangesList"));
            assert_eq!(
                menu_context.get("os").map(|os| os.as_ref()),
                Some(expected_key_context_os(cx))
            );
        });

        test.cx.dispatch_action(menu::Cancel);
        draw_panel_frames(&mut test.cx);
        test.panel.update_in(&mut test.cx, |panel, window, _| {
            assert!(panel.context_menu.is_none());
            assert!(panel.list_focus_handle.is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_branch_search_embedded_isolated_from_list_shortcuts(cx: &mut TestAppContext) {
        init_test(cx);
        // Verify Compare Against Base embedded branch search inside a rendered GitPanel
        // stays outside ChangesList even with a custom `i -> FocusEditor` binding,
        // while preserving Vim parent-menu navigation, submenu cancel focus, and
        // list focus restoration after picking a base branch.
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();
        test.fs.insert_branches(
            Path::new(path!("/project/.git")),
            &["feature/fix", "develop"],
        );
        settle_branch_mode(cx);

        cx.update(|_, cx| {
            load_default_and_vim_keymaps(cx);
            cx.bind_keys([gpui::KeyBinding::new(
                "i",
                FocusEditor,
                Some("GitPanel && ChangesList"),
            )]);
        });
        mount_git_panel(&test.workspace, &panel, cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.focus_changes_list(&FocusChanges, window, cx);
        });
        draw_panel_frames(cx);

        let captured_menu = Rc::new(std::cell::RefCell::new(None));
        let _observe_menu = cx.update({
            let captured_menu = captured_menu.clone();
            move |_, cx| {
                cx.observe_new::<ContextMenu>(move |_, _, cx| {
                    let mut captured_menu = captured_menu.borrow_mut();
                    if captured_menu.is_none() {
                        *captured_menu = Some(cx.entity());
                    }
                })
            }
        });
        let captured_branch_editor = Rc::new(std::cell::RefCell::new(None));
        let _observe_editor = cx.update({
            let captured_branch_editor = captured_branch_editor.clone();
            move |_, cx| {
                cx.observe_new::<editor::Editor>(move |_, _, cx| {
                    *captured_branch_editor.borrow_mut() = Some(cx.entity());
                })
            }
        });

        let changes_mode_menu_handle =
            panel.read_with(cx, |panel, _| panel.changes_mode_menu_handle.clone());
        cx.update(|window, cx| {
            changes_mode_menu_handle.show(window, cx);
        });
        draw_panel_frames(cx);
        let parent_menu = captured_menu
            .borrow()
            .clone()
            .expect("changes mode menu should be created");
        let selected_entry = panel.read_with(cx, |panel, _| panel.selected_entry);
        cx.simulate_keystrokes("home");
        parent_menu.read_with(cx, |menu, _| assert_eq!(menu.selected_index(), Some(0)));
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.selected_entry, selected_entry)
        });
        cx.simulate_keystrokes("j");
        parent_menu.read_with(cx, |menu, _| assert_eq!(menu.selected_index(), Some(1)));
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.selected_entry, selected_entry)
        });
        cx.dispatch_action(menu::SelectChild);
        draw_panel_frames(cx);

        cx.update(|window, cx| {
            let stack = window.context_stack();
            assert!(
                stack.iter().any(|ctx| ctx.contains("GitBranchSelector")),
                "embedded branch search should have GitBranchSelector context: {stack:?}"
            );
            assert!(
                !stack.iter().any(|ctx| ctx.contains("ChangesList")),
                "embedded branch search must not inherit ChangesList: {stack:?}"
            );
            assert!(!panel.read(cx).commit_editor.read(cx).is_focused(window));
        });

        let window_handle = cx.update(|window, _| window.window_handle());
        cx.dispatch_keystroke(
            window_handle,
            gpui::Keystroke::parse("i").unwrap().with_simulated_ime(),
        );
        cx.run_until_parked();

        let branch_editor = captured_branch_editor
            .borrow()
            .clone()
            .expect("embedded branch picker should create a search editor");
        cx.update(|window, cx| {
            assert_eq!(branch_editor.read(cx).text(cx), "i");
            assert!(branch_editor.read(cx).is_focused(window));
            assert!(!panel.read(cx).commit_editor.read(cx).is_focused(window));
        });

        // Programmatic toggle while the isolated submenu holds focus closes the dropdown
        // and restores list focus.
        cx.update(|window, cx| changes_mode_menu_handle.toggle(window, cx));
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, cx| {
            assert!(!panel.changes_mode_menu_handle.is_deployed());
            assert!(
                panel.list_focus_handle.is_focused(window),
                "closing isolated dropdown via toggle must restore list focus"
            );
            assert!(!panel.commit_editor.read(cx).is_focused(window));
        });

        // Clicking the popover trigger while the isolated submenu holds focus closes the
        // dropdown and restores list focus as well.
        cx.update(|window, cx| changes_mode_menu_handle.show(window, cx));
        draw_panel_frames(cx);
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::SelectChild);
        draw_panel_frames(cx);
        let header_bounds = cx
            .debug_bounds("git-panel-changes-header")
            .expect("changes header should be rendered");
        let trigger_point = gpui::point(header_bounds.left() + px(16.), header_bounds.center().y);
        cx.simulate_click(trigger_point, Modifiers::none());
        draw_panel_frames(cx);
        panel.update_in(cx, |panel, window, _| {
            assert!(!panel.changes_mode_menu_handle.is_deployed());
            assert!(
                panel.list_focus_handle.is_focused(window),
                "clicking trigger while isolated submenu is focused must restore list focus"
            );
        });

        // Re-open dropdown and submenu, then verify cancelling the submenu returns focus
        // to the parent dropdown with Vim navigation intact.
        *captured_menu.borrow_mut() = None;
        cx.update(|window, cx| changes_mode_menu_handle.show(window, cx));
        draw_panel_frames(cx);
        let parent_menu = captured_menu
            .borrow()
            .clone()
            .expect("changes mode menu should be created");
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::SelectChild);
        draw_panel_frames(cx);
        cx.dispatch_action(menu::Cancel);
        draw_panel_frames(cx);
        cx.update(|window, cx| {
            assert!(changes_mode_menu_handle.is_deployed());
            assert!(parent_menu.focus_handle(cx).is_focused(window));
        });
        cx.simulate_keystrokes("k");
        parent_menu.read_with(cx, |menu, _| assert_eq!(menu.selected_index(), Some(0)));

        // Re-open Compare Against Base, type a query containing `i`, pick the branch,
        // and verify PopoverMenu restores focus to the changes list.
        cx.simulate_keystrokes("j");
        cx.dispatch_action(menu::SelectChild);
        draw_panel_frames(cx);
        for key in ["f", "e", "a", "t", "u", "r", "e", "/", "f", "i", "x"] {
            cx.dispatch_keystroke(
                window_handle,
                gpui::Keystroke::parse(key).unwrap().with_simulated_ime(),
            );
            cx.run_until_parked();
        }
        draw_panel_frames(cx);
        cx.dispatch_action(menu::Confirm);
        settle_branch_mode(cx);
        draw_panel_frames(cx);

        panel.update_in(cx, |panel, window, _| {
            assert!(panel.is_branch_mode());
            assert_eq!(
                panel.branch_base.effective().as_deref(),
                Some("feature/fix")
            );
            assert!(!panel.changes_mode_menu_handle.is_deployed());
            assert!(panel.list_focus_handle.is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_commit_editor_context_menu_clipboard_actions(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;

        for in_panel in [true, false] {
            let window_handle = cx.add_window(|window, cx| {
                let buffer = cx.new(|cx| Buffer::local("commit message", cx));
                commit_message_editor(buffer, None, project.clone(), in_panel, window, cx)
            });
            let editor = window_handle.root(cx).expect("commit editor should exist");
            let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
            editor.update_in(cx, |editor, window, cx| {
                editor.focus_handle(cx).focus(window, cx);
                editor.select_all(&Default::default(), window, cx);
            });
            cx.run_until_parked();

            let position = editor.read_with(cx, |editor, _| {
                editor
                    .last_bounds()
                    .expect("editor should be rendered")
                    .origin
                    + gpui::point(px(10.), px(10.))
            });
            let open_menu = |cx: &mut VisualTestContext| {
                cx.simulate_mouse_down(position, gpui::MouseButton::Right, Modifiers::none());
                // MouseContextMenu waits two frames before focusing its deferred element.
                for _ in 0..2 {
                    cx.update(|window, cx| {
                        window.simulate_next_frame(cx);
                    });
                }
                editor.update_in(cx, |editor, window, cx| {
                    assert!(editor.has_mouse_context_menu());
                    assert!(editor.mouse_menu_is_focused(window, cx));
                });
            };
            open_menu(cx);
            editor.update_in(cx, |editor, window, cx| {
                assert!(
                    editor.mouse_menu_is_focused(window, cx),
                    "menu should have focus"
                );
                assert!(
                    editor.has_non_empty_selection(&editor.display_snapshot(cx)),
                    "selection should remain"
                );
            });
            cx.dispatch_action(menu::SelectFirst);
            cx.dispatch_action(menu::SelectNext);
            cx.dispatch_action(menu::Confirm);
            assert!(
                editor.read_with(cx, |editor, _| !editor.has_mouse_context_menu()),
                "menu should close after Copy"
            );
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("commit message".to_string())
            );

            cx.write_to_clipboard(gpui::ClipboardItem::new_string("replacement".to_string()));
            open_menu(cx);
            cx.dispatch_action(menu::SelectLast);
            cx.dispatch_action(menu::Confirm);
            assert_eq!(
                editor.read_with(cx, |editor, cx| editor.text(cx)),
                "replacement"
            );

            cx.write_to_clipboard(gpui::ClipboardItem::new_string(" suffix".to_string()));
            open_menu(cx);
            cx.dispatch_action(menu::SelectFirst);
            cx.dispatch_action(menu::Confirm);
            assert_eq!(
                editor.read_with(cx, |editor, cx| editor.text(cx)),
                "replacement suffix",
                "with no selection, menu navigation should skip disabled Cut and Copy and select Paste"
            );
            editor.update_in(cx, |editor, window, cx| {
                editor.select_all(&Default::default(), window, cx);
            });
            open_menu(cx);
            cx.dispatch_action(menu::SelectFirst);
            cx.dispatch_action(menu::Confirm);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("replacement suffix".to_string())
            );
            assert_eq!(editor.read_with(cx, |editor, cx| editor.text(cx)), "");
            assert!(editor.read_with(cx, |editor, _| !editor.has_mouse_context_menu()));
            editor.update_in(cx, |editor, window, _| {
                assert!(editor.is_focused(window));
            });
        }
    }

    #[gpui::test]
    async fn test_fill_commit_editor_toggle(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({ "project": { ".git": {}, "src": { "main.rs": "fn main() {}" } } }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        panel.update_in(cx, |panel, window, cx| {
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Embedded);
            assert!(matches!(
                panel.commit_editor.read(cx).mode().clone(),
                EditorMode::AutoHeight { .. }
            ));

            panel.toggle_fill_commit_editor(&ToggleFillCommitEditor, window, cx);
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Expanded);
            assert!(matches!(
                panel.commit_editor.read(cx).mode().clone(),
                EditorMode::Full { .. }
            ));

            panel.toggle_fill_commit_editor(&ToggleFillCommitEditor, window, cx);
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Embedded);
            assert!(matches!(
                panel.commit_editor.read(cx).mode().clone(),
                EditorMode::AutoHeight { .. }
            ));
        });
    }

    #[gpui::test]
    async fn test_toggle_commit_editor_collapsed(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({ "project": { ".git": {}, "src": { "main.rs": "fn main() {}" } } }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        panel.update_in(cx, |panel, window, cx| {
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Embedded);

            panel.toggle_commit_editor(&ToggleCommitEditor, window, cx);
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Collapsed);

            panel.toggle_commit_editor(&ToggleCommitEditor, window, cx);
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Embedded);

            panel.toggle_fill_commit_editor(&ToggleFillCommitEditor, window, cx);
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Expanded);

            panel.toggle_commit_editor(&ToggleCommitEditor, window, cx);
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Collapsed);
            assert!(matches!(
                panel.commit_editor.read(cx).mode().clone(),
                EditorMode::AutoHeight { .. }
            ));

            panel.toggle_fill_commit_editor(&ToggleFillCommitEditor, window, cx);
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Expanded);
            assert!(matches!(
                panel.commit_editor.read(cx).mode().clone(),
                EditorMode::Full { .. }
            ));
        });
    }

    #[gpui::test]
    async fn test_toggle_fill_commit_editor_from_collapsed_persists_visibility(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({ "project": { ".git": {}, "src": { "main.rs": "fn main() {}" } } }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_commit_editor(&ToggleCommitEditor, window, cx);
            panel.toggle_fill_commit_editor(&ToggleFillCommitEditor, window, cx);
            panel.focus_editor(&FocusEditor, window, cx);
        });
        cx.executor().advance_clock(SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let restored_panel = GitPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        restored_panel.read_with(cx, |panel, _| {
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Embedded);
        });
    }

    #[gpui::test]
    async fn test_focus_handle(cx: &mut TestAppContext) {
        init_test(cx);

        let (_, _project, workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "tracked": "tracked\n",
            }),
            &[("tracked", StatusCode::Modified)],
        )
        .await;

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
        });

        // With changes present and the editor not expanded, the panel's own
        // focus handle should be returned, in order for
        // `git_panel::ToggleFocus` to focus on the panel itself.
        panel.update_in(&mut cx, |panel, _window, cx| {
            assert!(!panel.entries.is_empty());
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Embedded);
            assert_eq!(panel.focus_handle(cx), panel.focus_handle.clone());
        });

        // Expand the editor so we can later confirm that toggling focus
        // actually focuses on the commit editor, seeing as it has been
        // expanded.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_fill_commit_editor(&ToggleFillCommitEditor, window, cx);
            assert_eq!(panel.commit_editor_layout, CommitEditorLayout::Expanded);
        });

        cx.dispatch_action(super::ToggleFocus);
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(panel.commit_editor.focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_toggle_without_repository(cx: &mut TestAppContext) {
        init_test(cx);

        let (_, _project, workspace, panel, mut cx) =
            setup_git_panel_with_changes(cx, json!({ "file": "" }), &[]).await;
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
        });

        cx.dispatch_action(super::Toggle);
        cx.run_until_parked();
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(panel.active_repository.is_none());
            assert!(panel.focus_handle.is_focused(window));
            panel.focus_editor(&FocusEditor, window, cx);
            assert!(panel.focus_handle.is_focused(window));
        });
        let right_dock = workspace.read_with(&cx, |workspace, _| workspace.right_dock().clone());
        assert!(right_dock.read_with(&cx, |dock, _| dock.is_open()));

        cx.dispatch_action(super::Toggle);
        cx.run_until_parked();
        assert!(!right_dock.read_with(&cx, |dock, _| dock.is_open()));
    }

    #[gpui::test]
    async fn test_history_tab_pane_navigation_focuses_rendered_panel(cx: &mut TestAppContext) {
        init_test(cx);

        let (_, _project, workspace, panel, mut cx) =
            setup_git_panel_with_changes(cx, json!({ ".git": {} }), &[]).await;

        let center_item = workspace.update_in(&mut cx, |workspace, window, cx| {
            let center_item = cx.new(TestItem::new);
            workspace.add_item_to_active_pane(
                Box::new(center_item.clone()),
                None,
                true,
                window,
                cx,
            );
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
            center_item
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(panel.entries.is_empty());
            panel.activate_history_tab(&ActivateHistoryTab, window, cx);
        });
        center_item.update_in(&mut cx, |center_item, window, cx| {
            center_item.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();

        cx.dispatch_action(ActivatePaneRight);
        cx.run_until_parked();

        let history_panel_was_focused = panel.update_in(&mut cx, |panel, window, cx| {
            panel.focus_handle.contains_focused(window, cx)
        });

        cx.dispatch_action(ActivatePaneLeft);
        cx.run_until_parked();

        let center_item_is_focused = center_item.update_in(&mut cx, |center_item, window, cx| {
            center_item.focus_handle(cx).is_focused(window)
        });
        assert!(
            history_panel_was_focused && center_item_is_focused,
            "pane navigation should focus the History panel after moving right and restore the center item after moving left; History panel focused after moving right: {history_panel_was_focused}, center item focused after moving left: {center_item_is_focused}"
        );
    }

    #[test]
    fn test_directory_discard_tracked_changes() {
        let entry = |path, status: FileStatus| GitStatusEntry {
            repo_path: repo_path(path),
            staging: status.staging(),
            status,
            diff_stat: None,
        };

        // 1. Single tracked file that is staged.
        let entries = vec![entry(
            "directory/tracked.rs",
            FileStatus::index(StatusCode::Modified),
        )];
        let has_staged_tracked_changes = GitPanel::contains_staged_tracked_entry(&entries);
        assert!(has_staged_tracked_changes);
        assert_eq!(GitPanel::staged_tracked_entries(&entries).len(), 1);

        // 2. Single untracked file that is staged.
        let entries = vec![entry(
            "directory/new.rs",
            FileStatus::index(StatusCode::Added),
        )];
        let has_staged_tracked_changes = GitPanel::contains_staged_tracked_entry(&entries);
        assert!(!has_staged_tracked_changes);
        assert_eq!(GitPanel::staged_tracked_entries(&entries).len(), 0);

        // 3. Single tracked file that is unstaged.
        let entries = vec![entry(
            "directory/tracked.rs",
            StatusCode::Modified.worktree(),
        )];
        let has_staged_tracked_changes = GitPanel::contains_staged_tracked_entry(&entries);
        assert!(!has_staged_tracked_changes);
        assert_eq!(GitPanel::staged_tracked_entries(&entries).len(), 0);

        // 4. Single untracked file that is unstaged.
        let entries = vec![entry("directory/new.rs", FileStatus::Untracked)];
        let has_staged_tracked_changes = GitPanel::contains_staged_tracked_entry(&entries);
        assert!(!has_staged_tracked_changes);
        assert_eq!(GitPanel::staged_tracked_entries(&entries).len(), 0);

        // 5. Mixed tracked and untracked files that are both staged and
        // unstaged.
        let entries = vec![
            entry(
                "directory/staged_tracked.rs",
                FileStatus::index(StatusCode::Modified),
            ),
            entry(
                "directory/staged_new.rs",
                FileStatus::index(StatusCode::Added),
            ),
            entry(
                "directory/unstaged_tracked.rs",
                StatusCode::Modified.worktree(),
            ),
            entry("directory/unstaged_new.rs", FileStatus::Untracked),
        ];
        let has_staged_tracked_changes = GitPanel::contains_staged_tracked_entry(&entries);
        assert!(has_staged_tracked_changes);
        assert_eq!(GitPanel::staged_tracked_entries(&entries).len(), 1);
    }

    #[gpui::test]
    async fn test_discard_tracked_changes_respects_staging(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    ".git": {},
                    "staged_a.rs": "staged a content\n",
                    "staged_b.rs": "staged b content\n",
                    "unstaged.rs": "unstaged content\n",
                }
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[
                ("staged_a.rs", FileStatus::index(StatusCode::Modified)),
                ("staged_b.rs", FileStatus::index(StatusCode::Modified)),
                ("unstaged.rs", StatusCode::Modified.worktree()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;
        cx.executor().run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            panel.restore_tracked_files(&RestoreTrackedFiles, window, cx);
        });

        let (message, detail) = cx
            .pending_prompt()
            .expect("discard tracked should show a confirmation prompt");
        assert_eq!(message, "Discard changes to these files?");
        assert!(
            detail.contains("staged_a.rs"),
            "prompt should list staged_a.rs, got: {detail}"
        );
        assert!(
            detail.contains("staged_b.rs"),
            "prompt should list staged_b.rs, got: {detail}"
        );
        assert!(
            !detail.contains("unstaged.rs"),
            "prompt should NOT list unstaged.rs, got: {detail}"
        );
    }

    #[gpui::test]
    async fn test_collapse_selected_entry(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "files": {
                    "docs": {
                        "README.md": "Don't look here!"
                    },
                    "notes.txt": "Remember this."
                },
                "README.md": "Project's README."
            }),
        )
        .await;

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("files/docs/README.md", StatusCode::Modified.worktree()),
                ("files/notes.txt", StatusCode::Modified.worktree()),
                ("README.md", StatusCode::Modified.worktree()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });

        let worktree_id =
            cx.read(|cx| project.read(cx).worktrees(cx).next().unwrap().read(cx).id());
        let panel = workspace.update_in(cx, GitPanel::new);
        await_git_panel_entries(&panel, cx).await;

        // Build the `TreeKey` for both the `files/` and `files/docs/` folders
        // so we can later assert that these entries are selected.
        let files_key = TreeKey {
            section: Section::Tracked,
            path: repo_path("files/"),
        };
        let docs_key = TreeKey {
            section: Section::Tracked,
            path: repo_path("files/docs/"),
        };

        // We'll start by selecting the `README.md` file and confirming that,
        // collapsing it should simply select the previous entry
        // (`files/notes.txt`), as there's no parent folder for `README.md`.
        panel.update_in(cx, |panel, window, cx| {
            panel.select_entry_by_path(
                ProjectPath {
                    worktree_id,
                    path: RelPath::from_unix_str("README.md").unwrap().into_arc(),
                },
                window,
                cx,
            );
            panel.collapse_selected_entry(&CollapseSelectedEntry, window, cx);

            let selected_entry = panel
                .get_selected_entry()
                .and_then(GitListEntry::status_entry)
                .expect("the previous file should be selected");
            assert_eq!(selected_entry.repo_path, repo_path("files/notes.txt"));
        });

        // Confirm that, collapsing `files/docs/README.md` should select and
        // collapse the parent directory (`files/docs/`).
        panel.update_in(cx, |panel, window, cx| {
            panel.select_entry_by_path(
                ProjectPath {
                    worktree_id,
                    path: RelPath::from_unix_str("files/docs/README.md")
                        .unwrap()
                        .into_arc(),
                },
                window,
                cx,
            );
            panel.collapse_selected_entry(&CollapseSelectedEntry, window, cx);

            let state = panel
                .view_mode
                .tree_state()
                .expect("tree view should be enabled");

            assert_eq!(state.expanded_dirs.get(&docs_key), Some(&false));
            assert_eq!(state.expanded_dirs.get(&files_key), Some(&true));
            assert_eq!(
                panel
                    .get_selected_entry()
                    .and_then(GitListEntry::directory_entry)
                    .map(|directory| &directory.key),
                Some(&docs_key)
            );
        });

        // With `files/docs/` already collapsed, and selected, collapsing a
        // second time should now collapse the parent directory, `files/`.
        panel.update_in(cx, |panel, window, cx| {
            panel.collapse_selected_entry(&CollapseSelectedEntry, window, cx);

            let state = panel
                .view_mode
                .tree_state()
                .expect("tree view should be enabled");

            assert_eq!(state.expanded_dirs.get(&docs_key), Some(&false));
            assert_eq!(state.expanded_dirs.get(&files_key), Some(&false));
            assert_eq!(
                panel
                    .get_selected_entry()
                    .and_then(GitListEntry::directory_entry)
                    .map(|directory| &directory.key),
                Some(&files_key)
            );
        });
    }

    #[gpui::test]
    async fn test_stage_section_scopes_to_selected_section(cx: &mut TestAppContext) {
        use GitListEntry::*;

        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            "/root",
            json!({
                "project": {
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}",
                        "lib.rs": "pub fn hello() {}",
                    },
                    "new_file.txt": "new content",
                    "another_new.rs": "// new file",
                }
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/root/project/.git")),
            &[
                ("src/main.rs", StatusCode::Modified.worktree()),
                ("src/lib.rs", StatusCode::Modified.worktree()),
                ("new_file.txt", FileStatus::Untracked),
                ("another_new.rs", FileStatus::Untracked),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/root/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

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

        cx.executor().run_until_parked();

        let panel = workspace.update_in(cx, GitPanel::new);

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
            ],
        );

        // Staging from an untracked row must leave the tracked section alone.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(4);
            panel.stage_section(&git::StageSection, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
            ],
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(1);
            panel.stage_section(&git::StageSection, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
            ],
        );

        // Unstaging is likewise section-scoped, and unlike the header checkbox it
        // has a fixed direction rather than toggling.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(4);
            panel.unstage_section(&git::UnstageSection, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
            ],
        );

        // Re-issuing the same direction is idempotent, where a toggle would flip back.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(4);
            panel.unstage_section(&git::UnstageSection, window, cx);
        });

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

        cx.executor().run_until_parked();

        let handle = cx.update_window_entity(&panel, |panel, _, _| {
            std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
        });
        cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        handle.await;

        let entries = panel.read_with(cx, |panel, _| panel.entries.clone());
        #[rustfmt::skip]
        pretty_assertions::assert_matches!(
            entries.as_slice(),
            &[
                Header(GitHeaderEntry { header: Section::Tracked }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Staged, .. }),
                Header(GitHeaderEntry { header: Section::New }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
                Status(GitStatusEntry { staging: StageStatus::Unstaged, .. }),
            ],
        );
    }

    #[gpui::test]
    async fn test_add_to_gitignore(cx: &mut TestAppContext) {
        init_test(cx);

        // Enable tree view so directories are represented as selectable panel
        // entries.
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });

        let (fs, _project, _workspace, panel, mut cx) =
            setup_git_panel_with_changes(cx, json!({ ".git": {}, }), &[]).await;

        // Add a new untracked file under a directory so we can confirm that
        // selecting the directory still allows us to add its path to
        // `.gitignore`.
        fs.insert_tree(
            path!("/project/src"),
            json!({
                "untracked.rs": ""
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/project/.git")),
            &[("src/untracked.rs", FileStatus::Untracked)],
        );

        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            let index = directory_index_for_repo_path(&panel, &repo_path("src"))
                .expect("`src` directory should be present in the Git panel");

            panel.selected_entry = Some(index);
            panel.add_to_gitignore(&git::AddToGitignore, window, cx);
        });

        cx.run_until_parked();

        assert_eq!(
            fs.load(Path::new(path!("/project/.gitignore")))
                .await
                .expect(".gitignore should be readable"),
            "src/\n"
        );

        // Create a new directory with a tracked and untracked file, so we can
        // later confirm that its path is not added to `.gitignore`.
        fs.insert_tree(
            path!("/project/docs"),
            json!({
                "tracked.txt": "",
                "untracked.txt": ""
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("docs/tracked.txt", StatusCode::Modified.worktree()),
                ("docs/untracked.txt", FileStatus::Untracked),
            ],
        );

        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            let index = directory_index_for_repo_path(&panel, &repo_path("docs"))
                .expect("`docs` directory should be present in the Git panel");

            panel.selected_entry = Some(index);
            panel.add_to_gitignore(&git::AddToGitignore, window, cx);
        });

        cx.run_until_parked();

        assert_eq!(
            fs.load(Path::new(path!("/project/.gitignore")))
                .await
                .expect(".gitignore should be readable"),
            "src/\n"
        );
    }

    #[gpui::test]
    async fn test_add_to_git_info_exclude(cx: &mut TestAppContext) {
        init_test(cx);

        // Enable tree view so directories are represented as selectable panel
        // entries.
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });

        let (fs, _project, _workspace, panel, mut cx) =
            setup_git_panel_with_changes(cx, json!({ ".git": {}, }), &[]).await;

        // Add a new untracked file under a directory so we can confirm that
        // selecting the directory still allows us to add its path to
        // `.git/info/exclude`.
        fs.insert_tree(
            path!("/project/src"),
            json!({
                "untracked.rs": ""
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/project/.git")),
            &[("src/untracked.rs", FileStatus::Untracked)],
        );

        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            let index = directory_index_for_repo_path(&panel, &repo_path("src"))
                .expect("`src` directory should be present in the Git panel");

            panel.selected_entry = Some(index);
            panel.add_to_git_info_exclude(&git::AddToGitInfoExclude, window, cx);
        });

        cx.run_until_parked();

        assert_eq!(
            fs.load(Path::new(path!("/project/.git/info/exclude")))
                .await
                .expect(".git/info/exclude should be readable"),
            "src/\n"
        );

        // Create a new directory with a tracked and untracked file, so we can
        // later confirm that its path is not added to `.git/info/exclude`.
        fs.insert_tree(
            path!("/project/docs"),
            json!({
                "tracked.txt": "",
                "untracked.txt": ""
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("docs/tracked.txt", StatusCode::Modified.worktree()),
                ("docs/untracked.txt", FileStatus::Untracked),
            ],
        );

        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            let index = directory_index_for_repo_path(&panel, &repo_path("docs"))
                .expect("`docs` directory should be present in the Git panel");

            panel.selected_entry = Some(index);
            panel.add_to_git_info_exclude(&git::AddToGitInfoExclude, window, cx);
        });

        cx.run_until_parked();

        assert_eq!(
            fs.load(Path::new(path!("/project/.git/info/exclude")))
                .await
                .expect(".git/info/exclude should be readable"),
            "src/\n"
        );
    }

    #[gpui::test]
    async fn test_revert_directory_trashes_untracked_files(cx: &mut TestAppContext) {
        init_test(cx);

        // Enable tree view so directories are represented as selectable panel
        // entries.
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });

        let (fs, _project, _workspace, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "changes": {
                    "untracked.txt": "",
                    "nested": {
                        "untracked.txt": ""
                    }
                },
            }),
            &[],
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("changes/untracked.txt", FileStatus::Untracked),
                ("changes/nested/untracked.txt", FileStatus::Untracked),
            ],
        );

        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            let index = directory_index_for_repo_path(&panel, &repo_path("changes"))
                .expect("`changes` directory should be present in the Git panel");

            panel.selected_entry = Some(index);
            panel.revert_selected(&RestoreFile { skip_prompt: true }, window, cx);
        });

        cx.run_until_parked();
        await_git_panel_entries(&panel, &mut cx).await;

        panel.read_with(&cx, |panel, cx| {
            let repository = panel
                .active_repository
                .as_ref()
                .expect("Git panel should have an active repository")
                .read(cx);

            assert_eq!(
                repository.status_for_path(&repo_path("changes/untracked.txt")),
                None
            );
            assert_eq!(
                repository.status_for_path(&repo_path("changes/nested/untracked.txt")),
                None
            );
        })
    }

    /// Creates a project with the given HEAD, index and working tree contents,
    /// then opens the Git panel grouped by staging state.
    async fn setup_git_panel_with_index_contents(
        cx: &mut TestAppContext,
        head: &[(&str, &str)],
        index: &[(&str, &str)],
        worktree: serde_json::Value,
    ) -> (Arc<FakeFs>, Entity<GitPanel>, VisualTestContext) {
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/project"), worktree).await;
        let dot_git = Path::new(path!("/project/.git"));
        fs.set_head_for_repo(
            dot_git,
            &head
                .iter()
                .map(|(path, content)| (*path, content.to_string()))
                .collect::<Vec<_>>(),
            "deadbeef",
        );
        fs.set_index_for_repo(
            dot_git,
            &index
                .iter()
                .map(|(path, content)| (*path, content.to_string()))
                .collect::<Vec<_>>(),
        );

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().group_by =
                        Some(GitPanelGroupBy::Staging);
                })
            });
        });

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;
        cx.run_until_parked();

        (fs, panel, cx)
    }

    fn discard_row(
        panel: &Entity<GitPanel>,
        path: &str,
        section: Section,
        cx: &mut VisualTestContext,
    ) {
        panel.update_in(cx, |panel, window, cx| {
            let index = panel
                .entry_by_path_in_section(&repo_path(path), section)
                .unwrap_or_else(|| panic!("{path} should have a row in {section:?}"));
            panel.selected_entry = Some(index);
            panel.revert_selected(&RestoreFile { skip_prompt: true }, window, cx);
        });
        cx.run_until_parked();
    }

    /// Returns the working tree and index contents of `path`.
    async fn worktree_and_index(fs: &FakeFs, path: &str) -> (String, Option<String>) {
        let worktree = fs
            .load(&Path::new(path!("/project")).join(path))
            .await
            .unwrap();
        let index = fs
            .with_git_state(Path::new(path!("/project/.git")), false, |state| {
                state
                    .index_contents
                    .get(&repo_path(path))
                    .map(|content| String::from_utf8_lossy(content).into_owned())
            })
            .unwrap();
        (worktree, index)
    }

    #[gpui::test]
    async fn test_discard_row_scope_follows_section(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, panel, mut cx) = setup_git_panel_with_index_contents(
            cx,
            &[("partial.txt", "head\n")],
            &[("partial.txt", "staged\n"), ("added.txt", "staged\n")],
            json!({
                ".git": {},
                "partial.txt": "unstaged\n",
                "added.txt": "unstaged\n",
            }),
        )
        .await;

        // Discarding from the "Unstaged" section keeps the staged version, even
        // for a newly added file.
        discard_row(&panel, "partial.txt", Section::Unstaged, &mut cx);
        discard_row(&panel, "added.txt", Section::Unstaged, &mut cx);
        await_git_panel_entries(&panel, &mut cx).await;
        for path in ["partial.txt", "added.txt"] {
            assert_eq!(
                worktree_and_index(&fs, path).await,
                ("staged\n".into(), Some("staged\n".into())),
                "{path}"
            );
        }

        // Discarding from the "Staged" section restores HEAD.
        discard_row(&panel, "partial.txt", Section::Staged, &mut cx);
        await_git_panel_entries(&panel, &mut cx).await;
        assert_eq!(
            worktree_and_index(&fs, "partial.txt").await,
            ("head\n".into(), Some("head\n".into()))
        );
    }

    #[gpui::test]
    async fn test_discard_untracked_file_in_unstaged_section_trashes_it(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, panel, mut cx) = setup_git_panel_with_index_contents(
            cx,
            &[],
            &[],
            json!({
                ".git": {},
                "untracked.txt": "untracked\n",
            }),
        )
        .await;

        discard_row(&panel, "untracked.txt", Section::Unstaged, &mut cx);

        assert!(!fs.is_file(path!("/project/untracked.txt").as_ref()).await);
    }

    #[gpui::test]
    async fn test_discard_unstaged_changes_keeps_staged_row_staged(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, panel, mut cx) = setup_git_panel_with_index_contents(
            cx,
            &[("partial.txt", "head\n")],
            &[("partial.txt", "staged\n")],
            json!({
                ".git": {},
                "partial.txt": "unstaged\n",
            }),
        )
        .await;

        // Hold back the status scan so the discard's pending op stays around.
        fs.pause_events();
        discard_row(&panel, "partial.txt", Section::Unstaged, &mut cx);
        assert_eq!(
            worktree_and_index(&fs, "partial.txt").await,
            ("staged\n".into(), Some("staged\n".into()))
        );

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.update_visible_entries(window, cx);
            let index = panel
                .entry_by_path_in_section(&repo_path("partial.txt"), Section::Staged)
                .expect("the staged row should stay");
            let entry = panel.entries[index].status_entry().unwrap().clone();
            let repo = panel.active_repository.as_ref().unwrap().read(cx);
            assert!(GitPanel::stage_status_for_entry(&entry, repo).has_staged());
            assert!(panel.has_staged_changes());
        });

        fs.unpause_events_and_flush();
        await_git_panel_entries(&panel, &mut cx).await;
        cx.run_until_parked();
        panel.read_with(&cx, |panel, _| {
            assert!(
                panel
                    .entry_by_path_in_section(&repo_path("partial.txt"), Section::Unstaged)
                    .is_none()
            );
            assert!(panel.has_staged_changes());
        });
    }

    #[gpui::test]
    async fn test_discard_marked_rows_scope_follows_section(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, panel, mut cx) = setup_git_panel_with_index_contents(
            cx,
            &[
                ("partial.txt", "head\n"),
                ("both.txt", "head\n"),
                ("staged.txt", "head\n"),
            ],
            &[
                ("partial.txt", "staged\n"),
                ("both.txt", "staged\n"),
                ("staged.txt", "staged\n"),
            ],
            json!({
                ".git": {},
                "partial.txt": "unstaged\n",
                "both.txt": "unstaged\n",
                "staged.txt": "staged\n",
            }),
        )
        .await;

        panel.update_in(&mut cx, |panel, window, cx| {
            mark_file_in_section(panel, "partial.txt", Section::Unstaged);
            mark_file_in_section(panel, "both.txt", Section::Unstaged);
            mark_file_in_section(panel, "both.txt", Section::Staged);
            mark_file_in_section(panel, "staged.txt", Section::Staged);
            let partial_staged_row = panel
                .entry_by_path_in_section(&repo_path("partial.txt"), Section::Staged)
                .unwrap();
            assert!(!panel.row_is_marked(partial_staged_row));

            panel.selected_entry =
                panel.entry_by_path_in_section(&repo_path("partial.txt"), Section::Unstaged);
            panel.revert_selected(&RestoreFile { skip_prompt: true }, window, cx);
        });
        cx.run_until_parked();
        await_git_panel_entries(&panel, &mut cx).await;

        assert_eq!(
            worktree_and_index(&fs, "partial.txt").await,
            ("staged\n".into(), Some("staged\n".into()))
        );
        for path in ["both.txt", "staged.txt"] {
            assert_eq!(
                worktree_and_index(&fs, path).await,
                ("head\n".into(), Some("head\n".into())),
                "{path}"
            );
        }
    }

    async fn setup_flat_marks_fixture(
        cx: &mut TestAppContext,
    ) -> (
        Arc<FakeFs>,
        Entity<Project>,
        Entity<GitPanel>,
        VisualTestContext,
    ) {
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a.txt": "a",
                "b.txt": "b",
                "c.txt": "c",
                "new1.txt": "1",
                "new2.txt": "2",
            }),
        )
        .await;
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("a.txt", StatusCode::Modified.worktree()),
                ("b.txt", StatusCode::Modified.worktree()),
                ("c.txt", StatusCode::Modified.worktree()),
                ("new1.txt", FileStatus::Untracked),
                ("new2.txt", FileStatus::Untracked),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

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
        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        (fs, project, panel, cx)
    }

    async fn settle_git_panel(
        project: &Entity<Project>,
        panel: &Entity<GitPanel>,
        cx: &mut VisualTestContext,
    ) {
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
        cx.executor().run_until_parked();
        await_git_panel_entries(panel, cx).await;
    }

    fn staging_for(panel: &GitPanel, path: &RepoPath) -> StageStatus {
        panel
            .entries
            .iter()
            .filter_map(|entry| entry.status_entry())
            .find(|entry| &entry.repo_path == path)
            .expect("entry should exist")
            .staging
    }

    #[gpui::test]
    async fn test_mark_range_flat(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, _window, _cx| {
            let a_ix = entry_index_for_repo_path(panel, &repo_path("a.txt")).unwrap();
            let new1_ix = entry_index_for_repo_path(panel, &repo_path("new1.txt")).unwrap();

            panel.mark_range(a_ix, new1_ix);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([
                    repo_path("a.txt"),
                    repo_path("b.txt"),
                    repo_path("c.txt"),
                    repo_path("new1.txt"),
                ]),
                "range should mark all files between anchor and target, skipping the header",
            );

            panel.marked_entries.clear();
            panel.mark_range(new1_ix, a_ix);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([
                    repo_path("a.txt"),
                    repo_path("b.txt"),
                    repo_path("c.txt"),
                    repo_path("new1.txt"),
                ]),
                "a reversed range should mark the same entries",
            );
        });
    }

    #[gpui::test]
    async fn test_mark_range_tree_marks_dirs_skips_headers(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, _, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "src": {
                    "a.rs": "a",
                    "b.rs": "b",
                },
                "top.txt": "top",
            }),
            &[
                ("src/a.rs", StatusCode::Modified),
                ("src/b.rs", StatusCode::Modified),
                ("top.txt", StatusCode::Modified),
            ],
        )
        .await;

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });
        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            let dir_key = panel
                .entries
                .iter()
                .find_map(|entry| entry.directory_entry().map(|dir| dir.key.clone()))
                .expect("tree view should contain a directory row");

            panel.mark_range(0, panel.entries.len() - 1);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([
                    repo_path("src/a.rs"),
                    repo_path("src/b.rs"),
                    repo_path("top.txt"),
                ]),
                "header rows should not be marked",
            );
            assert_eq!(
                panel.marked_directories,
                HashSet::from_iter([dir_key.clone()]),
                "directory rows inside the range should be marked",
            );

            panel.clear_marks();
            panel.toggle_directory(&dir_key, window, cx);

            let src_ix = panel
                .entries
                .iter()
                .position(|entry| entry.directory_entry().is_some())
                .unwrap();
            let top_ix = entry_index_for_repo_path(panel, &repo_path("top.txt")).unwrap();
            panel.mark_range(src_ix, top_ix);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("top.txt")]),
                "files hidden in the collapsed directory are not marked individually",
            );
            assert_eq!(
                panel.marked_directories,
                HashSet::from_iter([dir_key.clone()]),
                "a collapsed directory inside the range is selected as a unit",
            );
            assert_eq!(
                panel
                    .effective_status_entries()
                    .iter()
                    .map(|entry| entry.repo_path.clone())
                    .collect::<HashSet<_>>(),
                HashSet::from_iter([
                    repo_path("src/a.rs"),
                    repo_path("src/b.rs"),
                    repo_path("top.txt"),
                ]),
                "operations expand the selected directory to its files",
            );

            panel.clear_marks();
            let hidden_ix = entry_index_for_repo_path(panel, &repo_path("src/a.rs"))
                .expect("collapsed entries should stay in the entry list");
            panel.mark_range(hidden_ix, top_ix);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("top.txt")]),
                "an anchor hidden in a collapsed directory should mark the target only",
            );
            assert_eq!(panel.marked_directories, HashSet::default());
        });
    }

    #[gpui::test]
    async fn test_shift_range_shrinks_when_reversed(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, _window, _cx| {
            // A mark from before the gesture must survive the whole gesture.
            mark_file(panel, "new1.txt");
            let a_ix = entry_index_for_repo_path(panel, &repo_path("a.txt")).unwrap();
            panel.selected_entry = Some(a_ix);
        });

        cx.simulate_modifiers_change(Modifiers {
            shift: true,
            ..Default::default()
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.select_next(&menu::SelectNext, window, cx);
            panel.select_next(&menu::SelectNext, window, cx);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([
                    repo_path("a.txt"),
                    repo_path("b.txt"),
                    repo_path("c.txt"),
                    repo_path("new1.txt"),
                ]),
                "shift+down twice should mark the anchor and two more rows",
            );

            panel.select_previous(&menu::SelectPrevious, window, cx);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([
                    repo_path("a.txt"),
                    repo_path("b.txt"),
                    repo_path("new1.txt"),
                ]),
                "shift+up should shrink the range back toward the anchor",
            );

            panel.select_previous(&menu::SelectPrevious, window, cx);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("a.txt"), repo_path("new1.txt")]),
                "shrinking to the anchor leaves only the anchor and prior marks",
            );
        });

        // Releasing shift and navigating ends the gesture; the next shift
        // press starts a new range anchored at the current cursor.
        cx.simulate_modifiers_change(Modifiers::default());
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.select_next(&menu::SelectNext, window, cx);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("a.txt"), repo_path("new1.txt")]),
                "plain navigation must not change the marks",
            );
        });
        cx.simulate_modifiers_change(Modifiers {
            shift: true,
            ..Default::default()
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.select_next(&menu::SelectNext, window, cx);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([
                    repo_path("a.txt"),
                    repo_path("b.txt"),
                    repo_path("c.txt"),
                    repo_path("new1.txt"),
                ]),
                "a new gesture anchors at the row plain navigation moved to",
            );
        });
    }

    #[gpui::test]
    async fn test_directory_selection_is_explicit(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, _, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "src": {
                    "a.rs": "a",
                    "nested": {
                        "c.rs": "c",
                    },
                },
                "top.txt": "top",
            }),
            &[
                ("src/a.rs", StatusCode::Modified),
                ("src/nested/c.rs", StatusCode::Modified),
                ("top.txt", StatusCode::Modified),
            ],
        )
        .await;

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                })
            });
        });
        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, _window, cx| {
            let directory = |panel: &GitPanel, name: &str| {
                panel
                    .entries
                    .iter()
                    .filter_map(|entry| entry.directory_entry())
                    .find(|dir| dir.name.as_ref() == name)
                    .cloned()
                    .expect("tree view should contain the directory row")
            };
            let src = directory(panel, "src");
            let src_ix = panel
                .entries
                .iter()
                .position(|entry| {
                    entry
                        .directory_entry()
                        .is_some_and(|directory| directory.key == src.key)
                })
                .unwrap();

            panel.marked_entries.clear();
            mark_file(panel, "src/a.rs");
            mark_file(panel, "src/nested/c.rs");
            assert_eq!(
                panel.marked_directories,
                HashSet::default(),
                "marking every file must not implicitly select their directories",
            );

            panel.clear_marks();
            panel.selected_entry = Some(src_ix);
            panel.toggle_mark(src_ix, cx);
            assert_eq!(
                panel.marked_directories,
                HashSet::from_iter([src.key]),
                "toggling a directory selects the directory itself",
            );
            assert_eq!(
                panel
                    .effective_status_entries()
                    .iter()
                    .map(|entry| entry.repo_path.clone())
                    .collect::<HashSet<_>>(),
                HashSet::from_iter([repo_path("src/a.rs"), repo_path("src/nested/c.rs")]),
                "operations expand a selected directory to its recursive descendants",
            );

            mark_file(panel, "top.txt");
            panel.toggle_mark(src_ix, cx);
            assert_eq!(
                panel.marked_directories,
                HashSet::default(),
                "toggling a selected directory again deselects it",
            );
        });
    }

    #[gpui::test]
    async fn test_toggle_mark_promotes_selection(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, _window, cx| {
            let a_ix = entry_index_for_repo_path(panel, &repo_path("a.txt")).unwrap();
            let b_ix = entry_index_for_repo_path(panel, &repo_path("b.txt")).unwrap();

            panel.selected_entry = Some(a_ix);
            panel.toggle_mark(b_ix, cx);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("a.txt"), repo_path("b.txt")]),
                "the first toggle should also mark the previously selected entry",
            );
            assert_eq!(panel.selected_entry, Some(b_ix));

            panel.toggle_mark(b_ix, cx);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("a.txt")]),
                "toggling a marked entry should unmark it",
            );
        });
    }

    #[gpui::test]
    async fn test_effective_status_entries_rule(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, _window, _cx| {
            let a_ix = entry_index_for_repo_path(panel, &repo_path("a.txt")).unwrap();
            panel.selected_entry = Some(a_ix);

            let paths = |panel: &GitPanel| {
                panel
                    .effective_status_entries()
                    .iter()
                    .map(|entry| entry.repo_path.clone())
                    .collect::<Vec<_>>()
            };

            assert_eq!(
                paths(panel),
                vec![repo_path("a.txt")],
                "no marks: the selection acts alone",
            );

            mark_file(panel, "b.txt");
            assert_eq!(
                paths(panel),
                vec![repo_path("a.txt")],
                "a single mark elsewhere should not override the selection",
            );

            mark_file(panel, "c.txt");
            assert_eq!(
                paths(panel),
                vec![repo_path("b.txt"), repo_path("c.txt")],
                "multiple marks win, in panel order",
            );

            let duplicate = panel
                .entries
                .iter()
                .find(|entry| {
                    entry
                        .status_entry()
                        .is_some_and(|entry| entry.repo_path == repo_path("b.txt"))
                })
                .cloned()
                .expect("b.txt should be present");
            panel.entries.push(duplicate);
            assert_eq!(
                paths(panel),
                vec![repo_path("b.txt"), repo_path("c.txt")],
                "a partially staged file shown in two sections should be included once",
            );
        });
    }

    #[gpui::test]
    async fn test_bulk_toggle_staged_mixed(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        let entries = panel.read_with(&cx, |panel, _| panel.entries.clone());
        let a_entry = entries
            .iter()
            .find(|entry| {
                entry
                    .status_entry()
                    .is_some_and(|entry| entry.repo_path == repo_path("a.txt"))
            })
            .unwrap()
            .clone();
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_staged_for_entry(&a_entry, StageIntent::Toggle, window, cx);
        });
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            assert_eq!(staging_for(panel, &repo_path("a.txt")), StageStatus::Staged);
            mark_file(panel, "a.txt");
            mark_file(panel, "b.txt");
            panel.selected_entry = entry_index_for_repo_path(panel, &repo_path("a.txt"));
            panel.toggle_staged_for_selected(&git::ToggleStaged, window, cx);
        });
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            assert_eq!(
                staging_for(panel, &repo_path("a.txt")),
                StageStatus::Staged,
                "a mixed selection should be staged as a whole",
            );
            assert_eq!(staging_for(panel, &repo_path("b.txt")), StageStatus::Staged);

            panel.toggle_staged_for_selected(&git::ToggleStaged, window, cx);
        });
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                staging_for(panel, &repo_path("a.txt")),
                StageStatus::Unstaged,
                "a fully staged selection should be unstaged as a whole",
            );
            assert_eq!(
                staging_for(panel, &repo_path("b.txt")),
                StageStatus::Unstaged
            );
        });
    }

    #[gpui::test]
    async fn test_marks_pruned_after_refresh(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, _window, _cx| {
            mark_file(panel, "a.txt");
            mark_file(panel, "b.txt");
        });

        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("b.txt", StatusCode::Modified.worktree()),
                ("c.txt", StatusCode::Modified.worktree()),
                ("new1.txt", FileStatus::Untracked),
                ("new2.txt", FileStatus::Untracked),
            ],
        );
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("b.txt")]),
                "marks for entries that left the list should be pruned",
            );
        });
    }

    #[gpui::test]
    async fn test_clear_marks_and_select(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, _window, cx| {
            mark_file(panel, "a.txt");
            mark_file(panel, "b.txt");

            let c_ix = entry_index_for_repo_path(panel, &repo_path("c.txt")).unwrap();
            panel.clear_marks_and_select(c_ix, cx);
            assert!(panel.marked_entries.is_empty());
            assert_eq!(panel.selected_entry, Some(c_ix));
        });
    }

    #[gpui::test]
    async fn test_dragged_selection_carries_marked_rows(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        fn dragged_paths(panel: &GitPanel, path: &str, cx: &App) -> HashSet<RepoPath> {
            let index = entry_index_for_repo_path(panel, &repo_path(path)).unwrap();
            let entry = panel.entries[index].status_entry().unwrap();
            let repo = panel.active_repository.as_ref().unwrap().read(cx);
            let selection = panel.dragged_selection(index, entry, repo, cx).unwrap();
            let project = panel.project.read(cx);
            selection
                .items()
                .map(|item| project.path_for_entry(item.entry_id, cx).unwrap())
                .map(|project_path| repo.project_path_to_repo_path(&project_path, cx).unwrap())
                .collect()
        }

        panel.update_in(&mut cx, |panel, _window, cx| {
            mark_file(panel, "a.txt");
            mark_file(panel, "b.txt");

            assert_eq!(
                dragged_paths(panel, "a.txt", cx),
                HashSet::from_iter([repo_path("a.txt"), repo_path("b.txt")]),
                "dragging a marked row should carry every marked row",
            );
            assert_eq!(
                dragged_paths(panel, "c.txt", cx),
                HashSet::from_iter([repo_path("c.txt")]),
                "dragging an unmarked row should carry only that row",
            );
        });
    }

    #[gpui::test]
    async fn test_shift_select_next_extends_marks(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        let (a_ix, b_ix) = panel.update_in(&mut cx, |panel, _window, _cx| {
            let a_ix = entry_index_for_repo_path(panel, &repo_path("a.txt")).unwrap();
            panel.selected_entry = Some(a_ix);
            (
                a_ix,
                entry_index_for_repo_path(panel, &repo_path("b.txt")).unwrap(),
            )
        });

        cx.simulate_modifiers_change(Modifiers {
            shift: true,
            ..Default::default()
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.select_next(&menu::SelectNext, window, cx);
        });

        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("a.txt"), repo_path("b.txt")]),
                "shift+down should mark the origin and the destination",
            );
            assert_eq!(panel.selected_entry, Some(b_ix));
            assert_ne!(a_ix, b_ix);
        });
    }

    #[gpui::test]
    async fn test_bulk_revert_prompt_cancel_mixed(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            mark_file(panel, "a.txt");
            mark_file(panel, "new1.txt");
            panel.selected_entry = entry_index_for_repo_path(panel, &repo_path("a.txt"));
            panel.revert_selected(&git::RestoreFile::default(), window, cx);
        });

        assert!(cx.has_pending_prompt(), "bulk revert should prompt once");
        cx.simulate_prompt_answer("Cancel");
        cx.executor().run_until_parked();

        assert!(fs.is_file(path!("/project/a.txt").as_ref()).await);
        assert!(fs.is_file(path!("/project/new1.txt").as_ref()).await);
        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                staging_for(panel, &repo_path("a.txt")),
                StageStatus::Unstaged
            );
        });
    }

    #[gpui::test]
    async fn test_bulk_revert_trashes_created_files(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "new1.txt": "1",
                "new2.txt": "2",
            }),
        )
        .await;
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("new1.txt", FileStatus::Untracked),
                ("new2.txt", StatusCode::Added.index()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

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
        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            mark_file(panel, "new1.txt");
            mark_file(panel, "new2.txt");
            panel.selected_entry = entry_index_for_repo_path(panel, &repo_path("new1.txt"));
            panel.revert_selected(&git::RestoreFile::default(), window, cx);
        });

        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Trash");
        cx.executor().run_until_parked();

        assert!(
            !fs.is_file(path!("/project/new1.txt").as_ref()).await,
            "created files should be trashed by bulk revert",
        );
        assert!(!fs.is_file(path!("/project/new2.txt").as_ref()).await);
    }

    #[gpui::test]
    async fn test_trash_untracked_files_keeps_added_files(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, panel, mut cx) = setup_git_panel_with_index_contents(
            cx,
            &[],
            &[("added.txt", "staged\n")],
            json!({
                ".git": {},
                "added.txt": "unstaged\n",
                "untracked.txt": "untracked\n",
            }),
        )
        .await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.clean_all(&TrashUntrackedFiles, window, cx);
        });
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Trash");
        cx.executor().run_until_parked();

        assert!(!fs.is_file(path!("/project/untracked.txt").as_ref()).await);
        assert_eq!(
            worktree_and_index(&fs, "added.txt").await,
            ("unstaged\n".into(), Some("staged\n".into()))
        );
    }

    #[gpui::test]
    async fn test_stage_and_unstage_actions_apply_to_marks(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            mark_file(panel, "a.txt");
            mark_file(panel, "b.txt");
            panel.selected_entry = entry_index_for_repo_path(panel, &repo_path("a.txt"));
            panel.stage_selected(&git::StageFile, window, cx);
        });
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            assert_eq!(staging_for(panel, &repo_path("a.txt")), StageStatus::Staged);
            assert_eq!(staging_for(panel, &repo_path("b.txt")), StageStatus::Staged);
            assert_eq!(
                staging_for(panel, &repo_path("c.txt")),
                StageStatus::Unstaged,
                "unmarked entries should be untouched",
            );

            panel.unstage_selected(&git::UnstageFile, window, cx);
        });
        settle_git_panel(&project, &panel, &mut cx).await;

        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                staging_for(panel, &repo_path("a.txt")),
                StageStatus::Unstaged
            );
            assert_eq!(
                staging_for(panel, &repo_path("b.txt")),
                StageStatus::Unstaged
            );
        });
    }

    #[gpui::test]
    async fn test_cancel_clears_marks_only_on_changes_tab(cx: &mut TestAppContext) {
        init_test(cx);
        let (_fs, _project, panel, mut cx) = setup_flat_marks_fixture(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            mark_file(panel, "a.txt");
            mark_file(panel, "b.txt");

            panel.cancel(&menu::Cancel, window, cx);
            assert!(
                panel.marked_entries.is_empty(),
                "cancel on the changes tab should clear the marks",
            );

            panel.active_tab = GitPanelTab::History;
            mark_file(panel, "a.txt");
            panel.cancel(&menu::Cancel, window, cx);
            assert_eq!(
                marked_paths(panel),
                HashSet::from_iter([repo_path("a.txt")]),
                "cancel on the history tab should leave changes-tab marks alone",
            );
        });
    }

    #[gpui::test]
    async fn test_marks_cleared_on_repo_switch(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project-a": {
                    ".git": {},
                    "x.txt": "a",
                },
                "project-b": {
                    ".git": {},
                    "x.txt": "b",
                },
            }),
        )
        .await;
        fs.set_status_for_repo(
            path!("/root/project-a/.git").as_ref(),
            &[("x.txt", StatusCode::Modified.worktree())],
        );
        fs.set_status_for_repo(
            path!("/root/project-b/.git").as_ref(),
            &[("x.txt", StatusCode::Modified.worktree())],
        );

        let project = Project::test(
            fs.clone(),
            [
                Path::new(path!("/root/project-a")),
                Path::new(path!("/root/project-b")),
            ],
            cx,
        )
        .await;
        let (repository_a, repository_b) = project.read_with(cx, |project, cx| {
            let git_store = project.git_store().clone();
            let mut repository_a = None;
            let mut repository_b = None;
            for repository in git_store.read(cx).repositories().values() {
                let work_directory_abs_path = &repository.read(cx).work_directory_abs_path;
                if work_directory_abs_path.as_ref() == Path::new(path!("/root/project-a")) {
                    repository_a = Some(repository.clone());
                } else if work_directory_abs_path.as_ref() == Path::new(path!("/root/project-b")) {
                    repository_b = Some(repository.clone());
                }
            }
            (
                repository_a.expect("should have repository for project-a"),
                repository_b.expect("should have repository for project-b"),
            )
        });
        repository_a.update(cx, |repository, cx| repository.set_as_active_repository(cx));

        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.executor().run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        await_git_panel_entries(&panel, &mut cx).await;

        panel.update_in(&mut cx, |panel, _window, _cx| {
            assert!(
                entry_index_for_repo_path(panel, &repo_path("x.txt")).is_some(),
                "repo A should list x.txt",
            );
            mark_file(panel, "x.txt");
        });

        repository_b.update(&mut cx, |repository, cx| {
            repository.set_as_active_repository(cx)
        });
        cx.executor().run_until_parked();
        await_git_panel_entries(&panel, &mut cx).await;

        panel.read_with(&cx, |panel, _| {
            assert!(
                entry_index_for_repo_path(panel, &repo_path("x.txt")).is_some(),
                "repo B should list its own x.txt",
            );
            assert!(
                panel.marked_entries.is_empty(),
                "marks must not carry over to another repository",
            );
        });
    }

    struct BranchModeTest {
        fs: Arc<FakeFs>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        panel: Entity<GitPanel>,
    }

    /// A branch whose merge base has `a.txt`, `c.txt` and `d.txt`: `a.txt`
    /// changed in a commit, `d.txt` has an uncommitted change, `b.txt` is
    /// untracked, and `c.txt` is unchanged.
    async fn setup_branch_mode_test(
        cx: &mut TestAppContext,
        default_branch_ref: Option<&str>,
    ) -> (BranchModeTest, VisualTestContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a.txt": "A2",
                "b.txt": "B",
                "c.txt": "C",
                "d.txt": "D2",
            }),
        )
        .await;
        let dot_git = Path::new(path!("/project/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state.default_branch_ref = default_branch_ref.map(str::to_owned);
        })
        .unwrap();
        fs.set_head_and_index_for_repo(
            dot_git,
            &[
                ("a.txt", "A2".into()),
                ("c.txt", "C".into()),
                ("d.txt", "D".into()),
            ],
        );
        fs.set_merge_base_content_for_repo(
            dot_git,
            &[
                ("a.txt", "A1".into()),
                ("c.txt", "C".into()),
                ("d.txt", "D".into()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();

        let panel = workspace.update_in(&mut cx, GitPanel::new);
        settle_branch_mode(&mut cx);

        (
            BranchModeTest {
                fs,
                project,
                workspace,
                panel,
            },
            cx,
        )
    }

    fn settle_branch_mode(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.executor().advance_clock(2 * UPDATE_DEBOUNCE);
        }
        cx.run_until_parked();
    }

    fn branch_base(panel: &Entity<GitPanel>, cx: &mut VisualTestContext) -> Option<String> {
        panel.read_with(cx, |panel, _| {
            panel.branch_base.effective().map(|base| base.to_string())
        })
    }

    fn listed_paths(panel: &Entity<GitPanel>, cx: &mut VisualTestContext) -> Vec<String> {
        panel.read_with(cx, |panel, _| {
            panel
                .entries
                .iter()
                .filter_map(|entry| entry.status_entry())
                .map(|entry| entry.repo_path.as_unix_str().to_owned())
                .collect()
        })
    }

    fn uncommitted_paths(panel: &Entity<GitPanel>, cx: &mut VisualTestContext) -> Vec<String> {
        panel.read_with(cx, |panel, _| {
            panel
                .change_entries
                .iter()
                .map(|entry| entry.repo_path.as_unix_str().to_owned())
                .sorted()
                .collect()
        })
    }

    fn branch_diff_bases(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .items_of_type::<BranchDiff>(cx)
                .filter_map(|branch_diff| match branch_diff.read(cx).diff_base(cx) {
                    DiffBase::Merge { base_ref } => Some(base_ref.to_string()),
                    DiffBase::Head | DiffBase::Index | DiffBase::Staged => None,
                })
                .collect()
        })
    }

    fn open_branch_diff_tab(test: &BranchModeTest, base_ref: &str, cx: &mut VisualTestContext) {
        let repo = test
            .project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .unwrap();
        let project = test.project.clone();
        let base_ref = SharedString::from(base_ref.to_owned());
        test.workspace.update_in(cx, |workspace, window, cx| {
            BranchDiff::deploy_branch_diff_with_base_ref(
                workspace, project, repo, base_ref, None, None, window, cx,
            );
        });
        settle_branch_mode(cx);
    }

    #[gpui::test]
    async fn test_branch_mode_lists_all_changes_since_base(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel;

        assert_eq!(listed_paths(&panel, cx), ["d.txt", "b.txt"]);

        panel.update_in(cx, |panel, window, cx| {
            panel.enter_branch_mode(window, cx);
        });
        settle_branch_mode(cx);

        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);
        panel.read_with(cx, |panel, _| {
            assert_eq!(
                panel.branch_base.effective().as_deref(),
                Some("origin/main")
            );
            assert_eq!(panel.section_file_counts.get(&Section::Branch), Some(&3));
            assert_eq!(panel.changes_count, 2);
            assert!(
                !panel
                    .entries
                    .iter()
                    .any(|entry| matches!(entry, GitListEntry::Header(_))),
                "the branch list has no section headers",
            );
        });
        assert_eq!(
            uncommitted_paths(&panel, cx),
            ["b.txt", "d.txt"],
            "committing still acts on the uncommitted files",
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.enter_uncommitted_mode(window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(listed_paths(&panel, cx), ["d.txt", "b.txt"]);
        panel.read_with(cx, |panel, _| assert!(panel.branch_list().is_none()));

        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes_since("develop".into(), window, cx);
        });
        settle_branch_mode(cx);
        // The fake repository lists the same files for every base, so check
        // that the list itself moved to the new base.
        panel.read_with(cx, |panel, cx| {
            assert!(panel.is_branch_mode());
            assert_eq!(panel.branch_base.effective().as_deref(), Some("develop"));
            assert_eq!(
                panel.branch_list().unwrap().read(cx).diff_base(),
                &DiffBase::Merge {
                    base_ref: "develop".into()
                }
            );
        });
    }

    #[gpui::test]
    async fn test_branch_mode_rows_across_base_switches(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();
        let dot_git = Path::new(path!("/project/.git"));
        let switch_base = |base: &'static str, cx: &mut VisualTestContext| {
            panel.update_in(cx, |panel, window, cx| {
                panel.show_branch_changes_since(base.into(), window, cx);
            });
        };
        let tree_diff_failed = |cx: &mut VisualTestContext| {
            panel.read_with(cx, |panel, cx| {
                panel
                    .branch_list()
                    .is_some_and(|list| list.read(cx).tree_diff_error().is_some())
            })
        };

        panel.update_in(cx, |panel, window, cx| {
            panel.enter_branch_mode(window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);

        // The fake repository has one merge base for every ref, so change it
        // without a git event before switching.
        let origin_main_merge_base = test
            .fs
            .with_git_state(dot_git, false, |state| {
                let merge_base = state.merge_base_contents.clone();
                state.merge_base_contents.remove(&repo_path("c.txt"));
                merge_base
            })
            .unwrap();
        switch_base("develop", cx);
        settle_branch_mode(cx);
        assert_eq!(
            listed_paths(&panel, cx),
            ["a.txt", "b.txt", "c.txt", "d.txt"]
        );

        // A merge base blob that can't be read makes the reload fail. Reloads
        // only run when statuses change, so stage a file to start one.
        test.fs
            .with_git_state(dot_git, false, |state| {
                state
                    .merge_base_contents
                    .insert(repo_path("a.txt"), Oid::from_bytes(&[1; 20]).unwrap());
            })
            .unwrap();
        test.fs.set_index_for_repo(
            dot_git,
            &[
                ("a.txt", "A2".into()),
                ("c.txt", "C".into()),
                ("d.txt", "D2".into()),
            ],
        );
        settle_branch_mode(cx);
        assert!(tree_diff_failed(cx));
        assert!(
            listed_paths(&panel, cx).is_empty(),
            "a failed reload hides the rows from the last load",
        );

        test.fs
            .with_git_state(dot_git, false, |state| {
                state.merge_base_contents = origin_main_merge_base;
            })
            .unwrap();
        switch_base("origin/main", cx);
        assert!(
            listed_paths(&panel, cx).is_empty(),
            "switching away from a failed base doesn't bring its rows back",
        );
        settle_branch_mode(cx);
        assert!(!tree_diff_failed(cx));
        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);
    }

    #[gpui::test]
    async fn test_branch_mode_ignores_staging_actions(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();
        test.workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.enter_branch_mode(window, cx);
        });
        settle_branch_mode(cx);

        let d_index = panel.read_with(cx, |panel, _| {
            panel.entry_by_path(&repo_path("d.txt")).unwrap()
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(d_index);
            panel.focus_handle.focus(window, cx);
        });
        // Actions only reach the panel's handlers once it has been drawn.
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.dispatch_action(ToggleStaged);
        settle_branch_mode(cx);

        let staging = test.project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .unwrap()
                .read(cx)
                .status_for_path(&repo_path("d.txt"))
                .unwrap()
                .status
                .staging()
        });
        assert_eq!(staging, StageStatus::Unstaged);
        let index = test
            .fs
            .with_git_state(Path::new(path!("/project/.git")), false, |state| {
                state.index_contents.get(&repo_path("d.txt")).cloned()
            })
            .unwrap();
        assert_eq!(index, Some(b"D".to_vec()));
    }

    #[gpui::test]
    async fn test_branch_mode_follows_active_branch_diff(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();
        let base = |cx: &mut VisualTestContext| {
            panel.read_with(cx, |panel, _| {
                panel.branch_base.effective().map(|base| base.to_string())
            })
        };

        open_branch_diff_tab(&test, "release", cx);
        assert_eq!(base(cx), None);

        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        settle_branch_mode(cx);
        panel.read_with(cx, |panel, cx| {
            let branch_list = panel.branch_list().unwrap().read(cx);
            assert_eq!(
                branch_list.diff_base(),
                &DiffBase::Merge {
                    base_ref: "release".into()
                }
            );
        });

        open_branch_diff_tab(&test, "develop", cx);
        assert_eq!(base(cx).as_deref(), Some("develop"));

        panel.update_in(cx, |panel, window, cx| {
            panel.set_branch_base("feature".into(), window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(base(cx).as_deref(), Some("feature"));
        assert_eq!(
            branch_diff_bases(&test.workspace, cx),
            ["release", "develop"]
        );

        let release_tab = test.workspace.read_with(cx, |workspace, cx| {
            workspace.items_of_type::<BranchDiff>(cx).next().unwrap()
        });
        test.workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&release_tab, true, true, window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(base(cx).as_deref(), Some("release"));

        let release_list =
            release_tab.read_with(cx, |branch_diff, cx| branch_diff.branch_diff_list(cx));
        release_list.update(cx, |branch_list, cx| {
            branch_list.set_diff_base(
                DiffBase::Merge {
                    base_ref: "hotfix".into(),
                },
                cx,
            );
        });
        settle_branch_mode(cx);
        assert_eq!(base(cx).as_deref(), Some("hotfix"));
    }

    #[gpui::test]
    async fn test_following_another_branch_diff_drops_previous_rows(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        open_branch_diff_tab(&test, "release", cx);
        open_branch_diff_tab(&test, "develop", cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);

        let release_tab = test.workspace.read_with(cx, |workspace, cx| {
            workspace.items_of_type::<BranchDiff>(cx).next().unwrap()
        });
        test.workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&release_tab, true, true, window, cx);
        });
        assert_eq!(branch_base(&panel, cx).as_deref(), Some("release"));
        assert!(
            listed_paths(&panel, cx).is_empty(),
            "rows from the previous base are dropped without waiting for the debounce",
        );

        settle_branch_mode(cx);
        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);
    }

    #[gpui::test]
    async fn test_followed_tab_base_change_drops_previous_rows(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        open_branch_diff_tab(&test, "develop", cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);

        let tab_list = test.workspace.read_with(cx, |workspace, cx| {
            let tab = workspace.items_of_type::<BranchDiff>(cx).next().unwrap();
            tab.read(cx).branch_diff_list(cx)
        });
        tab_list.update(cx, |list, cx| {
            list.set_diff_base(
                DiffBase::Merge {
                    base_ref: "hotfix".into(),
                },
                cx,
            );
        });
        assert_eq!(branch_base(&panel, cx).as_deref(), Some("hotfix"));
        assert!(
            listed_paths(&panel, cx).is_empty(),
            "rows from the previous base are dropped without waiting for the debounce",
        );
    }

    #[gpui::test]
    async fn test_new_default_branch_drops_previous_rows(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        panel.update_in(cx, |panel, window, cx| {
            panel.enter_branch_mode(window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);

        test.fs
            .with_git_state(Path::new(path!("/project/.git")), false, |state| {
                state.default_branch_ref = Some("refs/remotes/origin/develop".to_owned());
            })
            .unwrap();
        panel.update_in(cx, |panel, window, cx| {
            panel.default_branch_may_have_changed(window, cx);
        });
        // Runs the lookup without advancing the clock to the debounce.
        while cx.executor().tick() {}
        assert_eq!(branch_base(&panel, cx).as_deref(), Some("origin/develop"));
        assert!(
            listed_paths(&panel, cx).is_empty(),
            "rows from the previous base are dropped without waiting for the debounce",
        );
    }

    #[gpui::test]
    async fn test_show_branch_changes_drops_rows_of_previous_base(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        open_branch_diff_tab(&test, "develop", cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes_since("feature".into(), window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);

        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        assert_eq!(branch_base(&panel, cx).as_deref(), Some("develop"));
        assert!(
            listed_paths(&panel, cx).is_empty(),
            "rows from the previous base are dropped without waiting for the debounce",
        );
    }

    #[gpui::test]
    async fn test_branch_mode_opens_branch_diff_at_panel_base(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        panel.update_in(cx, |panel, window, cx| {
            panel.enter_branch_mode(window, cx);
        });
        settle_branch_mode(cx);

        let d_index = panel.read_with(cx, |panel, _| {
            panel.entry_by_path(&repo_path("d.txt")).unwrap()
        });
        for _ in 0..2 {
            panel.update_in(cx, |panel, window, cx| {
                panel.selected_entry = Some(d_index);
                panel.open_diff(&menu::Confirm, window, cx);
            });
            settle_branch_mode(cx);
        }

        assert_eq!(
            branch_diff_bases(&test.workspace, cx),
            ["origin/main"],
            "opening a row reuses the tab at the panel's base",
        );
        let active_base = test.workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<BranchDiff>(cx)
                .map(|branch_diff| branch_diff.read(cx).diff_base(cx).clone())
        });
        assert_eq!(
            active_base,
            Some(DiffBase::Merge {
                base_ref: "origin/main".into()
            })
        );
    }

    #[gpui::test]
    async fn test_branch_mode_row_open_in_new_tab_shows_that_row(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        panel.update_in(cx, |panel, window, cx| {
            panel.enter_branch_mode(window, cx);
        });
        settle_branch_mode(cx);

        let d_index = panel.read_with(cx, |panel, _| {
            panel.entry_by_path(&repo_path("d.txt")).unwrap()
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = Some(d_index);
            panel.open_diff(&menu::Confirm, window, cx);
        });
        settle_branch_mode(cx);

        let shown_path = test.workspace.read_with(cx, |workspace, cx| {
            let branch_diff = workspace.active_item_as::<BranchDiff>(cx)?;
            branch_diff.read(cx).active_project_path(cx)
        });
        assert_eq!(
            shown_path.map(|project_path| project_path.path.as_unix_str().to_owned()),
            Some("d.txt".to_owned()),
            "the new tab waits for its files to load before scrolling to the row",
        );
    }

    #[gpui::test]
    async fn test_branch_mode_row_open_focuses_like_uncommitted_mode(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        // Focus only stays on a drawn panel; otherwise the workspace takes
        // it back for the active item.
        test.workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.enter_branch_mode(window, cx);
            panel.list_focus_handle.focus(window, cx);
        });
        settle_branch_mode(cx);

        let open_row = |path: &str, cx: &mut VisualTestContext| {
            let index = panel.read_with(cx, |panel, _| {
                panel.entry_by_path(&repo_path(path)).unwrap()
            });
            panel.update_in(cx, |panel, window, cx| {
                panel.selected_entry = Some(index);
                panel.open_diff(&menu::Confirm, window, cx);
            });
            settle_branch_mode(cx);
        };
        let focus = |cx: &mut VisualTestContext| {
            let branch_diff = test.workspace.read_with(cx, |workspace, cx| {
                workspace.active_item_as::<BranchDiff>(cx).unwrap()
            });
            cx.update(|window, cx| {
                let panel = panel.read(cx);
                (
                    panel.list_focus_handle.is_focused(window)
                        && panel.focus_handle.contains_focused(window, cx),
                    branch_diff.focus_handle(cx).contains_focused(window, cx),
                )
            })
        };

        open_row("d.txt", cx);
        assert_eq!(
            focus(cx),
            (true, false),
            "opening a row in a new tab keeps focus in the panel",
        );

        open_row("a.txt", cx);
        assert_eq!(
            focus(cx),
            (true, false),
            "opening another row in the existing tab keeps focus in the panel",
        );

        open_row("a.txt", cx);
        assert_eq!(
            focus(cx),
            (false, true),
            "opening the row the tab already shows focuses the tab",
        );
    }

    struct MenuHost(Entity<ContextMenu>);

    impl Render for MenuHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.0.clone())
        }
    }

    #[gpui::test]
    async fn test_compare_against_base_submenu_picks_base(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();
        test.fs.insert_branches(
            Path::new(path!("/project/.git")),
            &["feature", "develop", "release"],
        );
        settle_branch_mode(cx);

        // The submenu is placed using its trigger's bounds from the previous
        // frame, so it takes a couple of frames to appear.
        let draw = |cx: &mut VisualTestContext| {
            for _ in 0..3 {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                cx.run_until_parked();
            }
        };
        // Hosts the menu in its own window so the test can focus it directly;
        // a popover only takes focus on a later platform frame.
        let open_menu = |cx: &mut VisualTestContext| {
            let panel = panel.downgrade();
            let mut menu = None;
            let window = cx.cx.add_window(|window, cx| {
                let context_menu = GitPanel::changes_mode_menu(panel, window, cx);
                menu = Some(context_menu.clone());
                MenuHost(context_menu)
            });
            let menu = menu.unwrap();
            let mut menu_cx = VisualTestContext::from_window(window.into(), &cx.cx);
            menu_cx.update(|window, cx| window.focus(&menu.focus_handle(cx), cx));
            draw(&mut menu_cx);
            // "Compare Against Base" is the last item; opening it from the
            // keyboard must hand focus to the picker's search field.
            menu_cx.dispatch_action(menu::SelectLast);
            menu_cx.dispatch_action(menu::SelectChild);
            draw(&mut menu_cx);
            (menu, menu_cx)
        };

        let (menu, mut menu_cx) = open_menu(cx);
        menu_cx.dispatch_action(menu::Cancel);
        draw(&mut menu_cx);
        let parent_focused = menu_cx.update(|window, cx| menu.focus_handle(cx).is_focused(window));
        assert!(parent_focused, "escape returns to the parent menu");

        let (_menu, mut menu_cx) = open_menu(cx);
        menu_cx.simulate_input("develop");
        draw(&mut menu_cx);
        menu_cx.dispatch_action(menu::Confirm);
        settle_branch_mode(cx);

        panel.read_with(cx, |panel, _| {
            assert!(panel.is_branch_mode());
            assert_eq!(panel.branch_base.effective().as_deref(), Some("develop"));
        });
    }

    #[gpui::test]
    async fn test_compare_against_base_action_opens_picker(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel.clone();
        test.workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
        });

        // Workspace actions run while the workspace is being updated, so
        // opening the picker must not update the workspace again.
        cx.dispatch_action(CompareAgainstBase);
        cx.run_until_parked();

        let picker_opened = test.workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<branch_picker::BranchList>(cx)
                .is_some()
        });
        assert!(picker_opened);
    }

    #[gpui::test]
    async fn test_branch_mode_needs_a_base(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, None).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            assert!(!panel.is_branch_mode());
        });
        let picker_opened = test.workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<branch_picker::BranchList>(cx)
                .is_some()
        });
        assert!(
            picker_opened,
            "without a base, the base picker opens instead"
        );
        cx.dispatch_action(menu::Cancel);

        open_branch_diff_tab(&test, "release", cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        settle_branch_mode(cx);
        assert_eq!(listed_paths(&panel, cx), ["a.txt", "b.txt", "d.txt"]);
    }

    fn base_picker_open(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> bool {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<branch_picker::BranchList>(cx)
                .is_some()
        })
    }

    // Without a default branch, a request still pending when the lookup
    // finishes opens the base picker, so each case would end with one open.
    // Marking the default stale makes the next request wait on a new lookup.
    #[gpui::test]
    async fn test_newer_navigation_drops_pending_branch_changes(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, None).await;
        let cx = &mut cx;
        let panel = test.panel.clone();
        test.fs
            .insert_branches(Path::new(path!("/project/.git")), &["develop"]);
        settle_branch_mode(cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
            panel.show_uncommitted_changes(&ShowUncommittedChanges, window, cx);
        });
        settle_branch_mode(cx);
        assert!(!base_picker_open(&test.workspace, cx));
        panel.read_with(cx, |panel, _| assert!(!panel.is_branch_mode()));

        panel.update_in(cx, |panel, window, cx| {
            panel.default_branch_may_have_changed(window, cx);
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
            panel.activate_history_tab(&ActivateHistoryTab, window, cx);
        });
        settle_branch_mode(cx);
        assert!(!base_picker_open(&test.workspace, cx));
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.active_tab, GitPanelTab::History);
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.default_branch_may_have_changed(window, cx);
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
            panel.choose_branch_base(window, cx);
        });
        settle_branch_mode(cx);
        assert!(
            base_picker_open(&test.workspace, cx),
            "the pending request must not toggle the picker closed"
        );
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        assert!(!base_picker_open(&test.workspace, cx));

        panel.update_in(cx, |panel, window, cx| {
            panel.default_branch_may_have_changed(window, cx);
            panel.show_branch_changes_and_open_diff(window, cx);
            panel.show_branch_changes_since("develop".into(), window, cx);
        });
        settle_branch_mode(cx);
        assert!(!base_picker_open(&test.workspace, cx));
        assert!(branch_diff_bases(&test.workspace, cx).is_empty());
        panel.read_with(cx, |panel, _| {
            assert!(panel.is_branch_mode());
            assert_eq!(panel.branch_base.effective().as_deref(), Some("develop"));
        });
    }

    #[gpui::test]
    async fn test_dropping_pending_branch_changes_drops_its_adopted_base(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, None).await;
        let cx = &mut cx;
        let panel = test.panel.clone();
        let repo = test
            .project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .unwrap();

        // Each step runs before the lookup the first request started can
        // finish, so the second request adopts the tab's base and then waits.
        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        let project = test.project.clone();
        test.workspace.update_in(cx, |workspace, window, cx| {
            BranchDiff::deploy_branch_diff_with_base_ref(
                workspace,
                project,
                repo,
                "release".into(),
                None,
                None,
                window,
                cx,
            );
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
            panel.show_uncommitted_changes(&ShowUncommittedChanges, window, cx);
        });
        settle_branch_mode(cx);

        panel.read_with(cx, |panel, _| {
            assert!(!panel.is_branch_mode());
            assert_eq!(
                panel.branch_base.effective(),
                None,
                "uncommitted mode keeps no base from the dropped request",
            );
        });
    }

    #[gpui::test]
    async fn test_lookup_woken_before_a_repository_switch_is_ignored(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
        let cx = &mut cx;
        let panel = test.panel;
        let repo = test
            .project
            .read_with(cx, |project, cx| project.active_repository(cx).unwrap());

        // A git job notifies right before sending its result, so a switch queued
        // on that notify runs after the lookup wakes but before it runs.
        let mut checked_switches = 0;
        for switch_on_notify in 0.. {
            let notifies = Rc::new(Cell::new(0));
            let switched = Rc::new(Cell::new(None));
            let _subscription = cx.update(|window, cx| {
                let window_handle = window.window_handle();
                let panel = panel.clone();
                let notifies = notifies.clone();
                let switched = switched.clone();
                cx.observe(&repo, move |_, cx| {
                    let notify = notifies.get();
                    notifies.set(notify + 1);
                    if notify != switch_on_notify {
                        return;
                    }
                    let panel = panel.clone();
                    let switched = switched.clone();
                    cx.spawn(async move |cx| {
                        cx.update_window(window_handle, |_, window, cx| {
                            panel.update(cx, |panel, cx| {
                                switched.set(Some(panel.is_branch_mode()));
                                panel.reset_branch_state(window, cx);
                            });
                        })
                        .ok();
                    })
                    .detach();
                })
            });
            panel.update_in(cx, |panel, window, cx| {
                panel.show_branch_changes(&ShowBranchChanges, window, cx);
            });
            settle_branch_mode(cx);
            // Past the last notify, or the request finished before the switch.
            let Some(false) = switched.get() else {
                break;
            };
            checked_switches += 1;
            panel.read_with(cx, |panel, _| {
                assert_eq!(
                    panel.branch_base.effective(),
                    None,
                    "a switch on notify {switch_on_notify} kept the previous repository's default",
                );
            });
        }
        assert!(checked_switches > 0);
    }

    #[gpui::test]
    async fn test_newer_branch_changes_request_replaces_pending_one(cx: &mut TestAppContext) {
        let (test, mut cx) = setup_branch_mode_test(cx, None).await;
        let cx = &mut cx;
        let panel = test.panel.clone();

        panel.update_in(cx, |panel, window, cx| {
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        settle_branch_mode(cx);
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        assert!(!base_picker_open(&test.workspace, cx));

        // The first request starts a refresh of the missing default. The second
        // must wait on it too, or it opens the picker now and the first one
        // toggles it closed when the refresh finishes.
        panel.update_in(cx, |panel, window, cx| {
            panel.default_branch_may_have_changed(window, cx);
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
            panel.show_branch_changes(&ShowBranchChanges, window, cx);
        });
        settle_branch_mode(cx);
        assert!(base_picker_open(&test.workspace, cx));
    }

    #[gpui::test]
    async fn test_repository_open_error_is_not_reported_as_unsafe_repository(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (_, _, _, panel, cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": "gitdir: ./missing\n",
                "file.txt": "content",
            }),
            &[],
        )
        .await;
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                panel.git_access,
                Some(Err(SharedString::from(format!(
                    "opening repository at {:?}: pointed-to git dir {:?} not found",
                    Path::new(path!("/project/.git")),
                    Path::new(path!("/project/missing")),
                )))),
            );
        });
    }

    #[gpui::test]
    async fn test_dubious_ownership_and_failed_trust_directory(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, _, _, panel, mut cx) = setup_git_panel_with_changes(
            cx,
            json!({
                ".git": {},
                "file.txt": "content",
            }),
            &[],
        )
        .await;
        cx.run_until_parked();
        panel.read_with(&cx, |panel, _| {
            assert_eq!(panel.git_access, Some(Ok(GitAccess::Yes)));
        });

        fs.with_git_state(Path::new(path!("/project/.git")), false, |state| {
            state.access = GitAccess::No;
        })
        .unwrap();
        cx.update(|_, cx| GitStore::rescan_after_global_config_write(cx));
        await_git_panel_entries(&panel, &mut cx).await;
        cx.run_until_parked();
        panel.read_with(&cx, |panel, _| {
            assert_eq!(panel.git_access, Some(Ok(GitAccess::No)));
        });

        let created_toasts = Rc::new(Cell::new(0));
        let _toast_subscription = cx.update(|_, cx| {
            let created_toasts = created_toasts.clone();
            cx.observe_new::<StatusToast>(move |_, _, _| {
                created_toasts.set(created_toasts.get() + 1);
            })
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.add_safe_directory(window, cx)
        });
        cx.run_until_parked();
        assert_eq!(created_toasts.get(), 1);
    }
}
