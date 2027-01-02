use crate::{
    commit_view::{CommitView, CommitViewOptions},
    shallow_boundary_notice::ShallowBoundaryNotice,
    solo_diff_view::{file_diff_style_controls, set_file_diff_excerpts},
};
use anyhow::Context as _;
use buffer_diff::BufferDiff;
use editor::{
    Direction, Editor, EditorEvent, EditorSettings, HiddenDiffHunkRenderer, SplittableEditor,
    actions::{GoToHunk, GoToPreviousHunk},
};
use git::{
    BuildCommitPermalinkParams, GitHostingProviderRegistry, parse_git_remote_url,
    repository::RepoPath,
};
use gpui::{
    App, AppContext as _, Context, Empty, Entity, EventEmitter, FocusHandle, Focusable, Render,
    WeakEntity, Window,
};
use language::{Buffer, Capability, HighlightedText, Point};
use multi_buffer::MultiBuffer;
use project::git_store::{Repository, UnshallowState};
use settings::Settings;
use std::{any::TypeId, rc::Rc, sync::Arc};
use theme::ActiveTheme;
use ui::{DiffStat, Divider, Tooltip, prelude::*};
use workspace::{
    Item, ItemHandle, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace,
    item::ItemEvent, notifications::NotifyTaskExt, searchable::SearchableItemHandle,
};
use zed_actions::buffer_search;

pub(crate) struct CommitFileDiffView {
    repository: Entity<Repository>,
    workspace: WeakEntity<Workspace>,
    sha: SharedString,
    path: RepoPath,
    content: Content,
}

enum Content {
    ShallowBoundary(FocusHandle),
    File {
        editor: Entity<SplittableEditor>,
        buffer: Entity<Buffer>,
        diff: Entity<BufferDiff>,
        old_path: Option<RepoPath>,
        showing_full_file: bool,
        snapshot: bool,
    },
}

impl CommitFileDiffView {
    fn find_existing(
        workspace: &Workspace,
        repository: &Entity<Repository>,
        sha: &SharedString,
        path: &RepoPath,
        cx: &App,
    ) -> Option<Entity<Self>> {
        workspace.items_of_type::<Self>(cx).find(|view| {
            let view = view.read(cx);
            &view.path == path && view.commit_sha(repository) == Some(sha)
        })
    }

