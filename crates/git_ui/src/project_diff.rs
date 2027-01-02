use crate::{
    branch_diff::BranchDiff,
    diff_multibuffer::DiffMultibuffer,
    git_panel::{GitPanel, GitPanelAddon, GitStatusEntry},
    staged_diff::StagedDiff,
    unstaged_diff::UnstagedDiff,
};
use anyhow::{Context as _, Result};
use buffer_diff::DiffHunkSecondaryStatus;
use editor::{
    DefaultDiffHunkRenderer, Editor, EditorEvent, SplittableEditor,
    actions::{GoToHunk, GoToPreviousHunk, SendReviewToAgent},
};
use git::{Commit, StageAll, StageAndNext, ToggleStaged, UnstageAll, UnstageAndNext};
use gpui::{
    Action, App, AppContext as _, Entity, EventEmitter, FocusHandle, Focusable, Render,
    Subscription, Task, WeakEntity, actions,
};
use language::Capability;
use multi_buffer::MultiBuffer;
use project::{
    Project, ProjectPath,
    git_store::{
        Repository,
        diff_buffer_list::{self, DiffBase},
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{GitDiffBaseSetting, SettingsStore};
use std::any::{Any, TypeId};
use std::sync::Arc;
use ui::{DiffStat, Divider, Tooltip, prelude::*};
use workspace::{
    ItemNavHistory, SerializableItem, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
    Workspace,
    item::{Item, ItemEvent, ItemHandle, SaveOptions},
    searchable::SearchableItemHandle,
};
use zed_actions::git as git_actions;

actions!(
    git,
    [
        /// Shows the diff against the configured diff base: working changes
        /// relative to HEAD, or all branch changes relative to the default
        /// branch, following the `git.diff_base` setting.
        Diff,
        /// Shows working changes relative to HEAD.
        DiffHead,
        /// Toggles the git diff base between HEAD and the default branch.
        ToggleDiffBase,
        /// Adds files to the git staging area.
        Add,
        /// Opens a new agent thread with the branch diff for review.
        ReviewDiff,
        /// Compare with a specific branch
        CompareWithBranch,
    ]
);

/// Shows the diff between the working directory and your default
/// branch (typically main or master).
#[derive(PartialEq, Clone, Deserialize, Default, JsonSchema, Action)]
#[action(namespace = git, name = "DiffBranch", deprecated_aliases = ["git::BranchDiff"])]
pub(crate) struct DeployBranchDiff;

pub struct ProjectDiff {
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    diff: Entity<DiffMultibuffer>,
    _diff_event_subscription: Subscription,
    _diff_observation: Subscription,
}

impl ProjectDiff {
    pub(crate) fn register(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
        workspace.register_action(Self::deploy);
        workspace.register_action(|workspace, _: &DiffHead, window, cx| {
            Self::deploy_at(workspace, None, window, cx);
        });
        workspace.register_action(|workspace, _: &ToggleDiffBase, _window, cx| {
            settings::update_settings_file(
                workspace.app_state().fs.clone(),
                cx,
                move |settings, _| {
                    let git = settings.git.get_or_insert_default();
                    git.diff_base = Some(match git.diff_base.unwrap_or_default() {
                        GitDiffBaseSetting::Head => GitDiffBaseSetting::DefaultBranch,
                        GitDiffBaseSetting::DefaultBranch => GitDiffBaseSetting::Head,
                    });
                },
            );
        });
        workspace.register_action(
            |workspace, _: &git_actions::ViewUncommittedChanges, window, cx| {
                Self::deploy_at(workspace, None, window, cx);
            },
        );
        workspace.register_action(
            |workspace, _: &git_actions::ViewUnstagedChanges, window, cx| {
                UnstagedDiff::deploy_at(workspace, None, window, cx);
            },
        );
        workspace.register_action(
            |workspace, _: &git_actions::ViewStagedChanges, window, cx| {
                StagedDiff::deploy_at(workspace, None, window, cx);
            },
        );
        workspace.register_action(|workspace, _: &Add, window, cx| {
            Self::deploy_at(workspace, None, window, cx);
        });
        workspace::register_serializable_item::<ProjectDiff>(cx);
    }

    fn deploy(
        workspace: &mut Workspace,
        _: &Diff,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let project = workspace.project().clone();
        if project.read(cx).git_store().read(cx).diff_base() == GitDiffBaseSetting::DefaultBranch {
            BranchDiff::deploy_branch_diff(workspace, window, cx);
            return;
        }
        Self::deploy_at(workspace, None, window, cx)
    }

    pub fn deploy_at(
        workspace: &mut Workspace,
        entry: Option<GitStatusEntry>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        telemetry::event!(
            "Git Diff Opened",
            source = if entry.is_some() {
                "Git Panel"
            } else {
                "Action"
            }
        );
        let intended_repo = workspace.project().read(cx).active_repository(cx);

        let existing = workspace.items_of_type::<Self>(cx).next();
        let project_diff = if let Some(existing) = existing {
            existing.update(cx, |project_diff, cx| {
                project_diff.move_to_beginning(window, cx);
            });

            workspace.activate_item(&existing, true, true, window, cx);
            existing
        } else {
            let workspace_handle = cx.entity();
            let project_diff =
                cx.new(|cx| Self::new(workspace.project().clone(), workspace_handle, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        };

        if let Some(intended) = &intended_repo {
            let needs_switch = project_diff
                .read(cx)
                .repo(cx)
                .map_or(true, |current| current.read(cx).id != intended.read(cx).id);
            if needs_switch {
                project_diff.update(cx, |project_diff, cx| {
                    project_diff.set_repo(Some(intended.clone()), cx);
                });
            }
        }

        if let Some(entry) = entry {
            project_diff.update(cx, |project_diff, cx| {
                project_diff.move_to_entry(entry, window, cx);
            })
        }
    }

    pub fn autoscroll(&self, cx: &mut Context<Self>) {
        self.diff.update(cx, |diff, cx| diff.autoscroll(cx));
    }

    fn new(
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let git_store = project.read(cx).git_store().clone();
        let branch_diff =
            cx.new(|cx| diff_buffer_list::DiffBufferList::new(DiffBase::Head, git_store, None, cx));
        Self::new_impl(branch_diff, project, workspace, window, cx)
    }

    fn new_impl(
        branch_diff: Entity<diff_buffer_list::DiffBufferList>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace_handle = workspace.downgrade();
        let diff = cx.new(|cx| {
            DiffMultibuffer::new(
                branch_diff,
                Capability::ReadWrite,
                "No uncommitted changes",
                move |editor, cx| {
                    editor.set_diff_hunk_renderer(Some(Arc::new(DefaultDiffHunkRenderer)), cx);
                    editor.rhs_editor().update(cx, |rhs_editor, _cx| {
                        rhs_editor.set_read_only(false);
                        rhs_editor.register_addon(GitPanelAddon {
                            workspace: workspace_handle,
                        });
                    });
                },
                project.clone(),
                workspace.clone(),
                window,
                cx,
            )
        });
        Self::from_diff(diff, project, workspace, cx)
    }

    fn from_diff(
        diff: Entity<DiffMultibuffer>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let diff_event_subscription = cx.subscribe(&diff, |_, _, event: &EditorEvent, cx| {
            if event == &(EditorEvent::SelectionsChanged { local: true }) {
                cx.emit(event.clone())
            }
        });
        let diff_observation = cx.observe(&diff, |_, _, cx| cx.notify());

        Self {
            project,
            workspace: workspace.downgrade(),
            diff,
            _diff_event_subscription: diff_event_subscription,
            _diff_observation: diff_observation,
        }
    }

    pub fn diff_base<'a>(&'a self, cx: &'a App) -> &'a DiffBase {
        self.diff.read(cx).diff_base(cx)
    }

    pub(crate) fn repo(&self, cx: &App) -> Option<Entity<Repository>> {
        self.diff.read(cx).repo(cx)
    }

    pub(crate) fn set_repo(&mut self, repo: Option<Entity<Repository>>, cx: &mut Context<Self>) {
        self.diff
            .update(cx, |diff, cx| diff.set_repo(repo.clone(), cx));
    }

    pub fn move_to_entry(
        &mut self,
        entry: GitStatusEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.diff
            .update(cx, |diff, cx| diff.move_to_entry(entry, window, cx));
    }

    fn move_to_beginning(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.diff
            .update(cx, |diff, cx| diff.move_to_beginning(window, cx));
    }

    pub fn calculate_changed_lines(&self, cx: &App) -> (u32, u32) {
        self.diff.read(cx).calculate_changed_lines(cx)
    }

    /// Returns the total count of review comments across all hunks/files.
    pub fn total_review_comment_count(&self, cx: &App) -> usize {
        self.diff.read(cx).total_review_comment_count()
    }

    /// Returns the splittable editor of the currently-shown diff view.
    pub fn editor(&self, cx: &App) -> Entity<SplittableEditor> {
        self.diff.read(cx).editor().clone()
    }

    /// Returns the multibuffer of the currently-shown diff view.
    pub fn multibuffer(&self, cx: &App) -> Entity<MultiBuffer> {
        self.diff.read(cx).multibuffer().clone()
    }

    fn button_states(&self, cx: &App) -> ButtonStates {
        let diff = self.diff.read(cx);
        let editor = diff.editor().read(cx).rhs_editor().clone();
        let editor = editor.read(cx);
        let snapshot = diff.multibuffer().read(cx).snapshot(cx);
        let prev_next = snapshot.diff_hunks().next().is_some();
        let (selection, ranges) = diff.selected_ranges(cx);
        let mut has_staged_hunks = false;
        let mut has_unstaged_hunks = false;
        for hunk in editor.diff_hunks_in_ranges(&ranges, &snapshot) {
            match hunk.status.secondary {
                DiffHunkSecondaryStatus::HasSecondaryHunk
                | DiffHunkSecondaryStatus::SecondaryHunkAdditionPending => {
                    has_unstaged_hunks = true;
                }
                DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk => {
                    has_staged_hunks = true;
                    has_unstaged_hunks = true;
                }
                DiffHunkSecondaryStatus::NoSecondaryHunk
                | DiffHunkSecondaryStatus::SecondaryHunkRemovalPending => {
                    has_staged_hunks = true;
                }
            }
        }
        let mut stage_all = false;
        let mut unstage_all = false;
        self.workspace
            .read_with(cx, |workspace, cx| {
                if let Some(git_panel) = workspace.panel::<GitPanel>(cx) {
                    let git_panel = git_panel.read(cx);
                    stage_all = git_panel.can_stage_all();
                    unstage_all = git_panel.can_unstage_all();
                }
            })
            .ok();

        ButtonStates {
            stage: has_unstaged_hunks,
            unstage: has_staged_hunks,
            prev_next,
            selection,
            stage_all,
            unstage_all,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn excerpt_paths(&self, cx: &App) -> Vec<std::sync::Arc<util::rel_path::RelPath>> {
        self.diff.read(cx).excerpt_paths(cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn excerpt_file_paths(&self, cx: &App) -> Vec<String> {
        self.diff.read(cx).excerpt_file_paths(cx)
    }
}

struct ButtonStates {
    stage: bool,
    unstage: bool,
    prev_next: bool,
    selection: bool,
    stage_all: bool,
    unstage_all: bool,
}

impl EventEmitter<EditorEvent> for ProjectDiff {}

impl Focusable for ProjectDiff {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.diff.read(cx).focus_handle(cx)
    }
}

impl Item for ProjectDiff {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitBranch).color(Color::Muted))
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.diff
            .update(cx, |diff, cx| diff.deactivated(window, cx));
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.diff
            .update(cx, |diff, cx| diff.navigate(data, window, cx))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(self.tab_content_text(0, cx))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "Uncommitted Changes".into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Project Diff Opened")
    }

    fn as_searchable(&self, _: &Entity<Self>, cx: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.diff.read(cx).editor().clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        self.diff.read(cx).for_each_project_item(cx, f)
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.diff.read(cx).active_project_path(cx)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.diff
            .update(cx, |diff, cx| diff.set_nav_history(nav_history, cx));
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<workspace::WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(None);
        };
        Task::ready(Some(cx.new(|cx| {
            ProjectDiff::new(self.project.clone(), workspace, window, cx)
        })))
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.diff.read(cx).is_dirty(cx)
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.diff.read(cx).has_conflict(cx)
    }

    fn can_save(&self, _: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.diff
            .update(cx, |diff, cx| diff.save(options, project, window, cx))
    }

    fn save_as(
        &mut self,
        _: Entity<Project>,
        _: ProjectPath,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) -> Task<Result<()>> {
        unreachable!()
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.diff
            .update(cx, |diff, cx| diff.reload(project, window, cx))
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(
                self.diff
                    .read(cx)
                    .editor()
                    .read(cx)
                    .rhs_editor()
                    .clone()
                    .into(),
            )
        } else if type_id == TypeId::of::<SplittableEditor>() {
            Some(self.diff.read(cx).editor().clone().into())
        } else if type_id == TypeId::of::<diff_buffer_list::DiffBufferList>() {
            Some(self.diff.read(cx).branch_diff().clone().into())
        } else {
            None
        }
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.diff.update(cx, |diff, cx| {
            diff.added_to_workspace(workspace, window, cx)
        });
    }
}

impl Render for ProjectDiff {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.diff.clone())
    }
}

impl SerializableItem for ProjectDiff {
    fn serialized_item_kind() -> &'static str {
        "ProjectDiff"
    }

    fn cleanup(
        _: workspace::WorkspaceId,
        _: Vec<workspace::ItemId>,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        _workspace_id: workspace::WorkspaceId,
        _item_id: workspace::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            cx.update(|window, cx| {
                let git_store = project.read(cx).git_store().clone();
                let branch_diff = cx.new(|cx| {
                    diff_buffer_list::DiffBufferList::new(DiffBase::Head, git_store, None, cx)
                });
                let workspace = workspace.upgrade().context("workspace gone")?;
                anyhow::Ok(
                    cx.new(|cx| ProjectDiff::new_impl(branch_diff, project, workspace, window, cx)),
                )
            })?
        })
    }

    fn serialize(
        &mut self,
        _: &mut Workspace,
        _: workspace::ItemId,
        _: bool,
        _: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        Some(Task::ready(Ok(())))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        false
    }
}

pub(crate) mod persistence {

