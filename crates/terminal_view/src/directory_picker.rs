use std::{collections::HashSet, path::PathBuf, sync::Arc};

use fuzzy::StringMatchCandidate;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Task,
    WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use task::RevealStrategy;
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::paths::PathExt;
use workspace::{ModalView, Workspace};

use crate::{TerminalView, terminal_panel::TerminalPanel};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryEntry {
    pub(crate) name: SharedString,
    pub(crate) path: PathBuf,
    pub(crate) display_path: SharedString,
    pub(crate) is_custom: bool,
}

#[derive(Clone, Debug)]
struct DirectoryMatch {
    entry: DirectoryEntry,
    name_positions: Vec<usize>,
}

pub(crate) struct NewTerminalDirectoryPicker {
    picker: Entity<Picker<NewTerminalDirectoryPickerDelegate>>,
}

impl NewTerminalDirectoryPicker {
    pub(crate) fn open(
        workspace: &mut Workspace,
        action: &workspace::NewTerminalInDirectory,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let center_pane = workspace.active_pane();
        let center_pane_has_focus = center_pane.focus_handle(cx).contains_focused(window, cx);
        let active_center_item_is_terminal = center_pane
            .read(cx)
            .active_item()
            .is_some_and(|item| item.downcast::<TerminalView>().is_some());
        let open_in_center =
            action.center || (center_pane_has_focus && active_center_item_is_terminal);

        let workspace_handle = cx.entity().downgrade();
        let is_remote = workspace.project().read(cx).is_remote();
        let entries = collect_directory_entries(workspace, is_remote, cx);
        let active_project_directory = workspace
            .project()
            .read(cx)
            .active_project_directory(cx)
            .map(|path| path.to_path_buf());
        let selected_index = active_project_directory
            .as_ref()
            .and_then(|active| entries.iter().position(|entry| &entry.path == active))
            .unwrap_or(0);

        workspace.toggle_modal(window, cx, |window, cx| {
            Self::new(
                workspace_handle,
                entries,
                selected_index,
                open_in_center,
                is_remote,
                window,
                cx,
            )
        });
    }

    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        entries: Vec<DirectoryEntry>,
        selected_index: usize,
        open_in_center: bool,
        is_remote: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {

        let matches = entries
            .iter()
            .cloned()
            .map(|entry| DirectoryMatch {
                entry,
                name_positions: Vec::new(),
            })
            .collect();

        let delegate = NewTerminalDirectoryPickerDelegate {
            picker_modal: cx.entity().downgrade(),
            workspace,
            entries,
            matches,
            selected_index,
            open_in_center,
            is_remote,
        };

        let picker = cx.new(|cx| {
            Picker::uniform_list(delegate, window, cx)
                .initial_width(rems(34.))
                .show_scrollbar(true)
        });

        Self { picker }
    }
}

fn collect_directory_entries(
    workspace: &Workspace,
    is_remote: bool,
    cx: &App,
) -> Vec<DirectoryEntry> {
    let mut seen_paths = HashSet::new();
    let mut entries = Vec::new();

    for worktree in workspace.worktrees(cx) {
        let worktree = worktree.read(cx);
        let abs_path = worktree.abs_path();
        let directory = if worktree.root_entry().is_some_and(|entry| entry.is_dir()) {
            abs_path.to_path_buf()
        } else if let Some(parent) = abs_path.parent() {
            parent.to_path_buf()
        } else {
            continue;
        };

        if !seen_paths.insert(directory.clone()) {
            continue;
        }

        let name: SharedString = worktree.root_name().as_unix_str().to_string().into();
        let display_path: SharedString = format_display_path(&directory, is_remote);
        entries.push(DirectoryEntry {
            name,
            path: directory,
            display_path,
            is_custom: false,
        });
    }

    if entries.is_empty() && !is_remote {
        if let Some(home_dir) = dirs::home_dir() {
            let display_path = format_display_path(&home_dir, false);
            entries.push(DirectoryEntry {
                name: "Home".into(),
                path: home_dir,
                display_path,
                is_custom: false,
            });
        }
    }

    entries
}