    pub(crate) fn open_or_focus(
        sha: SharedString,
        path: RepoPath,
        repository: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (Some(repository), Some(workspace)) = (repository.upgrade(), workspace.upgrade())
        else {
            return;
        };
        // Activating a tab deactivates the graph that's handling the click.
        window.defer(cx, move |window, cx| {
            let existing = Self::find_existing(workspace.read(cx), &repository, &sha, &path, cx);
            if let Some(view) = existing {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&view, true, true, window, cx);
                });
                if matches!(
                    view.read(cx).content,
                    Content::File {
                        snapshot: false,
                        ..
                    }
                ) || repository.read(cx).unshallow_state() != UnshallowState::Unshallowed
                {
                    return;
                }
            }
            Self::load(sha, path, repository, workspace, false, window, cx);
        });
    }

    fn load(
        sha: SharedString,
        path: RepoPath,
        repository: Entity<Repository>,
        workspace: Entity<Workspace>,
        snapshot: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let task = repository.read(cx).load_commit_diff_with_filter(
            sha.to_string(),
            snapshot,
            Some(path.clone()),
            cx,
        );
        let project = workspace.read(cx).project().clone();
        let languages = project.read(cx).languages().clone();
        let workspace = workspace.downgrade();
        let notify_workspace = workspace.clone();
        window
            .spawn(cx, async move |cx| {
                let mut result = task.await?;
                let file = if result.is_shallow_boundary {
                    None
                } else {
                    let file = result.files.pop().with_context(|| {
                        format!("No change to {} in commit {sha}", path.as_unix_str())
                    })?;
                    let old_path = file.old_path.clone();
                    let (buffer, diff) = CommitView::build_commit_file(
                        file,
                        &repository,
                        &project,
                        &sha,
                        &languages,
                        cx,
                    )
                    .await?;
                    Some((buffer, diff, old_path))
                };
                workspace.update_in(cx, |workspace, window, cx| {
                    let content = match file {
                        Some((buffer, diff, old_path)) => Self::file_content(
                            buffer, diff, old_path, snapshot, workspace, window, cx,
                        ),
                        None => Content::ShallowBoundary(cx.focus_handle()),
                    };
                    let existing = Self::find_existing(workspace, &repository, &sha, &path, cx);
                    let handle = cx.weak_entity();
                    let view = cx.new(|_| Self {
                        repository,
                        workspace: handle,
                        sha,
                        path,
                        content,
                    });
                    if let Some(existing) = existing
                        && let Some(pane) = workspace.pane_for_item_id(existing.entity_id())
                    {
                        pane.update(cx, |pane, cx| {
                            let index = pane
                                .items()
                                .position(|item| item.item_id() == existing.entity_id());
                            pane.remove_item(existing.entity_id(), false, false, window, cx);
                            pane.add_item(Box::new(view), true, true, index, window, cx);
                        });
                    } else {
                        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
                    }
                })?;
                anyhow::Ok(())
            })
            .detach_and_notify_err(notify_workspace, window, cx);
    }

    fn file_content(
        buffer: Entity<Buffer>,
        diff: Entity<BufferDiff>,
        old_path: Option<RepoPath>,
        snapshot: bool,
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Content {
        buffer.update(cx, |buffer, cx| {
            buffer.set_capability(Capability::ReadOnly, cx)
        });
        // Binary files and pure renames have no hunks to excerpt.
        let showing_full_file = EditorSettings::get_global(cx).file_diff.show_full_file
            || diff.read(cx).snapshot(cx).is_empty();
        let multibuffer = cx.new(|_| MultiBuffer::without_headers(Capability::ReadOnly));
        let handle = cx.entity();
        let editor = cx.new(|cx| {
            let editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer,
                workspace.project().clone(),
                handle,
                window,
                cx,
            );
            editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);
            editor
        });
        set_file_diff_excerpts(&editor, buffer.clone(), diff.clone(), showing_full_file, cx);
        let rhs = editor.read(cx).rhs_editor().clone();
        rhs.update(cx, |editor, cx| {
            editor.set_read_only(true);
            editor.set_should_serialize(false, cx);
            let snapshot = editor.snapshot(window, cx);
            editor.go_to_hunk_before_or_after_position(
                &snapshot,
                Point::zero(),
                Direction::Next,
                true,
                window,
                cx,
            );
        });
        Content::File {
            editor,
            buffer,
            diff,
            old_path,
            showing_full_file,
            snapshot,
        }
    }

    pub(crate) fn commit_sha(&self, repository: &Entity<Repository>) -> Option<&SharedString> {
        (&self.repository == repository).then_some(&self.sha)
    }

    fn view_on_provider_button(&self, cx: &App) -> Option<IconButton> {
        let remote_url = self.repository.read(cx).default_remote_url()?;
        let (provider, remote) =
            parse_git_remote_url(GitHostingProviderRegistry::try_global(cx)?, &remote_url)?;
        let name = provider.name();
        let url =
            provider.build_commit_permalink(&remote, BuildCommitPermalinkParams { sha: &self.sha });
        Some(
            IconButton::new(
                "view_on_provider",
                ui::git_hosting_provider_icon(name.as_str()),
            )
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text(format!("View on {name}")))
            .on_click(move |_, _, cx| cx.open_url(url.as_str())),
        )
    }

    fn toggle_full_file(&mut self, cx: &mut Context<Self>) {
        if let Content::File {
            editor,
            buffer,
            diff,
            showing_full_file,
            ..
        } = &mut self.content
        {
            *showing_full_file = !*showing_full_file;
            set_file_diff_excerpts(editor, buffer.clone(), diff.clone(), *showing_full_file, cx);
            cx.notify();
        }
    }
}

impl EventEmitter<EditorEvent> for CommitFileDiffView {}