    use anyhow::Context as _;
    use db::{
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use project::git_store::diff_buffer_list::DiffBase;
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct ProjectDiffDb(ThreadSafeConnection);

    impl Domain for ProjectDiffDb {
        const NAME: &str = stringify!(ProjectDiffDb);

        // Legacy databases stored branch diffs under the "ProjectDiff" item
        // kind, disambiguated by the `diff_base` column. Step 1 rewrites those
        // item kinds so that each diff view owns its serialized kind.
        const MIGRATIONS: &[&str] = &[
            sql!(
                CREATE TABLE project_diffs(
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,

                    diff_base TEXT,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
            ),
            r#"
                UPDATE items SET kind = 'BranchDiff'
                WHERE kind = 'ProjectDiff' AND EXISTS (
                    SELECT 1 FROM project_diffs
                    WHERE project_diffs.item_id = items.item_id
                    AND project_diffs.workspace_id = items.workspace_id
                    AND project_diffs.diff_base LIKE '{"Merge"%'
                );
            "#,
        ];
    }

    db::static_connection!(ProjectDiffDb, [WorkspaceDb]);

    impl ProjectDiffDb {
        pub async fn save_project_diff_base(
            &self,
            item_id: ItemId,
            workspace_id: WorkspaceId,
            diff_base: DiffBase,
        ) -> anyhow::Result<()> {
            self.write(move |connection| {
                let sql_stmt = sql!(
                    INSERT OR REPLACE INTO project_diffs(item_id, workspace_id, diff_base) VALUES (?, ?, ?)
                );
                let diff_base_str = serde_json::to_string(&diff_base)?;
                let mut query = connection.exec_bound::<(ItemId, WorkspaceId, String)>(sql_stmt)?;
                query((item_id, workspace_id, diff_base_str)).context(format!(
                    "exec_bound failed to execute or parse for: {}",
                    sql_stmt
                ))
            })
            .await
        }

        pub fn get_project_diff_base(
            &self,
            item_id: ItemId,
            workspace_id: WorkspaceId,
        ) -> anyhow::Result<DiffBase> {
            let sql_stmt =
                sql!(SELECT diff_base FROM project_diffs WHERE item_id =  ?AND workspace_id =  ?);
            let diff_base_str = self.select_row_bound::<(ItemId, WorkspaceId), String>(sql_stmt)?(
                (item_id, workspace_id),
            )
            .context(::std::format!(
                "Error in get_diff_base, select_row_bound failed to execute or parse for: {}",
                sql_stmt
            ))?;
            let Some(diff_base_str) = diff_base_str else {
                return Ok(DiffBase::Head);
            };
            serde_json::from_str(&diff_base_str).context("deserializing diff base")
        }
    }
}

pub struct ProjectDiffToolbar {
    project_diff: Option<WeakEntity<ProjectDiff>>,
    workspace: WeakEntity<Workspace>,
}

impl ProjectDiffToolbar {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        cx.observe_global::<SettingsStore>(|_, cx| cx.notify())
            .detach();
        Self {
            project_diff: None,
            workspace: workspace.weak_handle(),
        }
    }

    fn project_diff(&self, _: &App) -> Option<Entity<ProjectDiff>> {
        self.project_diff.as_ref()?.upgrade()
    }

    fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(project_diff) = self.project_diff(cx) {
            project_diff.focus_handle(cx).focus(window, cx);
        }
        let action = action.boxed_clone();
        cx.defer(move |cx| {
            cx.dispatch_action(action.as_ref());
        })
    }

    fn stage_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                if let Some(panel) = workspace.panel::<GitPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        panel.stage_all(&Default::default(), window, cx);
                    });
                }
            })
            .ok();
    }

    fn unstage_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                let Some(panel) = workspace.panel::<GitPanel>(cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.unstage_all(&Default::default(), window, cx);
                });
            })
            .ok();
    }
}

impl EventEmitter<ToolbarItemEvent> for ProjectDiffToolbar {}

impl ToolbarItemView for ProjectDiffToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.project_diff = active_pane_item
            .and_then(|item| item.act_as::<ProjectDiff>(cx))
            .map(|entity| entity.downgrade());
        if self.project_diff.is_some() {
            ToolbarItemLocation::PrimaryRight
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn pane_focus_update(
        &mut self,
        _pane_focused: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
}

impl Render for ProjectDiffToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(project_diff) = self.project_diff(cx) else {
            return div();
        };
        let focus_handle = project_diff.focus_handle(cx);
        let button_states = project_diff.read(cx).button_states(cx);
        let review_count = project_diff.read(cx).total_review_comment_count(cx);

        let diff = project_diff.read(cx);
        let (additions, deletions) = diff.calculate_changed_lines(cx);
        let is_multibuffer_empty = diff.multibuffer(cx).read(cx).is_empty();
        let whitespace_filtering_active = diff.diff.read(cx).is_whitespace_filtering_active(cx);

        let stage_all_button_width = rems(5.);

        h_flex()
            .my_neg_1()
            .py_1()
            .gap_1p5()
            .flex_wrap()
            .justify_between()
            .when(!is_multibuffer_empty, |this| {
                this.child(DiffStat::new(
                    "project-diff-stat",
                    additions as usize,
                    deletions as usize,
                ))
                .child(Divider::vertical().ml_1())
            })
            // n.b. the only reason these arrows are here is because we don't
            // support "undo" for staging so we need a way to go back.
            .child(
                h_group_sm()
                    .child(
                        IconButton::new("up", IconName::ArrowUp)
                            .icon_size(IconSize::Small)
                            .disabled(!button_states.prev_next)
                            .tooltip(Tooltip::for_action_title_in(
                                "Go to Previous Hunk",
                                &GoToPreviousHunk,
                                &focus_handle,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dispatch_action(&GoToPreviousHunk, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("down", IconName::ArrowDown)
                            .icon_size(IconSize::Small)
                            .disabled(!button_states.prev_next)
                            .tooltip(Tooltip::for_action_title_in(
                                "Go to Next Hunk",
                                &GoToHunk,
                                &focus_handle,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dispatch_action(&GoToHunk, window, cx)
                            })),
                    ),
            )
            .child(Divider::vertical())
            .child(
                h_group_sm()
                    .when(button_states.selection, |this| {
                        this.child(
                            Button::new("stage", "Toggle Staged")
                                .tooltip(Tooltip::for_action_title_in(
                                    "Toggle Staged",
                                    &ToggleStaged,
                                    &focus_handle,
                                ))
                                .disabled(!button_states.stage && !button_states.unstage)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dispatch_action(&ToggleStaged, window, cx)
                                })),
                        )
                    })
                    .when(!button_states.selection, |this| {
                        this.child(
                            Button::new("stage", "Stage")
                                .disabled(!button_states.stage)
                                .tooltip(Tooltip::for_action_title_in(
                                    "Stage and Go to Next Hunk",
                                    &StageAndNext,
                                    &focus_handle,
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dispatch_action(&StageAndNext, window, cx)
                                })),
                        )
                        .child(
                            Button::new("unstage", "Unstage")
                                .disabled(!button_states.unstage)
                                .tooltip(Tooltip::for_action_title_in(
                                    "Unstage and Go to Next Hunk",
                                    &UnstageAndNext,
                                    &focus_handle,
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dispatch_action(&UnstageAndNext, window, cx)
                                })),
                        )
                    }),
            )
            .child(Divider::vertical())
            .when(
                button_states.unstage_all && !button_states.stage_all,
                |this| {
                    let unstage_all_tooltip = if whitespace_filtering_active {
                        "Unstage All Changes (Including Filtered Whitespace)"
                    } else {
                        "Unstage All Changes"
                    };
                    this.child(
                        Button::new("unstage-all", "Unstage All")
                            .width(stage_all_button_width)
                            .tooltip(Tooltip::for_action_title_in(
                                unstage_all_tooltip,
                                &UnstageAll,
                                &focus_handle,
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.unstage_all(window, cx)),
                            ),
                    )
                },
            )
            .when(
                !button_states.unstage_all || button_states.stage_all,
                |this| {
                    let stage_all_tooltip = if whitespace_filtering_active {
                        "Stage All Changes (Including Filtered Whitespace)"
                    } else {
                        "Stage All Changes"
                    };
                    this.child(
                        Button::new("stage-all", "Stage All")
                            .width(stage_all_button_width)
                            .disabled(!button_states.stage_all)
                            .tooltip(Tooltip::for_action_title_in(
                                stage_all_tooltip,
                                &StageAll,
                                &focus_handle,
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.stage_all(window, cx)),
                            ),
                    )
                },
            )
            .child(Divider::vertical())
            .child(
                Button::new("commit", "Commit")
                    .tooltip(Tooltip::for_action_title_in(
                        "Commit",
                        &Commit,
                        &focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dispatch_action(&Commit, window, cx);
                    })),
            )
            .when(review_count > 0, |el| {
                el.child(Divider::vertical()).child(
                    render_send_review_to_agent_button(review_count, &focus_handle).on_click(
                        cx.listener(|this, _, window, cx| {
                            this.dispatch_action(&SendReviewToAgent, window, cx)
                        }),
                    ),
                )
            })
    }
}

pub(crate) fn render_send_review_to_agent_button(
    review_count: usize,
    focus_handle: &FocusHandle,
) -> Button {
    Button::new(
        "send-review",
        format!("Send Review to Agent ({})", review_count),
    )
    .start_icon(
        Icon::new(IconName::ZedAssistant)
            .size(IconSize::Small)
            .color(Color::Muted),
    )
    .tooltip(Tooltip::for_action_title_in(
        "Send all review comments to the Agent panel",
        &SendReviewToAgent,
        focus_handle,
    ))
}

#[cfg(test)]
mod tests {
    use buffer_diff::DiffHunkSecondaryStatus;
    use db::indoc;
    use editor::test::editor_test_context::{EditorTestContext, assert_state_with_diff};
    use gpui::{TestAppContext, VisualTestContext};
    use language::OffsetRangeExt as _;
    use multi_buffer::PathKey;
    use project::{FakeFs, git_store::MAX_CONCURRENT_OBJECT_READS};
    use serde_json::json;
    use settings::{DiffViewStyle, GitPanelGroupBy, GitPanelSortBy, SettingsStore};
    use std::path::Path;
    use unindent::Unindent as _;
    use util::{path, rel_path::rel_path};

    use workspace::MultiWorkspace;

    use super::*;