fn format_display_path(path: &PathBuf, is_remote: bool) -> SharedString {
    if is_remote {
        path.to_string_lossy().into_owned().into()
    } else {
        path.compact().to_string_lossy().into_owned().into()
    }
}

fn resolve_custom_directory(query: &str, is_remote: bool) -> Option<DirectoryEntry> {
    if is_remote {
        return None;
    }
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = shellexpand::full(trimmed).ok()?;
    let path = PathBuf::from(expanded.into_owned());
    if path.is_absolute() && path.is_dir() {
        let display_path = format_display_path(&path, false);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_path.to_string());
        Some(DirectoryEntry {
            name: name.into(),
            path,
            display_path,
            is_custom: true,
        })
    } else {
        None
    }
}

impl EventEmitter<DismissEvent> for NewTerminalDirectoryPicker {}

impl Focusable for NewTerminalDirectoryPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for NewTerminalDirectoryPicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("NewTerminalDirectoryPicker")
            .child(self.picker.clone())
    }
}

impl ModalView for NewTerminalDirectoryPicker {}

pub(crate) struct NewTerminalDirectoryPickerDelegate {
    picker_modal: WeakEntity<NewTerminalDirectoryPicker>,
    workspace: WeakEntity<Workspace>,
    entries: Vec<DirectoryEntry>,
    matches: Vec<DirectoryMatch>,
    selected_index: usize,
    open_in_center: bool,
    is_remote: bool,
}