impl Focusable for CommitFileDiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.content {
            Content::File { editor, .. } => editor.focus_handle(cx),
            Content::ShallowBoundary(focus) => focus.clone(),
        }
    }
}

impl Item for CommitFileDiffView {
    type Event = EditorEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let sha = self.sha.get(..git::SHORT_SHA_LENGTH).unwrap_or(&self.sha);
        let name = self.path.file_name().unwrap_or(self.path.as_unix_str());
        if matches!(self.content, Content::File { snapshot: true, .. }) {
            format!("{sha} - {name} (Snapshot)").into()
        } else {
            format!("{sha} - {name}").into()
        }
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(format!("{} at {}", self.path.as_unix_str(), self.sha).into())
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f);
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Content::File { editor, .. } = &self.content {
            editor.deactivated(window, cx);
        }
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Content::File { editor, .. } = &self.content {
            editor.update(cx, |editor, cx| {
                editor.added_to_workspace(workspace, window, cx)
            });
        }
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(handle.clone().into())
        } else if type_id == TypeId::of::<Editor>()
            && let Content::File { editor, .. } = &self.content
        {
            editor.act_as_type(type_id, cx)
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        match &self.content {
            Content::File { editor, .. } => Some(Box::new(editor.clone())),
            Content::ShallowBoundary(_) => None,
        }
    }

    fn breadcrumb_location(&self, _: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::PrimaryLeft
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<gpui::Font>)> {
        let path = self.path.as_unix_str();
        let text = match &self.content {
            Content::File {
                old_path: Some(old),
                ..
            } => format!("{} → {path}", old.as_unix_str()),
            _ => path.to_owned(),
        };
        Some((
            vec![HighlightedText {
                text: text.into(),
                highlights: Vec::new(),
            }],
            Some(
                theme_settings::ThemeSettings::get_global(cx)
                    .buffer_font
                    .clone(),
            ),
        ))
    }
}

impl Render for CommitFileDiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.content {
            Content::File { editor, .. } => editor.clone().into_any_element(),
            Content::ShallowBoundary(focus) => {
                let sha = self.sha.clone();
                let path = self.path.clone();
                let repository = self.repository.clone();
                let workspace = self.workspace.clone();
                v_flex()
                    .size_full()
                    .bg(cx.theme().colors().editor_background)
                    .track_focus(focus)
                    .child(ShallowBoundaryNotice {
                        repository: repository.clone(),
                        workspace: workspace.clone(),
                        single_file: true,
                        on_load: Rc::new(move |snapshot, window, cx| {
                            if let Some(workspace) = workspace.upgrade() {
                                Self::load(
                                    sha.clone(),
                                    path.clone(),
                                    repository.clone(),
                                    workspace,
                                    snapshot,
                                    window,
                                    cx,
                                );
                            }
                        }),
                    })
                    .into_any_element()
            }
        }
    }
}

pub struct CommitFileDiffStyleToolbar {
    view: Option<WeakEntity<CommitFileDiffView>>,
}

impl CommitFileDiffStyleToolbar {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self { view: None }
    }
}

impl EventEmitter<ToolbarItemEvent> for CommitFileDiffStyleToolbar {}

impl ToolbarItemView for CommitFileDiffStyleToolbar {
    fn set_active_pane_item(
        &mut self,
        item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.view = item
            .and_then(|item| item.act_as::<CommitFileDiffView>(cx))
            .filter(|view| matches!(view.read(cx).content, Content::File { .. }))
            .map(|view| view.downgrade());
        if self.view.is_some() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for CommitFileDiffStyleToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(view) = self.view.as_ref().and_then(WeakEntity::upgrade) else {
            return Empty.into_any_element();
        };
        let Content::File {
            editor,
            diff,
            showing_full_file,
            ..
        } = &view.read(cx).content
        else {
            return Empty.into_any_element();
        };
        file_diff_style_controls(
            editor.clone(),
            *showing_full_file,
            !diff.read(cx).snapshot(cx).is_empty(),
            cx.listener(|this, _, _, cx| {
                if let Some(view) = this.view.as_ref().and_then(WeakEntity::upgrade) {
                    view.update(cx, CommitFileDiffView::toggle_full_file);
                    cx.notify();
                }
            }),
        )
        .into_any_element()
    }
}