    #[ctor::ctor(unsafe)]
    fn init_logger() {
        zlog::init_test();
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Unified);
                });
            });
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    use zed_actions::git as git_actions;

    use crate::branch_diff::BranchDiff;
    use crate::project_diff::{self, ProjectDiff};

    #[test]
    fn test_legacy_branch_diff_rows_migrate_to_their_own_kind() {
        use db::sqlez::{
            connection::Connection,
            domain::{Domain as _, Migrator as _},
        };

        let connection = Connection::open_memory(Some(
            "test_legacy_branch_diff_rows_migrate_to_their_own_kind",
        ));
        connection.exec("PRAGMA foreign_keys = OFF").unwrap()().unwrap();
        workspace::WorkspaceDb::migrate(&connection).unwrap();
        connection
            .migrate(
                persistence::ProjectDiffDb::NAME,
                &persistence::ProjectDiffDb::MIGRATIONS[..1],
                &mut |_, _, _| false,
            )
            .unwrap();

        connection
            .exec(
                "INSERT INTO workspaces(workspace_id) VALUES (1);
                INSERT INTO panes(pane_id, workspace_id, active) VALUES (1, 1, 1);
                INSERT INTO items(item_id, workspace_id, pane_id, kind, position, active) VALUES
                    (1, 1, 1, 'ProjectDiff', 0, 1),
                    (2, 1, 1, 'ProjectDiff', 1, 0)",
            )
            .unwrap()()
        .unwrap();
        let head = serde_json::to_string(&DiffBase::Head).unwrap();
        let merge = serde_json::to_string(&DiffBase::Merge {
            base_ref: "main".into(),
        })
        .unwrap();
        connection
            .exec_bound::<(String, String)>(
                "INSERT INTO project_diffs(workspace_id, item_id, diff_base) VALUES (1, 1, ?), (1, 2, ?)",
            )
            .unwrap()((head, merge))
        .unwrap();

        persistence::ProjectDiffDb::migrate(&connection).unwrap();

        let kinds = connection
            .select::<(i64, String)>("SELECT item_id, kind FROM items ORDER BY item_id")
            .unwrap()()
        .unwrap();
        assert_eq!(
            kinds,
            [
                (1, "ProjectDiff".to_string()),
                (2, "BranchDiff".to_string())
            ]
        );
    }

    #[gpui::test]
    async fn test_diff_action_follows_diff_base_setting(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "committed.txt": "head\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("committed.txt", "head\n".into())],
        );
        fs.set_merge_base_content_for_repo(
            Path::new(path!("/project/.git")),
            &[("committed.txt", "base\n".into())],
        );

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.focus(&workspace);

        cx.update(|_window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().diff_base =
                        Some(GitDiffBaseSetting::DefaultBranch);
                });
            });
        });
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert_eq!(
                project.git_store().read(cx).diff_base(),
                GitDiffBaseSetting::DefaultBranch
            );
        });

        cx.update(|window, cx| {
            window.dispatch_action(ToggleDiffBase.boxed_clone(), cx);
        });
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert_eq!(
                project.git_store().read(cx).diff_base(),
                GitDiffBaseSetting::DefaultBranch
            );
        });

        cx.update(|window, cx| {
            window.dispatch_action(ToggleDiffBase.boxed_clone(), cx);
        });
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert_eq!(
                project.git_store().read(cx).diff_base(),
                GitDiffBaseSetting::Head
            );
        });

        cx.update(|window, cx| {
            window.dispatch_action(ToggleDiffBase.boxed_clone(), cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            window.dispatch_action(Diff.boxed_clone(), cx);
        });
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| {
            assert!(workspace.active_item_as::<BranchDiff>(cx).is_some());
            assert_eq!(workspace.items_of_type::<ProjectDiff>(cx).count(), 0);
        });

        cx.update(|window, cx| {
            window.dispatch_action(DiffHead.boxed_clone(), cx);
        });
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| {
            assert!(workspace.active_item_as::<ProjectDiff>(cx).is_some());
        });

        cx.update(|_window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().diff_base = Some(GitDiffBaseSetting::Head);
                });
            });
        });
        cx.run_until_parked();
        let repository_id = project.read_with(cx, |project, cx| {
            assert_eq!(
                project.git_store().read(cx).diff_base(),
                GitDiffBaseSetting::Head
            );
            project.active_repository(cx).unwrap().read(cx).id
        });

        cx.update(|window, cx| {
            window.dispatch_action(DeployBranchDiff.boxed_clone(), cx);
        });
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert!(
                project
                    .git_store()
                    .read(cx)
                    .display_diff_for_repo(repository_id)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn test_project_search_uses_focused_diff_selection(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            search::init(cx);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                    settings.editor.minimum_split_diff_width = Some(0.);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "bug.txt": "new text\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("bug.txt", "old text\n".into())],
        );
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.run_until_parked();
        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(git_actions::ViewUncommittedChanges.boxed_clone(), cx);
        });
        cx.run_until_parked();
        let project_diff = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<ProjectDiff>(cx)
                .expect("uncommitted changes should open a ProjectDiff")
        });

        for (style, select_left, selection, expected_query) in [
            (DiffViewStyle::Split, true, "«old textˇ»\n", "old text"),
            (DiffViewStyle::Split, false, "«new textˇ»\n", "new text"),
            (
                DiffViewStyle::Unified,
                false,
                "«old textˇ»\nnew text\n",
                "old text",
            ),
        ] {
            cx.update(|window, cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.editor.diff_view_style = Some(style);
                    });
                });
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&project_diff, true, true, window, cx);
                });
            });
            cx.run_until_parked();
            let editor = project_diff.read_with(cx, |diff, cx| {
                let editor = diff.editor(cx);
                let editor = editor.read(cx);
                if select_left {
                    editor
                        .lhs_editor()
                        .expect("split diff should have a left editor")
                        .clone()
                } else {
                    editor.rhs_editor().clone()
                }
            });
            let mut editor_cx = EditorTestContext::for_editor_in(editor, cx).await;
            editor_cx.set_selections_state(selection);
            editor_cx.cx.run_until_parked();
            editor_cx.dispatch_action(workspace::DeploySearch::default());
            workspace.read_with(&editor_cx.cx, |workspace, cx| {
                let search = workspace
                    .active_item_as::<search::ProjectSearchView>(cx)
                    .expect("DeploySearch should activate project search");
                assert_eq!(search.read(cx).search_query_text(cx), expected_query);
            });
        }
    }

    #[gpui::test]
    async fn test_update_on_uncommit(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "README.md": "# My cool project\n".to_owned()
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("README.md", "# My cool project\n".to_owned())],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let _editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path("README.md")), None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(project_diff::Diff.boxed_clone(), cx);
        });
        cx.run_until_parked();
        let item = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<ProjectDiff>(cx).unwrap()
        });
        cx.focus(&item);
        let editor = item.read_with(cx, |item, cx| item.editor(cx).read(cx).rhs_editor().clone());

        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[(
                "README.md",
                "# My cool project\nDetails to come.\n".to_owned(),
            )],
        );
        cx.run_until_parked();

        let mut cx = EditorTestContext::for_editor_in(editor, cx).await;

        cx.assert_excerpts_with_selections("[EXCERPT]\nˇ# My cool project\nDetails to come.\n");
    }

    #[gpui::test]
    async fn test_deploy_at_respects_active_repository_selection(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project_a"),
            json!({
                ".git": {},
                "a.txt": "CHANGED_A\n",
            }),
        )
        .await;
        fs.insert_tree(
            path!("/project_b"),
            json!({
                ".git": {},
                "b.txt": "CHANGED_B\n",
            }),
        )
        .await;

        fs.set_head_and_index_for_repo(
            Path::new(path!("/project_a/.git")),
            &[("a.txt", "original_a\n".to_string())],
        );
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project_b/.git")),
            &[("b.txt", "original_b\n".to_string())],
        );

        let project = Project::test(
            fs.clone(),
            [
                Path::new(path!("/project_a")),
                Path::new(path!("/project_b")),
            ],
            cx,
        )
        .await;

        let (worktree_a_id, worktree_b_id) = project.read_with(cx, |project, cx| {
            let mut worktrees: Vec<_> = project.worktrees(cx).collect();
            worktrees.sort_by_key(|w| w.read(cx).abs_path());
            (worktrees[0].read(cx).id(), worktrees[1].read(cx).id())
        });

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        // Select project A explicitly and open the diff.
        workspace.update(cx, |workspace, cx| {
            let git_store = workspace.project().read(cx).git_store().clone();
            git_store.update(cx, |git_store, cx| {
                git_store.set_active_repo_for_worktree(worktree_a_id, cx);
            });
        });
        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(project_diff::Diff.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let diff_item = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<ProjectDiff>(cx).unwrap()
        });
        let paths_a = diff_item.read_with(cx, |diff, cx| diff.excerpt_paths(cx));
        assert_eq!(paths_a.len(), 1);
        assert_eq!(*paths_a[0], *"a.txt");

        // Switch the explicit active repository to project B and re-run the diff action.
        workspace.update(cx, |workspace, cx| {
            let git_store = workspace.project().read(cx).git_store().clone();
            git_store.update(cx, |git_store, cx| {
                git_store.set_active_repo_for_worktree(worktree_b_id, cx);
            });
        });
        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(project_diff::Diff.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let same_diff_item = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<ProjectDiff>(cx).unwrap()
        });
        assert_eq!(diff_item.entity_id(), same_diff_item.entity_id());

        let paths_b = diff_item.read_with(cx, |diff, cx| diff.excerpt_paths(cx));
        assert_eq!(paths_b.len(), 1);
        assert_eq!(*paths_b[0], *"b.txt");

        let active_repository_path = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .map(|repository| repository.read(cx).work_directory_abs_path.clone())
        });

        assert_eq!(
            active_repository_path.as_deref(),
            Some(Path::new(path!("/project_b"))),
            "Project B should remain the active repository"
        );
    }

    #[gpui::test]
    async fn test_project_diff_actions_filter_mixed_staged_and_unstaged_hunks(
        cx: &mut TestAppContext,
    ) {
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

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "src": {
                    "main.rs": file_contents,
                }
            }),
        )
        .await;

        fs.set_head_for_repo(
            Path::new(path!("/project/.git")),
            &[("src/main.rs", committed_contents)],
            "deadbeef",
        );
        fs.set_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("src/main.rs", staged_contents)],
        );

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(project_diff::Diff.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let diff_item = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<ProjectDiff>(cx).unwrap()
        });
        let diff_editor =
            diff_item.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());
        assert_eq!(
            diff_editor.read_with(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                editor
                    .diff_hunks_in_ranges(&[editor::Anchor::Min..editor::Anchor::Max], &snapshot)
                    .map(|hunk| hunk.status.secondary)
                    .collect::<Vec<_>>()
            }),
            vec![
                DiffHunkSecondaryStatus::HasSecondaryHunk,
                DiffHunkSecondaryStatus::NoSecondaryHunk,
            ]
        );

        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(git_actions::ViewUnstagedChanges.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let unstaged_item = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<UnstagedDiff>(cx).unwrap()
        });
        assert_ne!(diff_item.entity_id(), unstaged_item.entity_id());
        let unstaged_editor = workspace.update(cx, |workspace, cx| {
            let active_item = workspace.active_item(cx).unwrap();
            assert_eq!(active_item.tab_content_text(0, cx), "Unstaged Changes");
            active_item
                .act_as::<DiffMultibuffer>(cx)
                .unwrap()
                .read(cx)
                .editor()
                .read(cx)
                .rhs_editor()
                .clone()
        });
        assert_eq!(
            unstaged_editor.read_with(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                editor
                    .diff_hunks_in_ranges(&[editor::Anchor::Min..editor::Anchor::Max], &snapshot)
                    .map(|hunk| hunk.status.secondary)
                    .collect::<Vec<_>>()
            }),
            vec![DiffHunkSecondaryStatus::NoSecondaryHunk]
        );

        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(git_actions::ViewUncommittedChanges.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let uncommitted_item = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<ProjectDiff>(cx).unwrap()
        });
        assert_eq!(diff_item.entity_id(), uncommitted_item.entity_id());
        assert_eq!(
            uncommitted_item.read_with(cx, |diff, cx| diff.tab_content_text(0, cx)),
            "Uncommitted Changes"
        );
        let uncommitted_editor = uncommitted_item
            .read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());
        assert_eq!(
            uncommitted_editor.read_with(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                editor
                    .diff_hunks_in_ranges(&[editor::Anchor::Min..editor::Anchor::Max], &snapshot)
                    .map(|hunk| hunk.status.secondary)
                    .collect::<Vec<_>>()
            }),
            vec![
                DiffHunkSecondaryStatus::HasSecondaryHunk,
                DiffHunkSecondaryStatus::NoSecondaryHunk,
            ]
        );

        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(git_actions::ViewStagedChanges.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let staged_editor = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<StagedDiff>(cx).unwrap();
            let active_item = workspace.active_item(cx).unwrap();
            assert_eq!(active_item.tab_content_text(0, cx), "Staged Changes");
            active_item
                .act_as::<DiffMultibuffer>(cx)
                .unwrap()
                .read(cx)
                .editor()
                .read(cx)
                .rhs_editor()
                .clone()
        });
        assert_eq!(
            staged_editor.read_with(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                editor
                    .diff_hunks_in_ranges(&[editor::Anchor::Min..editor::Anchor::Max], &snapshot)
                    .map(|hunk| hunk.status.secondary)
                    .collect::<Vec<_>>()
            }),
            vec![DiffHunkSecondaryStatus::NoSecondaryHunk]
        );
    }

    #[gpui::test(iterations = 10)]
    async fn test_excerpts_are_ordered_by_path(cx: &mut TestAppContext) {
        init_test(cx);

        const FILE_COUNT: usize = 20;

        let names = (0..FILE_COUNT)
            .map(|index| format!("f{index:02}.txt"))
            .collect::<Vec<_>>();

        let fs = FakeFs::new(cx.executor());
        let mut tree = serde_json::Map::new();
        tree.insert(".git".to_owned(), json!({}));
        for (index, name) in names.iter().enumerate() {
            tree.insert(name.clone(), json!(format!("new-{index:02}\n")));
        }
        fs.insert_tree(path!("/project"), serde_json::Value::Object(tree))
            .await;

        let head = names
            .iter()
            .enumerate()
            .map(|(index, name)| (name.as_str(), format!("old-{index:02}\n")))
            .collect::<Vec<_>>();
        fs.set_head_and_index_for_repo(Path::new(path!("/project/.git")), &head);

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(project_diff::Diff.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let item = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<ProjectDiff>(cx).unwrap()
        });
        let editor = item.read_with(cx, |item, cx| item.editor(cx).read(cx).rhs_editor().clone());
        let text = editor.update(cx, |editor, cx| {
            editor.buffer().read(cx).snapshot(cx).text()
        });

        // Unique per-file content, so appearance order is excerpt order.
        let actual = text
            .lines()
            .filter(|line| line.starts_with("new-"))
            .collect::<Vec<_>>();
        let expected = (0..FILE_COUNT)
            .map(|index| format!("new-{index:02}"))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    #[gpui::test]
    async fn test_merge_base_loading_is_incremental(cx: &mut TestAppContext) {
        init_test(cx);

        const FILE_COUNT: usize = MAX_CONCURRENT_OBJECT_READS + 4;

        let names = (0..FILE_COUNT)
            .map(|index| format!("f{index:02}.txt"))
            .collect::<Vec<_>>();

        let project_root = Path::new(path!("/project"));
        let dot_git = project_root.join(".git");

        let fs = FakeFs::new(cx.executor());
        let mut tree = serde_json::Map::new();
        tree.insert(".git".to_owned(), json!({}));
        for (index, name) in names.iter().enumerate() {
            tree.insert(name.clone(), json!(format!("new-{index:02}\n")));
        }
        fs.insert_tree(project_root, serde_json::Value::Object(tree))
            .await;

        let merge_base = names
            .iter()
            .enumerate()
            .map(|(index, name)| (name.as_str(), format!("old-{index:02}\n")))
            .collect::<Vec<_>>();
        let oids = fs.set_merge_base_content_for_repo(&dot_git, &merge_base);
        let gate = fs.install_blob_read_gate_for_repo(&dot_git);

        let project = Project::test(fs, [project_root], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let branch_diff = cx
            .update(|window, cx| {
                BranchDiff::new_with_default_branch(project.clone(), workspace, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        assert!(gate.waiting() > 0 && gate.waiting() < FILE_COUNT);

        let editor =
            branch_diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());
        let shown = |cx: &mut VisualTestContext| {
            editor
                .update(cx, |editor, cx| {
                    editor.buffer().read(cx).snapshot(cx).text()
                })
                .lines()
                .filter(|line| line.starts_with("new-"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };

        assert!(shown(cx).is_empty());

        assert!(gate.release(oids[0]));
        cx.run_until_parked();
        assert_eq!(shown(cx), vec!["new-00".to_owned()]);

        gate.open();
        cx.run_until_parked();
        let expected = (0..FILE_COUNT)
            .map(|index| format!("new-{index:02}"))
            .collect::<Vec<_>>();
        assert_eq!(shown(cx), expected);
    }

    #[gpui::test]
    async fn test_go_to_prev_hunk_multibuffer(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/a"),
            json!({
                ".git": {},
                "a.txt": "created\n",
                "b.txt": "really changed\n",
                "c.txt": "unchanged\n"
            }),
        )
        .await;

        fs.set_head_and_index_for_repo(
            Path::new(path!("/a/.git")),
            &[
                ("b.txt", "before\n".to_string()),
                ("c.txt", "unchanged\n".to_string()),
                ("d.txt", "deleted\n".to_string()),
            ],
        );

        let project = Project::test(fs, [Path::new(path!("/a"))], cx).await;
        let (created_entry_id, changed_entry_id) = project.read_with(cx, |project, cx| {
            let entry_id = |path| {
                let project_path = project
                    .find_project_path(path, cx)
                    .expect("diff path should resolve");
                project
                    .entry_for_path(&project_path, cx)
                    .expect("diff path should have a project entry")
                    .id
            };
            (entry_id(path!("/a/a.txt")), entry_id(path!("/a/b.txt")))
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.run_until_parked();

        cx.focus(&workspace);
        cx.update(|window, cx| {
            window.dispatch_action(project_diff::Diff.boxed_clone(), cx);
        });

        cx.run_until_parked();

        let item = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<ProjectDiff>(cx).unwrap()
        });
        cx.focus(&item);
        let editor = item.read_with(cx, |item, cx| item.editor(cx).read(cx).rhs_editor().clone());

        let mut cx = EditorTestContext::for_editor_in(editor, cx).await;

        cx.set_selections_state(indoc!(
            "
            before
            really changed

            deleted

            ˇcreated
        "
        ));
        assert_eq!(
            project.read_with(&cx.cx, |project, _| project.active_entry()),
            Some(created_entry_id)
        );

        cx.dispatch_action(editor::actions::GoToPreviousHunk);

        cx.assert_excerpts_with_selections(indoc!(
            "
            [EXCERPT]
            before
            really changed
            [EXCERPT]
            ˇ[FOLDED]
            [EXCERPT]
            created
        "
        ));
        assert_eq!(
            project.read_with(&cx.cx, |project, _| project.active_entry()),
            None
        );

        cx.dispatch_action(editor::actions::GoToPreviousHunk);

        cx.assert_excerpts_with_selections(indoc!(
            "
            [EXCERPT]
            ˇbefore
            really changed
            [EXCERPT]
            [FOLDED]
            [EXCERPT]
            created
        "
        ));
        assert_eq!(
            project.read_with(&cx.cx, |project, _| project.active_entry()),
            Some(changed_entry_id)
        );

        cx.cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                });
            });
        });
        cx.cx.run_until_parked();

        let lhs_editor = item.read_with(&cx.cx, |item, cx| {
            item.editor(cx)
                .read(cx)
                .lhs_editor()
                .cloned()
                .expect("split diff should have a left editor")
        });
        let mut lhs_cx = EditorTestContext::for_editor_in(lhs_editor, &mut cx.cx).await;
        lhs_cx.update_editor(|editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([multi_buffer::Anchor::Max..multi_buffer::Anchor::Max]);
            });
        });
        lhs_cx.update_editor(|editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([multi_buffer::Anchor::Min..multi_buffer::Anchor::Min]);
            });
        });
        assert_eq!(
            project.read_with(&lhs_cx.cx, |project, _| project.active_entry()),
            Some(changed_entry_id)
        );
    }

    #[gpui::test]
    async fn test_save_after_restore(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "foo.txt": "FOO\n",
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;

        fs.set_head_for_repo(
            path!("/project/.git").as_ref(),
            &[("foo.txt", "foo\n".into())],
            "deadbeef",
        );
        fs.set_index_for_repo(
            path!("/project/.git").as_ref(),
            &[("foo.txt", "foo\n".into())],
        );

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff = cx.new_window_entity(|window, cx| {
            ProjectDiff::new(project.clone(), workspace, window, cx)
        });
        cx.run_until_parked();

        let editor = diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());
        assert_state_with_diff(
            &editor,
            cx,
            &"
                - ˇfoo
                + FOO
            "
            .unindent(),
        );

        editor
            .update_in(cx, |editor, window, cx| {
                editor.git_restore(&Default::default(), window, cx);
                editor.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        assert_state_with_diff(&editor, cx, &"ˇ".unindent());

        let text = String::from_utf8(fs.read_file_sync("/project/foo.txt").unwrap()).unwrap();
        assert_eq!(text, "foo\n");
    }

    #[gpui::test]
    async fn test_scroll_to_beginning_with_deletion(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "bar": "BAR\n",
                "foo": "FOO\n",
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff = cx.new_window_entity(|window, cx| {
            ProjectDiff::new(project.clone(), workspace, window, cx)
        });
        cx.run_until_parked();

        fs.set_head_and_index_for_repo(
            path!("/project/.git").as_ref(),
            &[("bar", "bar\n".into()), ("foo", "foo\n".into())],
        );
        cx.run_until_parked();

        let editor = cx.update_window_entity(&diff, |diff, window, cx| {
            diff.diff.update(cx, |diff, cx| {
                diff.move_to_path(
                    PathKey::with_sort_prefix(2, rel_path("foo").into_arc()),
                    window,
                    cx,
                )
            });
            diff.editor(cx).read(cx).rhs_editor().clone()
        });
        assert_state_with_diff(
            &editor,
            cx,
            &"
                - bar
                + BAR

                - ˇfoo
                + FOO
            "
            .unindent(),
        );

        let editor = cx.update_window_entity(&diff, |diff, window, cx| {
            diff.diff.update(cx, |diff, cx| {
                diff.move_to_path(
                    PathKey::with_sort_prefix(2, rel_path("bar").into_arc()),
                    window,
                    cx,
                )
            });
            diff.editor(cx).read(cx).rhs_editor().clone()
        });
        assert_state_with_diff(
            &editor,
            cx,
            &"
                - ˇbar
                + BAR

                - foo
                + FOO
            "
            .unindent(),
        );
    }

    #[gpui::test]
    async fn test_hunks_after_restore_then_modify(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "foo": "modified\n",
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        fs.set_head_for_repo(
            path!("/project/.git").as_ref(),
            &[("foo", "original\n".into())],
            "deadbeef",
        );

        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/project/foo"), cx)
            })
            .await
            .unwrap();
        let buffer_editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer, Some(project.clone()), window, cx)
        });
        let diff = cx.new_window_entity(|window, cx| {
            ProjectDiff::new(project.clone(), workspace, window, cx)
        });
        cx.run_until_parked();

        let diff_editor =
            diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());

        assert_state_with_diff(
            &diff_editor,
            cx,
            &"
                - ˇoriginal
                + modified
            "
            .unindent(),
        );

        let prev_buffer_hunks =
            cx.update_window_entity(&buffer_editor, |buffer_editor, window, cx| {
                let snapshot = buffer_editor.snapshot(window, cx);
                let snapshot = &snapshot.buffer_snapshot();
                let prev_buffer_hunks = buffer_editor
                    .diff_hunks_in_ranges(&[editor::Anchor::Min..editor::Anchor::Max], snapshot)
                    .collect::<Vec<_>>();
                buffer_editor.git_restore(&Default::default(), window, cx);
                prev_buffer_hunks
            });
        assert_eq!(prev_buffer_hunks.len(), 1);
        cx.run_until_parked();

        let new_buffer_hunks =
            cx.update_window_entity(&buffer_editor, |buffer_editor, window, cx| {
                let snapshot = buffer_editor.snapshot(window, cx);
                let snapshot = &snapshot.buffer_snapshot();
                buffer_editor
                    .diff_hunks_in_ranges(&[editor::Anchor::Min..editor::Anchor::Max], snapshot)
                    .collect::<Vec<_>>()
            });
        assert_eq!(new_buffer_hunks.as_slice(), &[]);

        cx.update_window_entity(&buffer_editor, |buffer_editor, window, cx| {
            buffer_editor.set_text("different\n", window, cx);
            buffer_editor.save(
                SaveOptions {
                    format: false,
                    force_format: false,
                    autosave: false,
                },
                project.clone(),
                window,
                cx,
            )
        })
        .await
        .unwrap();

        cx.run_until_parked();

        cx.update_window_entity(&buffer_editor, |buffer_editor, window, cx| {
            buffer_editor.expand_all_diff_hunks(&Default::default(), window, cx);
        });

        assert_state_with_diff(
            &buffer_editor,
            cx,
            &"
                - original
                + different
                  ˇ"
            .unindent(),
        );

        assert_state_with_diff(
            &diff_editor,
            cx,
            &"
                - ˇoriginal
                + different
            "
            .unindent(),
        );
    }

    #[gpui::test]
    async fn test_new_hunk_in_modified_file(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "foo.txt": "
                    one
                    two
                    three
                    four
                    five
                    six
                    seven
                    eight
                    nine
                    ten
                    ELEVEN
                    twelve
                ".unindent()
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff = cx.new_window_entity(|window, cx| {
            ProjectDiff::new(project.clone(), workspace, window, cx)
        });
        cx.run_until_parked();

        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[(
                "foo.txt",
                "
                    one
                    two
                    three
                    four
                    five
                    six
                    seven
                    eight
                    nine
                    ten
                    eleven
                    twelve
                "
                .unindent(),
            )],
        );
        cx.run_until_parked();

        let editor = diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());

        assert_state_with_diff(
            &editor,
            cx,
            &"
                  ˇnine
                  ten
                - eleven
                + ELEVEN
                  twelve
            "
            .unindent(),
        );

        // The project diff updates its excerpts when a new hunk appears in a buffer that already has a diff.
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/project/foo.txt"), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.edit_via_marked_text(
                &"
                    one
                    «TWO»
                    three
                    four
                    five
                    six
                    seven
                    eight
                    nine
                    ten
                    ELEVEN
                    twelve
                "
                .unindent(),
                None,
                cx,
            );
        });
        project
            .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
            .await
            .unwrap();
        cx.run_until_parked();

        assert_state_with_diff(
            &editor,
            cx,
            &"
                  one
                - two
                + TWO
                  three
                  four
                  five
                  ˇnine
                  ten
                - eleven
                + ELEVEN
                  twelve
            "
            .unindent(),
        );
    }

    #[gpui::test]
    async fn test_sort_by_name_tie_breaks_on_path(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let git_panel = settings.git_panel.get_or_insert_default();
                    git_panel.sort_by = Some(GitPanelSortBy::Name);
                    git_panel.group_by = Some(GitPanelGroupBy::None);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "lib": { "foo.rs": "LIB FOO\n" },
                "src": { "foo.rs": "SRC FOO\n" },
                "m.rs": "M\n",
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff = cx.new_window_entity(|window, cx| {
            ProjectDiff::new(project.clone(), workspace, window, cx)
        });
        cx.run_until_parked();

        fs.set_head_and_index_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("lib/foo.rs", "lib foo\n".into()),
                ("src/foo.rs", "src foo\n".into()),
                ("m.rs", "m\n".into()),
            ],
        );
        cx.run_until_parked();

        // Sorted by file name, the two `foo.rs` files come before `m.rs`, and the
        // tie between them is broken by the full path (`lib/` before `src/`).
        // A plain path sort would instead order them `lib/foo.rs`, `m.rs`,
        // `src/foo.rs`.
        let paths = diff.read_with(cx, |diff, cx| diff.excerpt_file_paths(cx));
        assert_eq!(paths, vec!["lib/foo.rs", "src/foo.rs", "m.rs"]);
    }

    #[gpui::test]
    async fn test_tree_view_orders_directories_before_files(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let git_panel = settings.git_panel.get_or_insert_default();
                    git_panel.tree_view = Some(true);
                    git_panel.group_by = Some(GitPanelGroupBy::None);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "src": {
                    "a.rs": "A\n",
                    "m.rs": "M\n",
                    "sub": { "b.rs": "B\n" },
                },
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff = cx.new_window_entity(|window, cx| {
            ProjectDiff::new(project.clone(), workspace, window, cx)
        });
        cx.run_until_parked();

        fs.set_head_and_index_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("src/a.rs", "a\n".into()),
                ("src/m.rs", "m\n".into()),
                ("src/sub/b.rs", "b\n".into()),
            ],
        );
        cx.run_until_parked();

        // In tree view the `src/sub/` directory sorts before the files directly
        // in `src/`. A plain path sort would interleave them as `src/a.rs`,
        // `src/m.rs`, `src/sub/b.rs`.
        let paths = diff.read_with(cx, |diff, cx| diff.excerpt_file_paths(cx));
        assert_eq!(paths, vec!["src/sub/b.rs", "src/a.rs", "src/m.rs"]);
    }

    #[gpui::test]
    async fn test_excerpts_splitting_after_restoring_the_middle_excerpt(cx: &mut TestAppContext) {
        init_test(cx);

        let git_contents = indoc! {r#"
            #[rustfmt::skip]
            fn main() {
                let x = 0.0; // this line will be removed
                // 1
                // 2
                // 3
                let y = 0.0; // this line will be removed
                // 1
                // 2
                // 3
                let arr = [
                    0.0, // this line will be removed
                    0.0, // this line will be removed
                    0.0, // this line will be removed
                    0.0, // this line will be removed
                ];
            }
        "#};
        let buffer_contents = indoc! {"
            #[rustfmt::skip]
            fn main() {
                // 1
                // 2
                // 3
                // 1
                // 2
                // 3
                let arr = [
                ];
            }
        "};

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/a"),
            json!({
                ".git": {},
                "main.rs": buffer_contents,
            }),
        )
        .await;

        fs.set_head_and_index_for_repo(
            Path::new(path!("/a/.git")),
            &[("main.rs", git_contents.to_owned())],
        );

        let project = Project::test(fs, [Path::new(path!("/a"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.run_until_parked();

        let diff = cx.new_window_entity(|window, cx| {
            ProjectDiff::new(project.clone(), workspace, window, cx)
        });
        cx.run_until_parked();
        let editor = diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());

        let mut cx = EditorTestContext::for_editor_in(editor, cx).await;

        cx.assert_excerpts_with_selections(&format!("[EXCERPT]\nˇ{git_contents}"));

        cx.dispatch_action(editor::actions::GoToHunk);
        cx.dispatch_action(editor::actions::GoToHunk);
        cx.dispatch_action(git::Restore);
        cx.dispatch_action(editor::actions::MoveToBeginning);

        cx.assert_excerpts_with_selections(&format!("[EXCERPT]\nˇ{git_contents}"));
    }

    #[gpui::test]
    async fn test_project_diff_acts_on_the_edit_in_a_reindented_block_and_shows_empty_state(
        cx: &mut TestAppContext,
    ) {
        use language::{OffsetRangeExt as _, Point};
        use project::Fs as _;

        init_test(cx);

        // A re-indented block with one edited line: Stage, Unstage (settled & optimistic), and
        // Restore on the narrowed row 2..3
        let reindented_head = indoc! {"
            fn process() {
                let a = 1;
                let b = 2;
                let c = 3;
            }
        "};
        let reindented_worktree = indoc! {"
            fn process() {
                    let a = 1;
                    let b = 20;
                    let c = 3;
            }
        "};

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "process.rs": reindented_worktree,
                "whitespace_only.rs": "  fn only_space() {}  \n",
            }),
        )
        .await;
        fs.set_head_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("process.rs", reindented_head.into()),
                ("whitespace_only.rs", "fn only_space() {}\n".into()),
                ("deleted_empty.rs", "".into()),
            ],
            "deadbeef",
        );
        fs.set_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("process.rs", reindented_head.into()),
                ("whitespace_only.rs", "fn only_space() {}\n".into()),
                ("deleted_empty.rs", "".into()),
            ],
        );
        let repo = fs
            .open_repo(Path::new(path!("/project/.git")), Some("git".as_ref()))
            .unwrap();

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();

        // In default `None` mode, all 3 files appear and process.rs shows rows 1..4.
        project_diff.read_with(cx, |diff, cx| {
            let paths = diff
                .diff
                .read(cx)
                .excerpt_paths(cx)
                .into_iter()
                .map(|path| path.as_unix_str().to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                paths,
                vec![
                    "deleted_empty.rs".to_string(),
                    "process.rs".to_string(),
                    "whitespace_only.rs".to_string()
                ]
            );
            assert!(!diff.diff.read(cx).has_hidden_whitespace_changes(cx));
        });

        // Switch to `TrimWhitespace`: whitespace_only.rs disappears, the deleted empty file deleted_empty.rs stays visible,
        // and process.rs narrows to row 2..3.
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(language::language_settings::WhitespaceDiffMode::TrimWhitespace);
                });
            });
        });
        cx.run_until_parked();

        project_diff.read_with(cx, |diff, cx| {
            let paths = diff
                .diff
                .read(cx)
                .excerpt_paths(cx)
                .into_iter()
                .map(|path| path.as_unix_str().to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                paths,
                vec!["deleted_empty.rs".to_string(), "process.rs".to_string()]
            );
            let multibuffer_snapshot = diff.multibuffer(cx).read(cx).snapshot(cx);
            let process_hunks: Vec<_> = multibuffer_snapshot.diff_hunks().collect();
            assert_eq!(process_hunks.len(), 1);
            let buffer = diff
                .editor(cx)
                .read(cx)
                .rhs_editor()
                .read(cx)
                .buffer()
                .read(cx)
                .all_buffers()
                .into_iter()
                .find(|b| {
                    b.read(cx)
                        .file()
                        .is_some_and(|f| f.path().as_unix_str() == "process.rs")
                })
                .unwrap();
            let point_range = process_hunks[0]
                .buffer_range
                .to_point(&buffer.read(cx).snapshot());
            assert_eq!(point_range, Point::new(2, 0)..Point::new(3, 0));
        });

        // 1. Stage hunk on process.rs row 2..3.
        let editor =
            project_diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());
        let process_row = editor.read_with(cx, |editor, cx| {
            let multibuffer = editor.buffer().read(cx).snapshot(cx);
            multibuffer
                .diff_hunks()
                .next()
                .expect("process.rs hunk should be visible")
                .row_range
                .start
                .0
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(process_row, 0)..Point::new(process_row, 0)]);
            });
        });
        cx.focus(&editor);
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();

        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            "fn process() {\n    let a = 1;\n        let b = 20;\n    let c = 3;\n}\n".as_bytes()
        );
        assert_eq!(
            String::from_utf8(fs.read_file_sync("/project/process.rs").unwrap()).unwrap(),
            reindented_worktree
        );

        // 2a. Unstage and settle, then test Stage -> Unstage before Stage index write settles.
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            reindented_head.as_bytes()
        );

        let process_staged =
            "fn process() {\n    let a = 1;\n        let b = 20;\n    let c = 3;\n}\n";
        fs.pause_events();
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| {
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .diff_hunks()
                    .next()
                    .unwrap()
                    .status
                    .secondary
            }),
            buffer_diff::DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
        );
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            process_staged.as_bytes()
        );

        // Immediately dispatch Unstage before Stage's index write settles.
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| {
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .diff_hunks()
                    .next()
                    .unwrap()
                    .status
                    .secondary
            }),
            buffer_diff::DiffHunkSecondaryStatus::SecondaryHunkAdditionPending
        );
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            reindented_head.as_bytes()
        );
        fs.unpause_events_and_flush();
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            reindented_head.as_bytes()
        );

        // 2b. Stage and settle, then test Unstage -> re-Stage before Unstage settles.
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            process_staged.as_bytes()
        );

        fs.pause_events();
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| {
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .diff_hunks()
                    .next()
                    .unwrap()
                    .status
                    .secondary
            }),
            buffer_diff::DiffHunkSecondaryStatus::SecondaryHunkAdditionPending
        );
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            reindented_head.as_bytes()
        );

        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| {
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .diff_hunks()
                    .next()
                    .unwrap()
                    .status
                    .secondary
            }),
            buffer_diff::DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
        );
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            process_staged.as_bytes()
        );
        fs.unpause_events_and_flush();
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            process_staged.as_bytes()
        );

        // Restore row 2..3 from staged state: Index reverts row 2..3 to HEAD and Worktree keeps re-indented a & c!
        cx.update(|window, cx| {
            window.dispatch_action(git::Restore.boxed_clone(), cx);
        });
        cx.run_until_parked();
        editor
            .update_in(cx, |editor, window, cx| {
                editor.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            reindented_head.as_bytes()
        );
        assert_eq!(
            String::from_utf8(fs.read_file_sync("/project/process.rs").unwrap()).unwrap(),
            "fn process() {\n        let a = 1;\n    let b = 2;\n        let c = 3;\n}\n"
        );

        // Remove process.rs & deleted_empty.rs changes so ONLY whitespace_only.rs remains:
        // DiffMultibuffer reports `has_hidden_whitespace_changes(cx) == true` and `Show All Changes`
        // (`set_whitespace_diff_mode(None)`) brings `whitespace_only.rs` back!
        fs.save(
            Path::new(path!("/project/process.rs")),
            &reindented_head.into(),
            language::LineEnding::Unix,
        )
        .await
        .unwrap();
        fs.set_head_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("process.rs", reindented_head.into()),
                ("whitespace_only.rs", "fn only_space() {}\n".into()),
            ],
            "deadbeef",
        );
        fs.set_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("process.rs", reindented_head.into()),
                ("whitespace_only.rs", "fn only_space() {}\n".into()),
            ],
        );
        cx.run_until_parked();

        project_diff.read_with(cx, |diff, cx| {
            assert!(diff.multibuffer(cx).read(cx).is_empty());
            assert!(diff.diff.read(cx).has_hidden_whitespace_changes(cx));
        });

        let splittable_editor =
            project_diff.read_with(cx, |diff, cx| diff.diff.read(cx).editor().clone());
        splittable_editor.update(cx, |editor, cx| {
            editor.set_whitespace_diff_mode(
                language::language_settings::WhitespaceDiffMode::None,
                cx,
            );
        });
        cx.run_until_parked();

        project_diff.read_with(cx, |diff, cx| {
            assert!(!diff.multibuffer(cx).read(cx).is_empty());
            let paths = diff
                .diff
                .read(cx)
                .excerpt_paths(cx)
                .into_iter()
                .map(|path| path.as_unix_str().to_string())
                .collect::<Vec<_>>();
            assert_eq!(paths, vec!["whitespace_only.rs".to_string()]);
        });
    }

    /// A project setting that filters whitespace must not keep a diff view empty
    /// after the user picks "Show All Changes" in that view.
    #[gpui::test]
    async fn test_whitespace_controls_override_project_settings(cx: &mut TestAppContext) {
        use language::language_settings::WhitespaceDiffMode;

        init_test(cx);

        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                ".zed": { "settings.json": settings_json },
                "whitespace_only.rs": "  fn only_space() {}  \n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("whitespace_only.rs", "fn only_space() {}\n".into()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();

        project_diff.read_with(cx, |diff, cx| {
            assert!(diff.multibuffer(cx).read(cx).is_empty());
            assert!(diff.diff.read(cx).has_hidden_whitespace_changes(cx));
        });

        let splittable_editor =
            project_diff.read_with(cx, |diff, cx| diff.diff.read(cx).editor().clone());
        splittable_editor.update(cx, |editor, cx| {
            editor.set_whitespace_diff_mode(WhitespaceDiffMode::None, cx);
        });
        cx.run_until_parked();

        project_diff.read_with(cx, |diff, cx| {
            assert!(
                !diff.multibuffer(cx).read(cx).is_empty(),
                "Show All Whitespace must win over the project's ignore_whitespace setting"
            );
            assert!(!diff.diff.read(cx).has_hidden_whitespace_changes(cx));
        });

        splittable_editor.update(cx, |editor, cx| {
            editor.set_whitespace_diff_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
        });
        cx.run_until_parked();
        project_diff.read_with(cx, |diff, cx| {
            assert!(diff.multibuffer(cx).read(cx).is_empty());
            assert!(diff.diff.read(cx).has_hidden_whitespace_changes(cx));
        });
    }

    /// A Project Diff whose remaining changes are all hidden by their file's own whitespace setting
    /// takes its mode from the files it still holds: Cycle moves on from the remaining file's mode,
    /// not from the user default or a mix with a file that left the diff, even while that file's
    /// diff stays open elsewhere, as an editor showing the file keeps it open.
    #[gpui::test]
    async fn test_hidden_whitespace_mode_follows_the_files_left_in_the_diff(
        cx: &mut TestAppContext,
    ) {
        use language::language_settings::WhitespaceDiffMode;

        init_test(cx);

        let trim_settings = r#"{"whitespace_diff_mode": "trim_whitespace"}"#;
        let ignore_settings = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "trim": {
                    ".zed": { "settings.json": trim_settings },
                    "a.rs": "    fn a() {}\n",
                },
                "ignore": {
                    ".zed": { "settings.json": ignore_settings },
                    "b.rs": "    fn b() {}\n",
                },
            }),
        )
        .await;
        let committed = |a_text: &str| {
            [
                ("trim/.zed/settings.json", trim_settings.to_string()),
                ("ignore/.zed/settings.json", ignore_settings.to_string()),
                ("trim/a.rs", a_text.to_string()),
                ("ignore/b.rs", "fn b() {}\n".to_string()),
            ]
        };
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &committed("fn a() {}\n"),
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();
        project_diff.read_with(cx, |diff, cx| {
            assert!(diff.multibuffer(cx).read(cx).is_empty());
            assert!(diff.diff.read(cx).has_hidden_whitespace_changes(cx));
        });
        let a_buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/project/trim/a.rs"), cx)
            })
            .await
            .unwrap();
        let a_diff = project
            .update(cx, |project, cx| {
                project.open_uncommitted_diff(a_buffer.clone(), cx)
            })
            .await
            .unwrap();

        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &committed("    fn a() {}\n"),
        );
        cx.run_until_parked();
        project_diff.read_with(cx, |diff, cx| {
            assert!(diff.multibuffer(cx).read(cx).is_empty());
            assert!(
                diff.diff.read(cx).has_hidden_whitespace_changes(cx),
                "the change in ignore/b.rs is still hidden"
            );
        });

        cx.focus(&project_diff);
        cx.dispatch_action(editor::CycleWhitespaceDiffMode);
        cx.run_until_parked();
        let splittable_editor =
            project_diff.read_with(cx, |diff, cx| diff.diff.read(cx).editor().clone());
        assert_eq!(
            splittable_editor.read_with(cx, |editor, _| editor.whitespace_diff_filter()),
            buffer_diff::WhitespaceDiffFilter::Override(
                WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines
            ),
            "Cycle moves on from the Ignore of the one file left"
        );
        drop((a_buffer, a_diff));
    }

    /// With every change hidden as whitespace, the diff shows an empty-state message in place of
    /// its editor. A keyboard user must still find the whitespace actions in the command palette,
    /// and reach Show All Changes with Tab and press it with Enter, which leaves focus in the
    /// editor that now shows the changes.
    #[gpui::test]
    async fn test_hidden_whitespace_empty_view_is_keyboard_operable(cx: &mut TestAppContext) {
        assert_hidden_whitespace_empty_view_is_keyboard_operable(DiffViewStyle::Unified, cx).await;
    }

    /// Split is the default diff view style, and in it either side may hold
    /// focus when the view empties or fills again.
    #[gpui::test]
    async fn test_hidden_whitespace_empty_view_is_keyboard_operable_in_split_view(
        cx: &mut TestAppContext,
    ) {
        assert_hidden_whitespace_empty_view_is_keyboard_operable(DiffViewStyle::Split, cx).await;
    }

    /// Show All Changes shows every change in its own view and saves no whitespace mode, so the
    /// settings other diff views follow stay as they were.
    #[gpui::test]
    async fn test_show_all_changes_saves_no_whitespace_mode(cx: &mut TestAppContext) {
        use gpui::{KeyUpEvent, Keystroke};

        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
            cx.bind_keys([gpui::KeyBinding::new("tab", menu::SelectNext, None)]);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(language::language_settings::WhitespaceDiffMode::IgnoreWhitespace);
                });
            });
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "whitespace_only.rs": "  fn only_space() {}  \n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("whitespace_only.rs", "fn only_space() {}\n".into())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();
        cx.focus(&project_diff);
        settle_frames(cx);
        let is_empty = |cx: &mut VisualTestContext| {
            project_diff.read_with(cx, |diff, cx| diff.multibuffer(cx).read(cx).is_empty())
        };
        assert!(is_empty(cx));

        cx.simulate_keystrokes("tab");
        cx.simulate_keystrokes("enter");
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        cx.run_until_parked();
        settle_frames(cx);
        assert!(!is_empty(cx), "Show All Changes shows the change");

        let files_with_whitespace_mode = fs
            .files_with_contents(Path::new(path!("/")))
            .into_iter()
            .filter(|(_, content)| {
                String::from_utf8_lossy(content).contains("whitespace_diff_mode")
            })
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        assert_eq!(
            files_with_whitespace_mode,
            Vec::<std::path::PathBuf>::new(),
            "Show All Changes saved a whitespace mode"
        );
    }

    /// A file with unsaved edits whose changes the whitespace mode hides must
    /// stay in the diff, so Save still writes it and closing still asks, also
    /// after a Git refresh rebuilds the diff's files.
    #[gpui::test]
    async fn test_hidden_dirty_file_stays_in_save_and_close(cx: &mut TestAppContext) {
        use language::Point;
        use workspace::SaveIntent;

        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "one.txt": " one\n",
                "two.txt": "two\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("one.txt", "one\n".into()), ("two.txt", "two\n".into())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();
        let editor = project_diff.read_with(cx, |diff, cx| {
            diff.diff.read(cx).editor().read(cx).rhs_editor().clone()
        });
        assert_state_with_diff(
            &editor,
            cx,
            &"
                - ˇone
                +  one
            "
            .unindent(),
        );

        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(1, 0)..Point::new(1, 0)])
            });
            editor.handle_input(" ", window, cx);
        });
        cx.run_until_parked();
        cx.focus(&project_diff);
        cx.dispatch_action(editor::WhitespaceDiffModeIgnore);
        cx.run_until_parked();
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("one.txt", "one\n".into()), ("two.txt", "TWO\n".into())],
        );
        cx.run_until_parked();

        assert!(
            project_diff.read_with(cx, |diff, cx| diff.is_dirty(cx)),
            "the diff lost the file with unsaved edits"
        );
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let item_id = project_diff.entity_id();
        let close = pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item_id, SaveIntent::Close, window, cx)
        });
        cx.run_until_parked();
        assert!(
            cx.has_pending_prompt(),
            "closing the diff did not ask about unsaved edits"
        );
        cx.simulate_prompt_answer("Cancel");
        close.await.unwrap();

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            String::from_utf8(fs.read_file_sync(path!("/project/one.txt")).unwrap()).unwrap(),
            "  one\n",
            "Save did not write the unsaved edit"
        );
    }

    async fn assert_hidden_whitespace_empty_view_is_keyboard_operable(
        style: DiffViewStyle,
        cx: &mut TestAppContext,
    ) {
        use editor::{WhitespaceDiffModeIgnore, WhitespaceDiffModeNone};
        use gpui::{KeyUpEvent, Keystroke};

        init_test(cx);

        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
            cx.bind_keys([gpui::KeyBinding::new("tab", menu::SelectNext, None)]);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(style);
                });
            });
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                ".zed": { "settings.json": settings_json },
                "whitespace_only.rs": "  fn only_space() {}  \n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("whitespace_only.rs", "fn only_space() {}\n".into()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();
        cx.focus(&project_diff);
        settle_frames(cx);

        let (diff_multibuffer, splittable_editor) =
            project_diff.read_with(cx, |diff, cx| (diff.diff.clone(), diff.editor(cx)));
        let is_empty = |cx: &mut VisualTestContext| {
            project_diff.read_with(cx, |diff, cx| diff.multibuffer(cx).read(cx).is_empty())
        };
        assert!(is_empty(cx));
        assert_empty_state_has_keyboard(&diff_multibuffer, cx);

        cx.simulate_keystrokes("tab");
        let root_focused = cx.update(|window, cx| {
            diff_multibuffer
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        });
        assert!(!root_focused, "Tab moves focus to Show All Changes");
        cx.simulate_keystrokes("enter");
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        cx.run_until_parked();
        settle_frames(cx);
        assert!(!is_empty(cx), "Enter on Show All Changes shows the changes");
        assert_editor_has_keyboard(&splittable_editor, cx);

        cx.dispatch_action(WhitespaceDiffModeIgnore);
        cx.run_until_parked();
        settle_frames(cx);
        assert!(is_empty(cx));
        assert_empty_state_has_keyboard(&diff_multibuffer, cx);
        cx.dispatch_action(WhitespaceDiffModeNone);
        cx.run_until_parked();
        settle_frames(cx);
        assert!(
            !is_empty(cx),
            "the palette action works from the empty view"
        );
        assert_editor_has_keyboard(&splittable_editor, cx);

        if style == DiffViewStyle::Split {
            let lhs_focus_handle = splittable_editor.read_with(cx, |editor, cx| {
                editor
                    .lhs_editor()
                    .expect("a wide window shows the split view")
                    .focus_handle(cx)
            });
            cx.update(|window, cx| window.focus(&lhs_focus_handle, cx));
            settle_frames(cx);
            assert_editor_has_keyboard(&splittable_editor, cx);
            assert!(
                cx.update(|window, _| lhs_focus_handle.is_focused(window)),
                "the old text side holds focus"
            );

            cx.dispatch_action(WhitespaceDiffModeIgnore);
            cx.run_until_parked();
            settle_frames(cx);
            assert!(is_empty(cx));
            assert_empty_state_has_keyboard(&diff_multibuffer, cx);
            cx.dispatch_action(WhitespaceDiffModeNone);
            cx.run_until_parked();
            settle_frames(cx);
            assert!(!is_empty(cx));
            assert_editor_has_keyboard(&splittable_editor, cx);
        }
    }

    /// Picking Show All Whitespace in the whitespace menu, opened from the command palette while
    /// the split view's changes are all hidden, leaves focus in the editor that now shows them.
    #[gpui::test]
    async fn test_whitespace_menu_pick_from_hidden_whitespace_empty_view_focuses_editor(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            let key_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(key_bindings);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                });
            });
        });

        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                ".zed": { "settings.json": settings_json },
                "whitespace_only.rs": "  fn only_space() {}  \n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("whitespace_only.rs", "fn only_space() {}\n".into()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            let search_bar = cx.new(|cx| search::BufferSearchBar::new(None, window, cx));
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar().update(cx, |toolbar, cx| {
                    toolbar.add_item(search_bar, window, cx);
                });
            });
            project_diff
        });
        cx.run_until_parked();
        cx.focus(&project_diff);
        settle_frames(cx);

        let (diff_multibuffer, splittable_editor) =
            project_diff.read_with(cx, |diff, cx| (diff.diff.clone(), diff.editor(cx)));
        let is_empty = |cx: &mut VisualTestContext| {
            project_diff.read_with(cx, |diff, cx| diff.multibuffer(cx).read(cx).is_empty())
        };
        assert!(is_empty(cx));
        assert_empty_state_has_keyboard(&diff_multibuffer, cx);

        // The steps of a keyboard journey that lost focus in a running app:
        // a pick that keeps every change hidden, a dismissal, then Show All.
        let open_menu = |cx: &mut VisualTestContext| {
            cx.dispatch_action(editor::ToggleWhitespaceDiffModeMenu);
            cx.run_until_parked();
            settle_frames(cx);
            let root_focused = cx.update(|window, cx| {
                diff_multibuffer
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            });
            assert!(!root_focused, "the open menu takes focus");
        };
        open_menu(cx);
        cx.simulate_keystrokes("end enter");
        cx.run_until_parked();
        settle_frames(cx);
        assert!(
            is_empty(cx),
            "the last entry, Ignore Whitespace & Empty Lines, keeps the change hidden"
        );
        assert_empty_state_has_keyboard(&diff_multibuffer, cx);
        open_menu(cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        settle_frames(cx);
        assert_empty_state_has_keyboard(&diff_multibuffer, cx);
        open_menu(cx);
        // Home rather than an arrow key: with assistive technology on, as in
        // test windows, the menu opens on the checked entry instead of none.
        cx.simulate_keystrokes("home enter");
        cx.run_until_parked();
        settle_frames(cx);
        assert!(
            !is_empty(cx),
            "the first entry, Show All Whitespace, shows the change"
        );
        assert_editor_has_keyboard(&splittable_editor, cx);
    }

    /// In split view the multibuffers of both sides set the whitespace mode on a file's shared
    /// diff, so one switch of mode can notify the view twice. It must lay out each side of the diff
    /// again only for the new mode and for the excerpts it changes, not once more for each
    /// notification. On a large file those repeats freeze the window for over a minute.
    #[gpui::test]
    async fn test_whitespace_mode_switch_lays_out_each_side_without_repeats(
        cx: &mut TestAppContext,
    ) {
        use editor::{WhitespaceDiffModeIgnore, WhitespaceDiffModeNone};

        init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                });
            });
        });

        let head = (1..=40)
            .map(|line| format!("fn line_{line}() {{}}\n"))
            .collect::<String>();
        let worktree = head
            .replace("fn line_5() {}", "fn line_5()  {}")
            .replace("fn line_30() {}", "fn line_30() { work() }");
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "lines.rs": worktree,
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("lines.rs", head.clone())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();

        let splittable_editor = project_diff.read_with(cx, |diff, cx| diff.editor(cx));
        let layouts = |cx: &mut VisualTestContext| {
            splittable_editor.read_with(cx, |editor, cx| {
                let lhs = editor
                    .lhs_editor()
                    .expect("a wide window shows the split view");
                [editor.rhs_editor(), lhs]
                    .map(|side| side.read(cx).buffer().read(cx).snapshot(cx).edit_count())
            })
        };
        let hunk_count = |cx: &mut VisualTestContext| {
            project_diff.read_with(cx, |diff, cx| {
                diff.multibuffer(cx)
                    .read(cx)
                    .snapshot(cx)
                    .diff_hunks()
                    .count()
            })
        };
        assert_eq!(hunk_count(cx), 2);

        for (action, expected_hunks) in [
            (Box::new(WhitespaceDiffModeIgnore) as Box<dyn Action>, 1),
            (Box::new(WhitespaceDiffModeNone), 2),
        ] {
            let before = layouts(cx);
            cx.update(|window, cx| window.dispatch_action(action.boxed_clone(), cx));
            cx.run_until_parked();
            let after = layouts(cx);
            assert_eq!(hunk_count(cx), expected_hunks, "{} applies", action.name());
            for (side, (before, after)) in ["right", "left"]
                .into_iter()
                .zip(before.into_iter().zip(after))
            {
                assert!(
                    after - before <= 2,
                    "{} laid out the {side} side {} times: once for the new mode and \
                     once for the excerpts it adds or removes is the most it needs",
                    action.name(),
                    after - before,
                );
            }
        }
    }

    // Regression: a space typed right below a deletion moved its line up beside the first deleted row,
    // and Enter on a blank row left the filler row for an added line below the blank rows. Both stayed
    // once the new diff had arrived. The view shows only the parts of the file around these changes.
    #[gpui::test]
    async fn test_new_diff_lines_up_rows_after_typing(cx: &mut TestAppContext) {
        use editor::test::editor_content_with_blocks;
        use language::language_settings::WhitespaceDiffMode;

        init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines);
                });
            });
        });

        let lines = |rows: std::ops::RangeInclusive<u32>| {
            rows.map(|row| format!("line_{row}();\n"))
                .collect::<String>()
        };
        let (start, middle, end) = (lines(1..=4), lines(5..=12), lines(13..=16));
        let head = format!("{start}old_1();\nold_2();\n{middle}\n\n\n{end}");
        let worktree = format!("{start}{middle}new();\n\n  \n{end}");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "calls.rs": worktree }),
        )
        .await;
        fs.set_head_and_index_for_repo(Path::new(path!("/project/.git")), &[("calls.rs", head)]);
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = cx.new_window_entity(|window, cx| {
            ProjectDiff::new(project.clone(), workspace, window, cx)
        });
        cx.run_until_parked();

        let (right, left) = project_diff.read_with(cx, |diff, cx| {
            let editor = diff.editor(cx).read(cx);
            let left = editor
                .lhs_editor()
                .expect("a wide window shows the split view");
            (editor.rhs_editor().clone(), left.clone())
        });
        let show_both_sides = |cx: &mut VisualTestContext| {
            [&right, &left].map(|side| editor_content_with_blocks(side, cx))
        };
        show_both_sides(cx);
        right.update(cx, |editor, cx| {
            let text = editor.buffer().read(cx).snapshot(cx).text();
            let edits = [("line_5();", " "), ("  \n", "\n")].map(|(row, typed)| {
                let row = text.find(row).expect("the view shows the row");
                let row = multi_buffer::MultiBufferOffset(row);
                (row..row, typed)
            });
            editor.edit(edits, cx);
        });
        // On screen the typed text is laid out before its diff arrives.
        show_both_sides(cx);
        cx.run_until_parked();

        assert_eq!(
            show_both_sides(cx),
            [
                "
                § calls.rs
                § -----
                line_3();
                line_4();
                § spacer
                § spacer
                 line_5();
                line_6();
                line_7();
                § -----
                line_11();
                line_12();
                new();


                \x20\x20
                line_13();
                line_14();
                line_15();"
                    .unindent(),
                "
                § <no file>
                § -----
                line_3();
                line_4();
                old_1();
                old_2();
                line_5();
                line_6();
                line_7();
                § -----
                line_11();
                line_12();
                § spacer



                line_13();
                line_14();
                line_15();"
                    .unindent(),
            ],
        );
    }

    /// Picking a file in the Git panel while the whitespace mode hides it must not move the view to
    /// that file later, when a mode switch shows it again: a mode switch keeps the reader on the
    /// file and lines they were reading, also while the diffs still compute the new mode.
    #[gpui::test]
    async fn test_whitespace_mode_switch_keeps_the_readers_place(cx: &mut TestAppContext) {
        use editor::{
            SelectionEffects, WhitespaceDiffModeIgnore, WhitespaceDiffModeIgnoreEmptyLines,
            WhitespaceDiffModeNone, WhitespaceDiffModeTrim, scroll::Autoscroll,
        };
        use git::status::StageStatus;

        init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                });
            });
        });

        let messages_head = indoc! {"
            ja: こんにちは世界
            zh: 你好，世界
            ar: مرحبا بالعالم
            fr: Café crème à côté
            de: Grüße aus Köln
        "};
        let messages = indoc! {"
            ja: こんにちは 世界
            zh: 你好，世界!
            ar:   مرحبا   بالعالم
            fr: Café  crème  à  côté
            de: Grüße aus Berlin
        "};
        // The respaced line 3 is far enough from the other changes to have an excerpt of its own,
        // which the two modes that ignore whitespace hide.
        let modes_head = (1..=70)
            .map(|line| format!("fn area_{line}() -> u32 {{ area({line}, 2) }}\n"))
            .collect::<String>();
        let modes = (1..=70)
            .map(|line| match line {
                3 | 37 => format!("fn area_{line}() -> u32 {{ area({line},  2) }}\n"),
                39 => format!("    fn area_{line}() -> u32 {{ area({line}, 2) }}\n"),
                43 => format!("fn area_{line}() -> u32 {{ area({line}, 2) }}\n\n"),
                20..=60 if line % 4 == 0 => {
                    format!("fn area_{line}() -> u32 {{ area({line}, 3) }}\n")
                }
                _ => format!("fn area_{line}() -> u32 {{ area({line}, 2) }}\n"),
            })
            .collect::<String>();
        let whitespace_only_head = indoc! {"
            fn limits() -> (u32, u32) {
                let low = 1;
                let high = 10;
                (low, high)
            }
        "};
        let whitespace_only =
            "fn limits() -> (u32, u32) {\n\tlet low = 1; \n\tlet high = 10; \n\t(low, high)\n}\n";
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "i18n": { "messages.txt": messages },
                "lib": { "spacing.rs": whitespace_only },
                "src": { "modes.rs": modes, "whitespace_only.rs": whitespace_only },
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("i18n/messages.txt", messages_head.into()),
                ("lib/spacing.rs", whitespace_only_head.into()),
                ("src/modes.rs", modes_head),
                ("src/whitespace_only.rs", whitespace_only_head.into()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        cx.simulate_resize(gpui::size(px(1280.), px(500.)));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();
        let rhs_editor =
            project_diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());

        let pick_in_git_panel = |path: &str, cx: &mut VisualTestContext| {
            project_diff.update_in(cx, |diff, window, cx| {
                let repo_path = git::repository::RepoPath::new(path).expect("a relative path");
                let status = diff
                    .repo(cx)
                    .and_then(|repo| repo.read(cx).status_for_path(&repo_path))
                    .expect("the file has a status")
                    .status;
                let entry = GitStatusEntry {
                    repo_path,
                    status,
                    staging: StageStatus::Unstaged,
                    diff_stat: None,
                };
                diff.move_to_entry(entry, window, cx)
            });
            cx.run_until_parked();
        };
        let switch_mode = |action: &dyn Action, cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.dispatch_action(action.boxed_clone(), cx));
            cx.run_until_parked();
        };
        let shown_paths = |cx: &mut VisualTestContext| {
            project_diff.read_with(cx, |diff, cx| diff.diff.read(cx).excerpt_file_paths(cx))
        };
        let place = |cx: &mut VisualTestContext| {
            rhs_editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                let locate = |point: language::Point| {
                    snapshot.buffer_snapshot().point_to_buffer_point(point).map(
                        |(buffer, point)| {
                            let path = buffer
                                .file()
                                .map(|file| file.path().as_unix_str().to_string());
                            (path, point.row)
                        },
                    )
                };
                let cursor = editor
                    .selections
                    .newest::<language::Point>(&snapshot.display_snapshot)
                    .head();
                let top_row = snapshot.scroll_position().y as u32;
                let top = editor::DisplayPoint::new(editor::display_map::DisplayRow(top_row), 0)
                    .to_point(&snapshot.display_snapshot);
                (locate(cursor), locate(top))
            })
        };

        switch_mode(&WhitespaceDiffModeIgnore, cx);
        assert!(
            !shown_paths(cx)
                .iter()
                .any(|path| path.ends_with("whitespace_only.rs")),
            "Ignore Whitespace hides the whitespace-only file"
        );

        pick_in_git_panel("src/whitespace_only.rs", cx);
        project_diff.update_in(cx, |diff, window, cx| diff.move_to_beginning(window, cx));
        cx.run_until_parked();
        let at_the_top = place(cx);
        assert_eq!(
            at_the_top,
            (
                Some((Some("i18n/messages.txt".to_string()), 0)),
                Some((Some("i18n/messages.txt".to_string()), 0))
            )
        );

        switch_mode(&WhitespaceDiffModeNone, cx);
        assert!(
            shown_paths(cx)
                .iter()
                .any(|path| path.ends_with("whitespace_only.rs")),
            "Show All Whitespace shows the whitespace-only file again"
        );
        assert_eq!(
            place(cx),
            at_the_top,
            "Show All Whitespace keeps the reader at the top of i18n/messages.txt"
        );

        rhs_editor.update_in(cx, |editor, window, cx| {
            let text = editor.buffer().read(cx).snapshot(cx).text();
            let row = text
                .lines()
                .position(|line| line.contains("fn area_41()"))
                .expect("the diff shows line 41 of src/modes.rs");
            let point = language::Point::new(row as u32, 0);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| selections.select_ranges([point..point]),
            );
        });
        cx.run_until_parked();
        let in_modes = place(cx);
        let (cursor, top) = &in_modes;
        assert_eq!(*cursor, Some((Some("src/modes.rs".to_string()), 40)));
        assert!(
            top.as_ref().is_some_and(|(path, row)| {
                path.as_deref() == Some("src/modes.rs") && (20..40).contains(row)
            }),
            "the view is scrolled into src/modes.rs, not {top:?}"
        );

        let spacing_is_shown = |cx: &mut VisualTestContext| {
            shown_paths(cx)
                .iter()
                .any(|path| path.ends_with("spacing.rs"))
        };
        for (action, shows_spacing) in [
            (&WhitespaceDiffModeTrim as &dyn Action, false),
            (&WhitespaceDiffModeIgnore, false),
            (&WhitespaceDiffModeIgnoreEmptyLines, false),
            (&WhitespaceDiffModeTrim, false),
            (&WhitespaceDiffModeNone, true),
        ] {
            let name = action.name();
            let was_shown = spacing_is_shown(cx);
            cx.update(|window, cx| window.dispatch_action(action.boxed_clone(), cx));
            assert!(
                was_shown || shows_spacing || !spacing_is_shown(cx),
                "{name} shows a hidden file above the reader until its diff is computed"
            );
            assert_eq!(place(cx), in_modes, "{name} moves the reader at first");

            cx.run_until_parked();
            assert_eq!(spacing_is_shown(cx), shows_spacing, "{name} applies");
            assert_eq!(place(cx), in_modes, "{name} moves the reader");
        }
    }

    /// Focus listeners, popover menus and the recovery of focus from an element that stopped
    /// rendering each act on a later frame, as they do in a running app.
    fn settle_frames(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
    }

    fn available_action_names(cx: &mut VisualTestContext) -> Vec<&'static str> {
        cx.update(|window, cx| {
            window
                .available_actions(cx)
                .iter()
                .map(|action| action.name())
                .collect()
        })
    }

    #[track_caller]
    fn assert_empty_state_has_keyboard(
        diff_multibuffer: &Entity<DiffMultibuffer>,
        cx: &mut VisualTestContext,
    ) {
        let root_focused = cx.update(|window, cx| {
            diff_multibuffer
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        });
        assert!(root_focused, "the empty view holds focus");
        let available = available_action_names(cx);
        for action in [
            "editor::WhitespaceDiffModeNone",
            "editor::WhitespaceDiffModeTrim",
            "editor::WhitespaceDiffModeIgnore",
            "editor::WhitespaceDiffModeIgnoreEmptyLines",
            "editor::CycleWhitespaceDiffMode",
            "editor::ToggleWhitespaceDiffModeMenu",
        ] {
            assert!(
                available.contains(&action),
                "{action} must stay in the command palette while changes are hidden"
            );
        }
    }

    #[track_caller]
    fn assert_editor_has_keyboard(
        splittable_editor: &Entity<SplittableEditor>,
        cx: &mut VisualTestContext,
    ) {
        let editor_focused = cx.update(|window, cx| {
            splittable_editor
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        });
        assert!(
            editor_focused,
            "focus lands in the editor showing the changes"
        );
        assert!(
            available_action_names(cx).contains(&"editor::MoveDown"),
            "keys reach the editor"
        );
    }

    #[gpui::test]
    async fn test_project_diff_acts_on_changes_beside_hidden_wraps(cx: &mut TestAppContext) {
        use language::Point;
        use project::Fs as _;

        init_test(cx);

        let wrap_edit_head = indoc! {"
            fn run() {
                let x = foo(a, b);
                let y = 10;
            }
        "};
        let wrap_edit_worktree = indoc! {"
            fn run() {
                let x = foo(
                    a,
                    b
                );
                let y = 20;
            }
        "};
        let wrap_insertion_head = "f(a, b);\nend();\n";
        let wrap_insertion_worktree = "f(\n  a, b\n);\ncheck();\nend();\n";

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a_wrap_edit.rs": wrap_edit_worktree,
                "b_wrap_insertion.rs": wrap_insertion_worktree,
                "z_created_empty.rs": "",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("a_wrap_edit.rs", wrap_edit_head.into()),
                ("b_wrap_insertion.rs", wrap_insertion_head.into()),
            ],
        );
        let repo = fs
            .open_repo(Path::new(path!("/project/.git")), Some("git".as_ref()))
            .unwrap();

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode = Some(
                        language::language_settings::WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
                    );
                });
            });
        });

        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();

        // Empty created file stays visible under IgnoreWhitespaceAndEmptyLines.
        project_diff.read_with(cx, |diff, cx| {
            let paths = diff
                .diff
                .read(cx)
                .excerpt_paths(cx)
                .into_iter()
                .map(|path| path.as_unix_str().to_string())
                .collect::<Vec<_>>();
            assert!(paths.contains(&"z_created_empty.rs".to_string()));
        });

        let editor =
            project_diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());
        let hunk_rows = editor.read_with(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            snapshot
                .diff_hunks()
                .map(|h| h.row_range.start.0)
                .collect::<Vec<_>>()
        });
        assert_eq!(hunk_rows.len(), 3);

        // Select the line edited beside the hidden wrap (row 5..6) and Stage -> preserves unwrapped row 1..2 in Index.
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections
                    .select_ranges([Point::new(hunk_rows[0], 0)..Point::new(hunk_rows[0], 0)]);
            });
        });
        cx.focus(&editor);
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "a_wrap_edit.rs"
            )))
            .await
            .unwrap(),
            "fn run() {\n    let x = foo(a, b);\n    let y = 20;\n}\n".as_bytes()
        );

        // Standalone Unstage Hunk reverts Index to `let y = 10;` while leaving wrapped Worktree at `let y = 20;`.
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "a_wrap_edit.rs"
            )))
            .await
            .unwrap(),
            wrap_edit_head.as_bytes()
        );
        assert_eq!(
            String::from_utf8(fs.read_file_sync("/project/a_wrap_edit.rs").unwrap()).unwrap(),
            wrap_edit_worktree
        );

        // Re-stage then Restore that edited line -> Index reverts to HEAD and Worktree keeps wrapped call.
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.dispatch_action(git::Restore.boxed_clone(), cx);
        });
        cx.run_until_parked();
        editor
            .update_in(cx, |editor, window, cx| {
                editor.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "a_wrap_edit.rs"
            )))
            .await
            .unwrap(),
            wrap_edit_head.as_bytes()
        );
        assert_eq!(
            String::from_utf8(fs.read_file_sync("/project/a_wrap_edit.rs").unwrap()).unwrap(),
            "fn run() {\n    let x = foo(\n        a,\n        b\n    );\n    let y = 10;\n}\n"
        );

        // Select the line inserted beside the hidden wrap ("check();") and Stage -> preserves unwrapped call in Index.
        let inserted_row = editor.read_with(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            snapshot
                .diff_hunks()
                .find(|hunk| {
                    snapshot
                        .buffer_for_id(hunk.buffer_id)
                        .and_then(|buffer| buffer.file())
                        .is_some_and(|file| file.path().as_unix_str() == "b_wrap_insertion.rs")
                })
                .unwrap()
                .row_range
                .start
                .0
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections
                    .select_ranges([Point::new(inserted_row, 0)..Point::new(inserted_row, 0)]);
            });
        });
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "b_wrap_insertion.rs"
            )))
            .await
            .unwrap(),
            "f(a, b);\ncheck();\nend();\n".as_bytes()
        );
    }

    #[gpui::test]
    async fn test_whitespace_diff_split_lhs_git_actions_and_project_settings(
        cx: &mut TestAppContext,
    ) {
        use language::Point;
        use project::Fs as _;

        init_test(cx);

        let head = indoc! {"
            fn process() {
                let a = 1;
                let b = 2;
                let c = 3;
            }
        "};
        let worktree = indoc! {"
            fn process() {
                    let a = 1;
                    let b = 20;
                    let c = 3;
            }
        "};

        let settings_json = r#"{"whitespace_diff_mode": "trim_whitespace"}"#;
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                ".zed": {
                    "settings.json": settings_json,
                },
                "process.rs": worktree,
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("process.rs", head.into()),
            ],
        );
        let repo = fs
            .open_repo(Path::new(path!("/project/.git")), Some("git".as_ref()))
            .unwrap();

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                });
            });
        });

        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();

        // Per-project `.zed/settings.json` narrows `process.rs` to row 2..3 even when global mode is `None`.
        let lhs_editor = project_diff.read_with(cx, |diff, cx| {
            assert!(diff.diff.read(cx).is_whitespace_filtering_active(cx));
            let multibuffer = diff.multibuffer(cx).read(cx).snapshot(cx);
            let hunks: Vec<_> = multibuffer.diff_hunks().collect();
            assert_eq!(hunks.len(), 1);
            let buffer = diff
                .editor(cx)
                .read(cx)
                .rhs_editor()
                .read(cx)
                .buffer()
                .read(cx)
                .all_buffers()
                .into_iter()
                .find(|b| {
                    b.read(cx)
                        .file()
                        .is_some_and(|f| f.path().as_unix_str() == "process.rs")
                })
                .unwrap();
            assert_eq!(
                hunks[0].buffer_range.to_point(&buffer.read(cx).snapshot()),
                Point::new(2, 0)..Point::new(3, 0)
            );
            diff.editor(cx)
                .read(cx)
                .lhs_editor()
                .cloned()
                .expect("split diff should have an LHS editor")
        });

        let lhs_hunk_row = lhs_editor.read_with(cx, |editor, cx| {
            editor
                .buffer()
                .read(cx)
                .snapshot(cx)
                .diff_hunks()
                .next()
                .expect("LHS should expose the narrowed hunk")
                .row_range
                .start
                .0
        });
        lhs_editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections
                    .select_ranges([Point::new(lhs_hunk_row, 0)..Point::new(lhs_hunk_row, 0)]);
            });
        });
        cx.focus(&lhs_editor);

        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            "fn process() {\n    let a = 1;\n        let b = 20;\n    let c = 3;\n}\n".as_bytes()
        );

        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "process.rs"
            )))
            .await
            .unwrap(),
            head.as_bytes()
        );

        cx.update(|window, cx| {
            window.dispatch_action(git::Restore.boxed_clone(), cx);
        });
        cx.run_until_parked();
        let rhs_editor =
            project_diff.read_with(cx, |diff, cx| diff.editor(cx).read(cx).rhs_editor().clone());
        rhs_editor
            .update_in(cx, |editor, window, cx| {
                editor.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            String::from_utf8(fs.read_file_sync("/project/process.rs").unwrap()).unwrap(),
            "fn process() {\n        let a = 1;\n    let b = 2;\n        let c = 3;\n}\n"
        );
    }

    #[gpui::test]
    async fn test_split_lhs_pure_insertion_restore_and_readonly_guard(cx: &mut TestAppContext) {
        use language::Point;
        use project::Fs as _;

        init_test(cx);

        let head = "f(a, b);\nend();\nmodify_me();\n";
        let worktree = "check();\nf(\n  a, b\n);\nend();\nmodified();\n";
        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace_and_empty_lines"}"#;

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                ".zed": {
                    "settings.json": settings_json,
                },
                "wrapped.rs": worktree,
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("wrapped.rs", head.into()),
            ],
        );
        let repo = fs
            .open_repo(Path::new(path!("/project/.git")), Some("git".as_ref()))
            .unwrap();

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                });
            });
        });

        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();

        let (lhs_editor, rhs_editor) = project_diff.read_with(cx, |diff, cx| {
            let splittable = diff.editor(cx).read(cx);
            (
                splittable
                    .lhs_editor()
                    .cloned()
                    .expect("split diff should have an LHS editor"),
                splittable.rhs_editor().clone(),
            )
        });

        // Hunk 0 is a pure insertion at LHS row 0 (`check();\n`). `git::Restore` on LHS restores it.
        lhs_editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(0, 0)..Point::new(0, 0)]);
            });
        });
        cx.focus(&lhs_editor);
        cx.update(|window, cx| {
            window.dispatch_action(git::Restore.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            rhs_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "f(\n  a, b\n);\nend();\nmodified();\n"
        );

        // Re-insert `check();\n` via RHS, then place cursor on unchanged row 1 (`end();`) on LHS
        // and dispatch `git::RestoreFile`: both the pure insertion at row 0 and Hunk 1 must restore.
        rhs_editor.update_in(cx, |editor, _window, cx| {
            editor.edit([(Point::new(0, 0)..Point::new(0, 0), "check();\n")], cx);
        });
        rhs_editor
            .update_in(cx, |editor, window, cx| {
                editor.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        lhs_editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(1, 0)..Point::new(1, 0)]);
            });
        });
        cx.focus(&lhs_editor);
        cx.update(|window, cx| {
            window.dispatch_action(git::RestoreFile::default().boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            rhs_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "f(\n  a, b\n);\nend();\nmodify_me();\n"
        );

        // Re-insert both changes, then run `git::RestoreAndNext` on LHS at row 0:
        // it must remove `check();\n` and move cursor to the second hunk (`modify_me();`).
        let wrapped_buffer = rhs_editor.read_with(cx, |editor, cx| {
            editor
                .buffer()
                .read(cx)
                .all_buffers()
                .into_iter()
                .find(|buffer| {
                    buffer
                        .read(cx)
                        .file()
                        .is_some_and(|file| file.path().as_unix_str() == "wrapped.rs")
                })
                .unwrap()
        });
        wrapped_buffer.update(cx, |buffer, cx| {
            buffer.set_text(worktree, cx);
        });
        rhs_editor
            .update_in(cx, |editor, window, cx| {
                editor.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        lhs_editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(0, 0)..Point::new(0, 0)]);
            });
        });
        cx.focus(&lhs_editor);
        cx.update(|window, cx| {
            window.dispatch_action(git::RestoreAndNext.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            rhs_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "f(\n  a, b\n);\nend();\nmodified();\n"
        );
        let cursor_after_restore_and_next = lhs_editor.update(cx, |editor, cx| {
            editor
                .selections
                .newest::<Point>(&editor.display_snapshot(cx))
                .head()
        });
        assert!(cursor_after_restore_and_next.row > 0);

        // Open read-only `StagedDiff` in Split mode after staging `modified();`.
        rhs_editor
            .update_in(cx, |editor, window, cx| {
                editor.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let stage_row = rhs_editor.read_with(cx, |editor, cx| {
            editor
                .buffer()
                .read(cx)
                .snapshot(cx)
                .diff_hunks()
                .next()
                .unwrap()
                .row_range
                .start
                .0
        });
        rhs_editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(stage_row, 0)..Point::new(stage_row, 0)]);
            });
        });
        cx.focus(&rhs_editor);
        cx.update(|window, cx| {
            window.dispatch_action(ToggleStaged.boxed_clone(), cx);
        });
        cx.run_until_parked();

        // Also modify the first line in staged index so `StagedDiff` has a second hunk to guard against cursor jump.
        fs.set_index_for_repo(
            Path::new(path!("/project/.git")),
            &[(
                "wrapped.rs",
                "check_staged();\nf(a, b);\nend();\nmodified();\n".into(),
            )],
        );
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            StagedDiff::deploy_at(workspace, None, window, cx);
        });
        cx.run_until_parked();

        let staged_lhs = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .expect("StagedDiff should be active")
                .act_as::<DiffMultibuffer>(cx)
                .expect("StagedDiff should expose DiffMultibuffer")
                .read(cx)
                .editor()
                .read(cx)
                .lhs_editor()
                .cloned()
                .expect("StagedDiff in Split mode should have an LHS editor")
        });

        let expected_index = repo
            .load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "wrapped.rs",
            )))
            .await
            .unwrap();
        staged_lhs.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(0, 0)..Point::new(0, 0)]);
            });
        });
        let cursor_before_readonly_restore = staged_lhs.update(cx, |editor, cx| {
            editor
                .selections
                .newest::<Point>(&editor.display_snapshot(cx))
                .head()
        });
        cx.focus(&staged_lhs);
        cx.update(|window, cx| {
            window.dispatch_action(git::Restore.boxed_clone(), cx);
            window.dispatch_action(git::RestoreAndNext.boxed_clone(), cx);
        });
        cx.run_until_parked();

        // Read-only Split Diff LHS must neither mutate index/worktree nor advance cursor on RestoreAndNext.
        assert_eq!(
            repo.load_index_text(git::repository::RepoPath::from_rel_path(rel_path(
                "wrapped.rs"
            )))
            .await
            .unwrap(),
            expected_index
        );
        assert_eq!(
            staged_lhs.update(cx, |editor, cx| {
                editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx))
                    .head()
            }),
            cursor_before_readonly_restore
        );
    }

    /// Restore from a view that just picked Hide Whitespace, before the diff has computed that
    /// mode, would act on raw hunks that include whitespace the view hides. It must restore
    /// nothing, keep the cursor and tell the user to try again; once the mode lands it restores
    /// only the visible change and moves on.
    #[gpui::test]
    async fn test_restore_refused_until_whitespace_mode_lands(cx: &mut TestAppContext) {
        use buffer_diff::WhitespaceModePending;
        use language::{Point, language_settings::WhitespaceDiffMode};
        use workspace::notifications::NotificationId;

        init_test(cx);

        let head = "a();\nb();\nc();\nd();\ne();\n";
        let worktree = "  a();\nB();\nc();\nD();\ne();\n";
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "calls.rs": worktree,
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("calls.rs", head.into())],
        );

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let project_diff = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project_diff =
                cx.new(|cx| ProjectDiff::new(project.clone(), workspace_entity, window, cx));
            workspace.add_item_to_active_pane(
                Box::new(project_diff.clone()),
                None,
                true,
                window,
                cx,
            );
            project_diff
        });
        cx.run_until_parked();

        let (splittable_editor, editor) = project_diff.read_with(cx, |diff, cx| {
            let splittable = diff.diff.read(cx).editor().clone();
            let editor = splittable.read(cx).rhs_editor().clone();
            (splittable, editor)
        });
        let row_of = |line: &str, cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| {
                let text = editor.buffer().read(cx).snapshot(cx).text();
                text.lines()
                    .position(|candidate| candidate == line)
                    .map(|row| row as u32)
            })
        };
        let cursor = |cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| {
                editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx))
                    .head()
            })
        };
        let worktree_text = |cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| {
                let buffer = editor.buffer().read(cx).all_buffers().into_iter().next();
                buffer.map(|buffer| buffer.read(cx).text())
            })
        };
        let retry_toast_shown = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, _| {
                workspace.has_notification(&NotificationId::unique::<WhitespaceModePending>())
            })
        };

        assert!(
            row_of("a();", cx).is_some(),
            "the raw diff shows the whitespace change on line 1"
        );
        let b_row = row_of("B();", cx).expect("visible change on line 2");
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(b_row, 0)..Point::new(b_row, 0)]);
            });
        });
        cx.focus(&editor);
        splittable_editor.update(cx, |editor, cx| {
            editor.set_whitespace_diff_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
        });

        cx.update(|window, cx| {
            window.dispatch_action(git::RestoreAndNext.boxed_clone(), cx);
        });
        project_diff.update_in(cx, |project_diff, window, cx| {
            project_diff.diff.update(cx, |diff, cx| {
                diff.restore_selected_hunks(true, window, cx);
            });
        });
        assert_eq!(worktree_text(cx).as_deref(), Some(worktree));
        assert_eq!(cursor(cx), Point::new(b_row, 0));
        assert!(retry_toast_shown(cx));

        cx.run_until_parked();
        assert_eq!(
            row_of("a();", cx),
            None,
            "the whitespace change is hidden once the mode lands"
        );
        let b_row = row_of("B();", cx).expect("visible change on line 2");
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(b_row, 0)..Point::new(b_row, 0)]);
            });
        });
        cx.update(|window, cx| {
            window.dispatch_action(git::RestoreAndNext.boxed_clone(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            worktree_text(cx).as_deref(),
            Some("  a();\nb();\nc();\nD();\ne();\n")
        );
        let next_change_row = row_of("d();", cx).expect("the change on line 4 shows its old line");
        assert_eq!(cursor(cx).row, next_change_row);
    }

    /// Solo Diff renders its own empty-state message when every change is
    /// hidden as whitespace. The whitespace actions must stay in the command
    /// palette there, and Show All Changes must be reachable with Tab and
    /// pressed with Enter, leaving focus in the editor that shows the change.
    #[gpui::test]
    async fn test_solo_diff_hidden_whitespace_empty_view_is_keyboard_operable(
        cx: &mut TestAppContext,
    ) {
        use gpui::{KeyUpEvent, Keystroke};

        init_test(cx);
        cx.update(|cx| {
            cx.bind_keys([gpui::KeyBinding::new("tab", menu::SelectNext, None)]);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(settings::WhitespaceDiffMode::IgnoreWhitespace);
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "ws_only.rs": "    fn ws() {}  \n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("ws_only.rs", "fn ws() {}\n".into())],
        );

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let entry = repository.read_with(cx, |repository, _cx| {
            let status = repository
                .status_for_path(&git::repository::RepoPath::from_rel_path(rel_path(
                    "ws_only.rs",
                )))
                .unwrap();
            crate::git_panel::GitStatusEntry {
                repo_path: status.repo_path.clone(),
                status: status.status,
                staging: git::status::StageStatus::Unstaged,
                diff_stat: status.diff_stat,
            }
        });
        let solo = cx
            .update(|window, cx| {
                crate::solo_diff_view::SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        cx.focus(&solo);

        let diff_stat =
            |cx: &mut VisualTestContext| solo.read_with(cx, |view, cx| view.toolbar_diff_stat(cx));
        let editor_focused = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| solo.read(cx).focus_handle(cx).is_focused(window))
        };
        assert_eq!(diff_stat(cx), None, "the only change is hidden whitespace");
        assert!(editor_focused(cx));
        let available = cx.update(|window, cx| {
            window
                .available_actions(cx)
                .iter()
                .map(|action| action.name())
                .collect::<Vec<_>>()
        });
        for action in [
            "editor::WhitespaceDiffModeNone",
            "editor::CycleWhitespaceDiffMode",
        ] {
            assert!(
                available.contains(&action),
                "{action} must stay in the command palette while changes are hidden"
            );
        }

        cx.simulate_keystrokes("tab");
        assert!(!editor_focused(cx), "Tab moves focus to Show All Changes");
        cx.simulate_keystrokes("enter");
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        cx.run_until_parked();
        assert_eq!(
            diff_stat(cx),
            Some((1, 1)),
            "Enter on Show All Changes shows the change"
        );
        assert!(editor_focused(cx), "focus lands in the editor showing it");
    }

    /// In a populated diff the editor keeps Tab for indentation, so the whitespace menu opens from
    /// the command palette and is operated with the default keymap's menu keys.
    #[gpui::test]
    async fn test_whitespace_menu_opens_from_the_keyboard_in_a_populated_diff(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            let key_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(key_bindings);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(settings::WhitespaceDiffMode::IgnoreWhitespace);
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "mixed.rs": "    fn spaced() {}  \nfn value() -> u8 { 2 }\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[(
                "mixed.rs",
                "fn spaced() {}\nfn value() -> u8 { 1 }\n".into(),
            )],
        );

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let entry = repository.read_with(cx, |repository, _cx| {
            let status = repository
                .status_for_path(&git::repository::RepoPath::from_rel_path(rel_path(
                    "mixed.rs",
                )))
                .unwrap();
            crate::git_panel::GitStatusEntry {
                repo_path: status.repo_path.clone(),
                status: status.status,
                staging: git::status::StageStatus::Unstaged,
                diff_stat: status.diff_stat,
            }
        });
        let solo = cx
            .update(|window, cx| {
                crate::solo_diff_view::SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        workspace.update_in(cx, |workspace, window, cx| {
            let style_toolbar = cx.new(crate::solo_diff_view::SoloDiffStyleToolbar::new);
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar().update(cx, |toolbar, cx| {
                    toolbar.add_item(style_toolbar, window, cx);
                });
            });
        });
        cx.run_until_parked();
        cx.focus(&solo);

        let diff_stat =
            |cx: &mut VisualTestContext| solo.read_with(cx, |view, cx| view.toolbar_diff_stat(cx));
        let editor_focused = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| solo.read(cx).focus_handle(cx).is_focused(window))
        };
        assert_eq!(diff_stat(cx), Some((1, 1)), "only the value change shows");
        let available = cx.update(|window, cx| {
            window
                .available_actions(cx)
                .iter()
                .map(|action| action.name())
                .collect::<Vec<_>>()
        });
        assert!(
            available.contains(&"editor::ToggleWhitespaceDiffModeMenu"),
            "the command palette lists the menu action"
        );

        cx.dispatch_action(editor::ToggleWhitespaceDiffModeMenu);
        cx.run_until_parked();
        // A popover menu takes focus two frames after it opens, once its
        // deferred draw has linked it into the dispatch tree.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        assert!(!editor_focused(cx), "the open menu takes focus");
        // Home rather than an arrow key: with assistive technology on, as in
        // test windows, the menu opens on the checked entry instead of none.
        cx.simulate_keystrokes("home enter");
        cx.run_until_parked();
        assert_eq!(
            diff_stat(cx),
            Some((2, 2)),
            "the first entry, Show All Whitespace, shows the spacing change too"
        );
        assert!(editor_focused(cx), "closing the menu returns focus");
    }

    /// Solo Diff in Changes Only drops its last excerpt when the view's whitespace mode hides every
    /// change. The view's mode must still reach the diff, so Show All Changes brings the change
    /// back even when a project setting keeps whitespace hidden.
    #[gpui::test]
    async fn test_solo_diff_shows_changes_again_after_hiding_every_excerpt(
        cx: &mut TestAppContext,
    ) {
        use editor::{WhitespaceDiffModeIgnore, WhitespaceDiffModeNone, WhitespaceDiffModeTrim};

        init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });

        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                ".zed": { "settings.json": settings_json },
                "ws_only.rs": "fn  ws() {}\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("ws_only.rs", "fn ws() {}\n".into()),
            ],
        );

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let entry = repository.read_with(cx, |repository, _cx| {
            let status = repository
                .status_for_path(&git::repository::RepoPath::from_rel_path(rel_path(
                    "ws_only.rs",
                )))
                .unwrap();
            crate::git_panel::GitStatusEntry {
                repo_path: status.repo_path.clone(),
                status: status.status,
                staging: git::status::StageStatus::Unstaged,
                diff_stat: status.diff_stat,
            }
        });
        let solo = cx
            .update(|window, cx| {
                crate::solo_diff_view::SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        cx.focus(&solo);

        let editor = cx
            .update(|_, cx| (&solo as &dyn ItemHandle).act_as::<editor::Editor>(cx))
            .expect("Solo Diff exposes its editor");
        // The excerpts the editor shows, not the diff's own count.
        let diff_stat = |cx: &mut VisualTestContext| {
            let shows_excerpts =
                editor.read_with(cx, |editor, cx| !editor.buffer().read(cx).is_empty());
            let stat = solo.read_with(cx, |view, cx| view.toolbar_diff_stat(cx));
            shows_excerpts.then_some(stat).flatten()
        };
        assert_eq!(diff_stat(cx), None, "the project setting hides the change");

        cx.dispatch_action(WhitespaceDiffModeNone);
        cx.run_until_parked();
        assert_eq!(diff_stat(cx), Some((1, 1)));

        // Trim keeps the inner space change visible; Ignore hides it, which
        // removes the view's only excerpt.
        cx.dispatch_action(WhitespaceDiffModeTrim);
        cx.run_until_parked();
        assert_eq!(diff_stat(cx), Some((1, 1)));
        cx.dispatch_action(WhitespaceDiffModeIgnore);
        cx.run_until_parked();
        assert_eq!(diff_stat(cx), None);

        cx.dispatch_action(WhitespaceDiffModeTrim);
        cx.run_until_parked();
        assert_eq!(
            diff_stat(cx),
            Some((1, 1)),
            "a mode chosen after the last excerpt is gone still reaches the diff"
        );
        cx.dispatch_action(WhitespaceDiffModeIgnore);
        cx.run_until_parked();
        cx.dispatch_action(WhitespaceDiffModeNone);
        cx.run_until_parked();
        assert_eq!(diff_stat(cx), Some((1, 1)));
    }

    #[gpui::test]
    async fn test_solo_diff_filtered_diff_stat(cx: &mut TestAppContext) {
        init_test(cx);

        let mixed_head = "fn process() {\n    let a = 1;\n    let b = 2;\n}\n";
        let mixed_worktree = "fn process() {\n        let a = 1;\n        let b = 20;\n}\n";
        let ws_only_head = "fn ws() {}\n";
        let ws_only_worktree = "    fn ws() {}  \n";

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "mixed.rs": mixed_worktree,
                "ws_only.rs": ws_only_worktree,
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("mixed.rs", mixed_head.into()),
                ("ws_only.rs", ws_only_head.into()),
            ],
        );

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let (mixed_entry, ws_entry) = repository.read_with(cx, |repository, _cx| {
            let mixed_status = repository
                .status_for_path(&git::repository::RepoPath::from_rel_path(rel_path(
                    "mixed.rs",
                )))
                .unwrap();
            let mixed = crate::git_panel::GitStatusEntry {
                repo_path: mixed_status.repo_path.clone(),
                status: mixed_status.status,
                staging: git::status::StageStatus::Unstaged,
                diff_stat: mixed_status.diff_stat,
            };
            let ws_status = repository
                .status_for_path(&git::repository::RepoPath::from_rel_path(rel_path(
                    "ws_only.rs",
                )))
                .unwrap();
            let ws_only = crate::git_panel::GitStatusEntry {
                repo_path: ws_status.repo_path.clone(),
                status: ws_status.status,
                staging: git::status::StageStatus::Unstaged,
                diff_stat: ws_status.diff_stat,
            };
            (mixed, ws_only)
        });

        let mixed_solo = cx
            .update(|window, cx| {
                crate::solo_diff_view::SoloDiffView::open_or_focus(
                    mixed_entry,
                    repository.clone(),
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        let ws_solo = cx
            .update(|window, cx| {
                crate::solo_diff_view::SoloDiffView::open_or_focus(
                    ws_entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        // Raw mode reports unfiltered repo diff stats (`FakeGitRepository::diff_stat` reports 4/4 for 4-line `mixed.rs` and 1/1 for 1-line `ws_only.rs`).
        assert_eq!(
            mixed_solo.read_with(cx, |view, cx| view.toolbar_diff_stat(cx)),
            Some((4, 4))
        );
        assert_eq!(
            ws_solo.read_with(cx, |view, cx| view.toolbar_diff_stat(cx)),
            Some((1, 1))
        );

        // Switching to `TrimWhitespace` updates filtered stats (+1 -1 and None when all hidden).
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(settings::WhitespaceDiffMode::TrimWhitespace);
                });
            });
        });
        cx.run_until_parked();

        assert_eq!(
            mixed_solo.read_with(cx, |view, cx| view.toolbar_diff_stat(cx)),
            Some((1, 1))
        );
        assert_eq!(
            ws_solo.read_with(cx, |view, cx| view.toolbar_diff_stat(cx)),
            None
        );
    }
}