impl PickerDelegate for NewTerminalDirectoryPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "new terminal directory picker"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = index.min(self.matches.len().saturating_sub(1));
        cx.notify();
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Select a directory for the new terminal...".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let entries = self.entries.clone();
        let is_remote = self.is_remote;
        let trimmed_query = query.trim();

        if trimmed_query.is_empty() {
            self.matches = entries
                .into_iter()
                .map(|entry| DirectoryMatch {
                    entry,
                    name_positions: Vec::new(),
                })
                .collect();
            self.set_selected_index(0, window, cx);
            return Task::ready(());
        }

        let query_owned = trimmed_query.to_string();
        let smart_case = query_owned.chars().any(|c| c.is_uppercase());
        let candidates: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| StringMatchCandidate::new(index, &entry.name))
            .collect();

        cx.spawn_in(window, async move |this, cx| {
            let string_matches = fuzzy::match_strings(
                &candidates,
                &query_owned,
                smart_case,
                true,
                100,
                &Default::default(),
                cx.background_executor().clone(),
            )
            .await;

            let custom_entry = resolve_custom_directory(&query_owned, is_remote);

            this.update_in(cx, |this, window, cx| {
                let mut matches: Vec<DirectoryMatch> = string_matches
                    .into_iter()
                    .filter_map(|string_match| {
                        let entry = entries.get(string_match.candidate_id)?.clone();
                        Some(DirectoryMatch {
                            entry,
                            name_positions: string_match.positions,
                        })
                    })
                    .collect();

                if let Some(custom) = custom_entry {
                    if !matches.iter().any(|existing| existing.entry.path == custom.path) {
                        matches.push(DirectoryMatch {
                            entry: custom,
                            name_positions: Vec::new(),
                        });
                    }
                }

                this.delegate.matches = matches;
                this.delegate.set_selected_index(0, window, cx);
            })
            .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(selected) = self.matches.get(self.selected_index) else {
            return;
        };
        let working_directory = selected.entry.path.clone();
        let open_in_center = self.open_in_center;
        let workspace = self.workspace.clone();

        self.dismissed(window, cx);

        workspace
            .update(cx, |workspace, cx| {
                if open_in_center {
                    TerminalPanel::add_center_terminal(workspace, window, cx, move |project, cx| {
                        project.create_terminal_shell(Some(working_directory), cx)
                    })
                    .detach_and_log_err(cx);
                } else if let Some(terminal_panel) = workspace.panel::<TerminalPanel>(cx) {
                    terminal_panel
                        .update(cx, |panel, cx| {
                            panel.add_terminal_shell(
                                false,
                                Some(working_directory),
                                RevealStrategy::Always,
                                window,
                                cx,
                            )
                        })
                        .detach_and_log_err(cx);
                }
            })
            .ok();
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.picker_modal
            .update(cx, |_this, cx| cx.emit(DismissEvent))
            .ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let directory_match = self.matches.get(index)?;
        let entry = &directory_match.entry;

        let name_label = if entry.is_custom {
            Label::new(format!("Open in {}", entry.display_path))
                .single_line()
                .truncate()
                .into_any_element()
        } else {
            HighlightedLabel::new(entry.name.clone(), directory_match.name_positions.clone())
                .into_any_element()
        };

        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .child(name_label)
                        .when(!entry.is_custom, |this| {
                            this.child(
                                Label::new(entry.display_path.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .single_line()
                                    .truncate(),
                            )
                        }),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::SettingsStore;
    use workspace::MultiWorkspace;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    async fn init_multi_root_workspace(
        test_name: &str,
        cx: &mut TestAppContext,
    ) -> (
        gpui::WindowHandle<MultiWorkspace>,
        Entity<TerminalPanel>,
        PathBuf,
        PathBuf,
    ) {
        let base_dir = std::env::temp_dir().join(format!(
            "zed-terminal-dir-picker-{}-{}",
            test_name,
            std::process::id()
        ));
        let alpha_dir = base_dir.join("root-alpha");
        let beta_dir = base_dir.join("root-beta");
        std::fs::create_dir_all(&alpha_dir).expect("Failed to create alpha temp dir");
        std::fs::create_dir_all(&beta_dir).expect("Failed to create beta temp dir");

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            &alpha_dir,
            json!({
                "alpha.txt": "alpha"
            }),
        )
        .await;
        fs.insert_tree(
            &beta_dir,
            json!({
                "beta.txt": "beta"
            }),
        )
        .await;

        let project = Project::test(fs, [alpha_dir.as_path(), beta_dir.as_path()], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                })
            })
            .expect("Failed to initialize workspace with terminal panel");

        (window_handle, terminal_panel, alpha_dir, beta_dir)
    }

    async fn read_terminal_working_directory(
        window_handle: gpui::WindowHandle<MultiWorkspace>,
        terminal_view: Entity<TerminalView>,
        cx: &mut TestAppContext,
    ) -> Option<PathBuf> {
        for _ in 0..40 {
            window_handle
                .update(cx, |_, window, cx| {
                    terminal_view.update(cx, |view, cx| {
                        view.terminal().update(cx, |terminal, cx| {
                            terminal.sync(terminal::MouseInputMode::LocalSelection, window, cx);
                        });
                    });
                })
                .ok();
            cx.run_until_parked();
            let working_dir = terminal_view.read_with(cx, |view, cx| {
                view.terminal().read(cx).working_directory()
            });
            if working_dir
                .as_ref()
                .is_some_and(|path| !path.as_os_str().is_empty())
            {
                return working_dir.map(|path| std::fs::canonicalize(&path).unwrap_or(path));
            }
            cx.background_executor
                .timer(std::time::Duration::from_millis(25))
                .await;
        }
        None
    }

    #[gpui::test]
    async fn test_new_terminal_with_explicit_working_directory(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _alpha_dir, beta_dir) =
            init_multi_root_workspace("explicit_panel", cx).await;
        let target_dir = beta_dir.clone();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let focus_handle = multi_workspace.workspace().read(cx).focus_handle(cx);
                window.focus(&focus_handle, cx);
                window.dispatch_action(
                    Box::new(workspace::NewTerminal {
                        local: false,
                        working_directory: Some(target_dir.clone()),
                    }),
                    cx,
                );
            })
            .expect("Failed to dispatch NewTerminal");

        cx.run_until_parked();

        let (items_len, terminal_view, has_task) = terminal_panel.read_with(cx, |panel, cx| {
            let pane = panel.active_pane.read(cx);
            let terminal_view = pane
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("Expected TerminalView in panel");
            let has_task = terminal_view.read(cx).terminal().read(cx).task().is_some();
            (pane.items_len(), terminal_view, has_task)
        });

        let terminal_working_dir =
            read_terminal_working_directory(window_handle, terminal_view, cx).await;
        let expected_dir = std::fs::canonicalize(&target_dir).unwrap_or(target_dir);

        assert_eq!(items_len, 1);
        assert_eq!(terminal_working_dir, Some(expected_dir));
        assert!(!has_task, "NewTerminal should create an interactive terminal");
    }

    #[gpui::test]
    async fn test_new_center_terminal_with_explicit_working_directory(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, _terminal_panel, _alpha_dir, beta_dir) =
            init_multi_root_workspace("explicit_center", cx).await;
        let target_dir = beta_dir.clone();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let focus_handle = multi_workspace.workspace().read(cx).focus_handle(cx);
                window.focus(&focus_handle, cx);
                window.dispatch_action(
                    Box::new(workspace::NewCenterTerminal {
                        local: false,
                        working_directory: Some(target_dir.clone()),
                    }),
                    cx,
                );
            })
            .expect("Failed to dispatch NewCenterTerminal");

        cx.run_until_parked();

        let (center_items_len, terminal_view, has_task) = window_handle
            .read_with(cx, |multi_workspace, cx| {
                let pane = multi_workspace.workspace().read(cx).active_pane().read(cx);
                let terminal_view = pane
                    .active_item()
                    .and_then(|item| item.downcast::<TerminalView>())
                    .expect("Expected TerminalView in center pane");
                let has_task = terminal_view.read(cx).terminal().read(cx).task().is_some();
                (pane.items_len(), terminal_view, has_task)
            })
            .expect("Failed to read center pane");

        let terminal_working_dir =
            read_terminal_working_directory(window_handle, terminal_view, cx).await;
        let expected_dir = std::fs::canonicalize(&target_dir).unwrap_or(target_dir);

        assert_eq!(center_items_len, 1);
        assert_eq!(terminal_working_dir, Some(expected_dir));
        assert!(
            !has_task,
            "NewCenterTerminal should create an interactive terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_in_directory_picker_multi_root(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, alpha_dir, beta_dir) =
            init_multi_root_workspace("picker_multi_root", cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    NewTerminalDirectoryPicker::open(
                        workspace,
                        &workspace::NewTerminalInDirectory::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to open NewTerminalDirectoryPicker");

        cx.run_until_parked();

        let picker_modal = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_modal::<NewTerminalDirectoryPicker>(cx)
            })
            .expect("Failed to read active modal")
            .expect("Expected NewTerminalDirectoryPicker modal to be active");

        let picker = picker_modal.read_with(cx, |modal, _| modal.picker.clone());

        let entry_paths: Vec<PathBuf> = picker.read_with(cx, |picker, _| {
            picker
                .delegate
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect()
        });
        assert_eq!(entry_paths, vec![alpha_dir, beta_dir.clone()]);

        window_handle
            .update(cx, |_, window, cx| {
                picker.update(cx, |picker, cx| {
                    picker.update_matches("beta".to_string(), window, cx)
                })
            })
            .expect("Failed to update matches");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                picker.update(cx, |picker, cx| {
                    picker.delegate.confirm(false, window, cx);
                });
            })
            .expect("Failed to confirm selection");
        cx.run_until_parked();

        let modal_after_confirm = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_modal::<NewTerminalDirectoryPicker>(cx)
            })
            .expect("Failed to read active modal");
        assert!(
            modal_after_confirm.is_none(),
            "Picker modal should dismiss after confirmation"
        );

        let (items_len, terminal_view, has_task) = terminal_panel.read_with(cx, |panel, cx| {
            let pane = panel.active_pane.read(cx);
            let terminal_view = pane
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("Expected TerminalView in panel");
            let has_task = terminal_view.read(cx).terminal().read(cx).task().is_some();
            (pane.items_len(), terminal_view, has_task)
        });

        let terminal_working_dir =
            read_terminal_working_directory(window_handle, terminal_view, cx).await;
        let expected_dir = std::fs::canonicalize(&beta_dir).unwrap_or(beta_dir);

        assert_eq!(items_len, 1);
        assert_eq!(terminal_working_dir, Some(expected_dir));
        assert!(
            !has_task,
            "Picker should create a regular interactive terminal, not a task terminal"
        );
    }
}