pub struct CommitFileDiffToolbar {
    view: Option<WeakEntity<CommitFileDiffView>>,
}

impl CommitFileDiffToolbar {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self { view: None }
    }
}

impl EventEmitter<ToolbarItemEvent> for CommitFileDiffToolbar {}

impl ToolbarItemView for CommitFileDiffToolbar {
    fn set_active_pane_item(
        &mut self,
        item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.view = item
            .and_then(|item| item.act_as::<CommitFileDiffView>(cx))
            .map(|view| view.downgrade());
        if self.view.is_some() {
            ToolbarItemLocation::PrimaryRight
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for CommitFileDiffToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(handle) = self.view.as_ref().and_then(WeakEntity::upgrade) else {
            return Empty.into_any_element();
        };
        let view = handle.read(cx);
        let mut toolbar = h_flex().gap_1();
        if let Content::File { editor, diff, .. } = &view.content {
            let snapshot = diff.read(cx).snapshot(cx);
            let (added, removed) = snapshot.changed_row_counts();
            let focus = editor.focus_handle(cx);
            toolbar = toolbar
                .child(DiffStat::new(
                    "commit-file-stat",
                    added as usize,
                    removed as usize,
                ))
                .child(Divider::vertical())
                .child(
                    IconButton::new("previous-hunk", IconName::ArrowUp)
                        .icon_size(IconSize::Small)
                        .disabled(snapshot.is_empty())
                        .tooltip(Tooltip::for_action_title_in(
                            "Go to Previous Hunk",
                            &GoToPreviousHunk,
                            &focus,
                        ))
                        .on_click({
                            let focus = focus.clone();
                            move |_, window, cx| {
                                focus.dispatch_action(&GoToPreviousHunk, window, cx)
                            }
                        }),
                )
                .child(
                    IconButton::new("next-hunk", IconName::ArrowDown)
                        .icon_size(IconSize::Small)
                        .disabled(snapshot.is_empty())
                        .tooltip(Tooltip::for_action_title_in(
                            "Go to Next Hunk",
                            &GoToHunk,
                            &focus,
                        ))
                        .on_click(move |_, window, cx| {
                            focus.dispatch_action(&GoToHunk, window, cx)
                        }),
                )
                .child(Divider::vertical());
        }
        let sha = view.sha.clone();
        let path = view.path.clone();
        let repository = view.repository.downgrade();
        let workspace = view.workspace.clone();
        toolbar
            .child(
                IconButton::new("buffer-search", IconName::MagnifyingGlass)
                    .icon_size(IconSize::Small)
                    .disabled(matches!(view.content, Content::ShallowBoundary(_)))
                    .tooltip(|_, cx| {
                        Tooltip::for_action("Buffer Search", &buffer_search::Deploy::find(), cx)
                    })
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(buffer_search::Deploy::find()), cx);
                    }),
            )
            .child(
                IconButton::new("show-in-git-graph", IconName::GitGraph)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Show in Git Graph"))
                    .on_click({
                        let sha = sha.clone();
                        move |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::git_graph::OpenAtCommit {
                                    sha: sha.to_string(),
                                }),
                                cx,
                            );
                        }
                    }),
            )
            .child(
                IconButton::new("view-full-commit", IconName::GitBranch)
                    .icon_size(IconSize::Small)
                    .aria_label("View Full Commit")
                    .tooltip(Tooltip::text("View Full Commit"))
                    .on_click(move |_, window, cx| {
                        CommitView::open(
                            sha.to_string(),
                            repository.clone(),
                            workspace.clone(),
                            CommitViewOptions {
                                reveal_file: Some(path.clone()),
                                ..Default::default()
                            },
                            window,
                            cx,
                        );
                    }),
            )
            .children(view.view_on_provider_button(cx))
            .into_any_element()
    }
}
