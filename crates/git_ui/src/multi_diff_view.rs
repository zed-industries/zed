use anyhow::Result;
use buffer_diff::{BufferDiff, DiffSettings, WhitespaceDiffFilter};
use editor::{
    Editor, EditorEvent, EditorSettings, HiddenUnstagedDiffHunkRenderer, MultiBuffer,
    SplittableEditor, multibuffer_context_lines,
};
use git_ui_core::file_diff_view::build_buffer_diff;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, FocusHandle, Focusable, Font,
    IntoElement, Render, SharedString, Subscription, Task, Window,
};
use language::{Buffer, Capability, HighlightedText, OffsetRangeExt};
use multi_buffer::PathKey;
use project::{Project, ProjectPath};
use settings::Settings;
use std::{
    any::{Any, TypeId},
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Arc,
};
use ui::{ActiveTheme as _, Color, Icon, IconName, Styled as _};
use util::paths::PathStyle;
use util::rel_path::RelPath;
use workspace::{
    Item, ItemHandle as _, ItemNavHistory, ToolbarItemLocation, Workspace,
    item::{ItemEvent, SaveOptions},
    searchable::SearchableItemHandle,
};

pub struct MultiDiffView {
    editor: Entity<SplittableEditor>,
    entries: Vec<Entry>,
    file_count: usize,
    _editor_event_subscription: Subscription,
    _buffer_language_subscription: Subscription,
    _settings_subscription: Subscription,
    _recalculate_task: Task<()>,
}

#[derive(Clone)]
struct Entry {
    path_key: PathKey,
    old_buffer: Entity<Buffer>,
    new_buffer: Entity<Buffer>,
    diff: Entity<BufferDiff>,
    last_settings: DiffSettings,
}

async fn load_entries(
    diff_pairs: Vec<[String; 2]>,
    project: &Entity<Project>,
    cx: &mut AsyncApp,
) -> Result<Vec<Entry>> {
    let mut loaded = Vec::with_capacity(diff_pairs.len());
    let mut all_paths = Vec::with_capacity(diff_pairs.len());

    for (ix, pair) in diff_pairs.into_iter().enumerate() {
        let old_path = PathBuf::from(&pair[0]);
        let new_path = PathBuf::from(&pair[1]);

        let old_buffer = project
            .update(cx, |project, cx| project.open_local_buffer(&old_path, cx))
            .await?;
        let new_buffer = project
            .update(cx, |project, cx| project.open_local_buffer(&new_path, cx))
            .await?;

        let diff = build_buffer_diff(&old_buffer, &new_buffer, cx).await?;
        // The diff computes the settings mode only once a view registers, so
        // the first excerpts can show the exact diff, and this record must say
        // so for the view to recalculate once it registers.
        let last_settings = diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(WhitespaceDiffFilter::FollowSettings)
                .settings()
        });

        all_paths.push(new_path.clone());
        loaded.push((ix, new_path, old_buffer, new_buffer, diff, last_settings));
    }

    let common_root = common_prefix(&all_paths);
    let entries = loaded
        .into_iter()
        .map(
            |(index, new_path, old_buffer, new_buffer, diff, last_settings)| {
                let display_rel = common_root
                    .as_ref()
                    .and_then(|root| new_path.strip_prefix(root).ok())
                    .map(|rel| {
                        RelPath::new(rel, PathStyle::local())
                            .map(|r| r.into_owned().into())
                            .unwrap_or_else(|_| {
                                RelPath::new(Path::new(MultiBuffer::DEFAULT_TITLE), PathStyle::Unix)
                                    .unwrap()
                                    .into_owned()
                                    .into()
                            })
                    })
                    .unwrap_or_else(|| {
                        new_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .and_then(|s| RelPath::new(Path::new(s), PathStyle::Unix).ok())
                            .map(|r| r.into_owned().into())
                            .unwrap_or_else(|| {
                                RelPath::new(Path::new(MultiBuffer::DEFAULT_TITLE), PathStyle::Unix)
                                    .unwrap()
                                    .into_owned()
                                    .into()
                            })
                    });

                Entry {
                    path_key: PathKey::with_sort_prefix(index as u64, display_rel),
                    old_buffer,
                    new_buffer,
                    diff,
                    last_settings,
                }
            },
        )
        .collect();
    Ok(entries)
}

fn entry_excerpt_ranges(
    entry: &Entry,
    filter: WhitespaceDiffFilter,
    cx: &App,
) -> Vec<std::ops::Range<language::Point>> {
    let snapshot = entry.new_buffer.read(cx).snapshot();
    let diff_snapshot = entry.diff.read(cx).snapshot(cx);
    diff_snapshot
        .view(filter)
        .hunks(&snapshot)
        .map(|hunk| hunk.buffer_range.to_point(&snapshot))
        .collect()
}

fn register_entry(
    multibuffer: &Entity<MultiBuffer>,
    entry: &Entry,
    context_lines: u32,
    cx: &mut Context<Workspace>,
) {
    let ranges = entry_excerpt_ranges(entry, WhitespaceDiffFilter::FollowSettings, cx);

    multibuffer.update(cx, |multibuffer, cx| {
        multibuffer.set_diff_for_path(entry.path_key.clone(), entry.diff.clone(), cx);
        multibuffer.set_excerpts_for_path(
            entry.path_key.clone(),
            entry.new_buffer.clone(),
            ranges,
            context_lines,
            cx,
        );
        multibuffer.add_diff(entry.diff.clone(), cx);
    });
}

fn common_prefix(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut iter = paths.iter();
    let mut prefix = iter.next()?.clone();

    for path in iter {
        while !path.starts_with(&prefix) {
            if !prefix.pop() {
                return Some(PathBuf::new());
            }
        }
    }

    Some(prefix)
}

impl MultiDiffView {
    pub fn open(
        diff_pairs: Vec<[String; 2]>,
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let project = workspace.project().clone();
        let workspace = workspace.weak_handle();
        let context_lines = multibuffer_context_lines(cx);

        window.spawn(cx, async move |cx| {
            let entries = load_entries(diff_pairs, &project, cx).await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let multibuffer = cx.new(|cx| {
                    let mut multibuffer = MultiBuffer::new(Capability::ReadWrite);
                    multibuffer.set_all_diff_hunks_expanded(cx);
                    multibuffer
                });

                let file_count = entries.len();
                for entry in &entries {
                    register_entry(&multibuffer, entry, context_lines, cx);
                }

                let workspace_handle = cx.entity();
                let diff_view = cx.new(|cx| {
                    Self::new(
                        multibuffer.clone(),
                        entries,
                        project.clone(),
                        file_count,
                        window,
                        workspace_handle,
                        cx,
                    )
                });

                let pane = workspace.active_pane();
                pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(diff_view.clone()), true, true, None, window, cx);
                });

                // Hide the left dock (file explorer) for a cleaner diff view
                workspace.left_dock().update(cx, |dock, cx| {
                    dock.set_open(false, window, cx);
                });

                diff_view
            })
        })
    }

    fn new(
        multibuffer: Entity<MultiBuffer>,
        entries: Vec<Entry>,
        project: Entity<Project>,
        file_count: usize,
        window: &mut Window,
        workspace: Entity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer.clone(),
                project.clone(),
                workspace,
                window,
                cx,
            );
            editor.set_diff_hunk_renderer(Some(Arc::new(HiddenUnstagedDiffHunkRenderer)), cx);
            editor
        });

        let editor_event_subscription = cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
            if event == &(EditorEvent::SelectionsChanged { local: true }) {
                cx.emit(event.clone())
            }
        });

        // The buffers' languages may load after the diff was built, e.g. when
        // opening the view on startup via `zed --diff`. Propagate them from rhs
        // to the corresponding lhs buffers when they change.
        let buffer_language_subscription =
            cx.subscribe(&multibuffer, |_, multibuffer, event, cx| {
                let &multi_buffer::Event::LanguageChanged(buffer_id, _) = event else {
                    return;
                };
                let Some(rhs_buffer) = multibuffer.read(cx).buffer(buffer_id) else {
                    return;
                };
                let Some(diff) = multibuffer.read(cx).diff_for(buffer_id) else {
                    return;
                };

                let language = rhs_buffer.read(cx).language().cloned();
                let lhs_buffer = diff.read(cx).base_text_buffer().clone();

                lhs_buffer.update(cx, |lhs_buffer, cx| {
                    lhs_buffer.set_language_async(language, cx);
                });
            });

        let editor_subscription = cx.observe(&editor, |this, _, cx| {
            this.recalculate_entries_for_current_settings(cx);
        });
        let settings_subscription = git_ui_core::observe_settings_after_buffers(cx, |this, cx| {
            this.recalculate_entries_for_current_settings(cx);
        });

        let mut this = Self {
            editor,
            entries,
            file_count,
            _editor_event_subscription: editor_event_subscription,
            _buffer_language_subscription: buffer_language_subscription,
            _settings_subscription: Subscription::join(settings_subscription, editor_subscription),
            _recalculate_task: Task::ready(()),
        };
        this.recalculate_entries_for_current_settings(cx);
        this
    }

    fn recalculate_entries_for_current_settings(&mut self, cx: &mut Context<Self>) {
        let filter = self.editor.read(cx).whitespace_diff_filter();
        let entries_to_update = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                DiffSettings::for_buffer(entry.new_buffer.read(cx), filter, cx)
                    != entry.last_settings
            })
            .map(|(index, entry)| (index, entry.clone()))
            .collect::<Vec<_>>();
        if entries_to_update.is_empty() {
            return;
        }
        self._recalculate_task = cx.spawn(async move |diff_view, cx| {
            let context_lines = cx.update(|cx| multibuffer_context_lines(cx));
            for (index, entry) in entries_to_update {
                // Settings are read again whenever a recalculation lands, so a change made while it
                // ran still wins, even one back to the settings this view last showed, which starts
                // no recalculation of its own.
                let mut started_for = None;
                let settings = loop {
                    let Ok(next) = diff_view.update(cx, |diff_view, cx| {
                        let filter = diff_view.editor.read(cx).whitespace_diff_filter();
                        let settings =
                            DiffSettings::for_buffer(entry.new_buffer.read(cx), filter, cx);
                        if started_for == Some(settings) {
                            return ControlFlow::Break(settings);
                        }
                        started_for = Some(settings);
                        let old_text = entry.old_buffer.read(cx).text();
                        let new_text = entry.new_buffer.read(cx).snapshot().text;
                        ControlFlow::Continue(entry.diff.update(cx, |diff, cx| {
                            diff.set_base_text(Some(old_text.into()), new_text, cx)
                        }))
                    }) else {
                        return;
                    };
                    match next {
                        ControlFlow::Continue(task) => task.await,
                        ControlFlow::Break(settings) => break settings,
                    }
                };
                let Ok(()) = diff_view.update(cx, |diff_view, cx| {
                    let ranges = entry_excerpt_ranges(
                        &entry,
                        diff_view.editor.read(cx).whitespace_diff_filter(),
                        cx,
                    );
                    // The excerpts hold the file's buffer in this view's Save, so a file with
                    // unsaved edits keeps its rows while the view shows none of its changes.
                    if !ranges.is_empty() || !entry.new_buffer.read(cx).is_dirty() {
                        diff_view.editor.update(cx, |editor, cx| {
                            editor.update_excerpts_for_path(
                                entry.path_key.clone(),
                                entry.new_buffer.clone(),
                                ranges,
                                context_lines,
                                entry.diff.clone(),
                                cx,
                            );
                        });
                    }
                    // The entries are fixed when the view opens, so the index
                    // still names this entry.
                    if let Some(loaded_entry) = diff_view
                        .entries
                        .get_mut(index)
                        .filter(|candidate| candidate.diff.entity_id() == entry.diff.entity_id())
                    {
                        loaded_entry.last_settings = settings;
                    }
                    cx.notify();
                }) else {
                    break;
                };
            }
        });
    }

    fn title(&self) -> SharedString {
        let suffix = if self.file_count == 1 {
            "1 file".to_string()
        } else {
            format!("{} files", self.file_count)
        };
        format!("Diff ({suffix})").into()
    }
}

impl EventEmitter<EditorEvent> for MultiDiffView {}

impl Focusable for MultiDiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for MultiDiffView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<ui::SharedString> {
        Some(self.title())
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.title()
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Diff View Opened")
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else {
            self.editor.act_as_type(type_id, cx)
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.editor.read(cx).active_project_path(cx)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, _| {
                editor.set_nav_history(Some(nav_history));
            });
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }

    fn breadcrumb_location(&self, _: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::PrimaryLeft
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        self.editor.breadcrumbs(cx)
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }

    fn can_save(&self, cx: &App) -> bool {
        self.editor.read(cx).can_save(cx)
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Task<Result<()>> {
        self.editor
            .update(cx, |editor, cx| editor.save(options, project, window, cx))
    }
}

impl Render for MultiDiffView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hides_every_change = self
            .editor
            .read(cx)
            .rhs_editor()
            .read(cx)
            .buffer()
            .read(cx)
            .hides_every_change(cx);
        if hides_every_change {
            return crate::hidden_whitespace_notice(&self.editor, cx)
                .bg(cx.theme().colors().editor_background)
                .size_full()
                .into_any_element();
        }
        self.editor.clone().into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::BorrowAppContext;
    use gpui::{TestAppContext, VisualContext, VisualTestContext};
    use language::{Language, LanguageConfig, language_settings::WhitespaceDiffMode};
    use project::{FakeFs, Project};
    use settings::{DiffViewStyle, SettingsStore};
    use util::path;
    use workspace::MultiWorkspace;

    async fn test_init(
        cx: &mut TestAppContext,
        diff_style: DiffViewStyle,
    ) -> Entity<MultiDiffView> {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(diff_style);
                });
            });
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old": {
                    "file.rs": "fn main() {}\n",
                    "old_file.rs": "pub const BAR: usize = 0;\n",
                },
                "new": {
                    "file.rs": "fn main() { unimplemented!() }\n",
                    "new_file.rs": "pub fn foo() {}\n",
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                MultiDiffView::open(
                    vec![
                        [
                            path!("/test/old/file.rs").into(),
                            path!("/test/new/file.rs").into(),
                        ],
                        [
                            path!("/test/old/old_file.rs").into(),
                            path!("/test/new/old_file.rs").into(),
                        ],
                        [
                            path!("/test/old/new_file.rs").into(),
                            path!("/test/new/new_file.rs").into(),
                        ],
                    ],
                    workspace,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();

        cx.run_until_parked();

        diff_view
    }

    /// A file whose every change the whitespace mode hides has no excerpts. A mode chosen in the
    /// view afterwards must still reach its diff when a project setting keeps whitespace hidden,
    /// and bring the file back with excerpts for only the hunks that mode shows.
    #[gpui::test]
    async fn test_hidden_file_follows_a_later_whitespace_mode(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        // Trim hides the re-indented first line and shows the spacing change inside the last line;
        // Ignore hides both. The filler keeps the two lines in separate excerpts.
        let filler = "// filler\n".repeat(8);
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                ".zed": { "settings.json": r#"{"whitespace_diff_mode": "ignore_whitespace"}"# },
                "old": { "spacing.rs": format!("fn foo() {{}}\n{filler}let a = 1;\n") },
                "new": { "spacing.rs": format!("    fn foo() {{}}\n{filler}let  a = 1;\n") },
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                MultiDiffView::open(
                    vec![[
                        path!("/test/old/spacing.rs").into(),
                        path!("/test/new/spacing.rs").into(),
                    ]],
                    workspace,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let set_mode = |mode: WhitespaceDiffMode, cx: &mut VisualTestContext| {
            diff_view.update(cx, |view, cx| {
                view.editor.update(cx, |editor, cx| {
                    editor.set_whitespace_diff_mode(mode, cx);
                });
            });
            cx.run_until_parked();
        };
        let shown_text = |cx: &mut VisualTestContext| {
            diff_view.read_with(cx, |view, cx| {
                view.editor
                    .read(cx)
                    .rhs_editor()
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text()
            })
        };

        let assert_trim_shown = |cx: &mut VisualTestContext| {
            let text = shown_text(cx);
            assert!(
                text.contains("let  a = 1;"),
                "the spacing change Trim shows is back: {text:?}"
            );
            assert!(
                !text.contains("fn foo() {}"),
                "the re-indented line Trim hides gets no excerpt: {text:?}"
            );
        };

        assert_eq!(shown_text(cx), "", "the project setting hides the file");
        set_mode(WhitespaceDiffMode::TrimWhitespace, cx);
        assert_trim_shown(cx);

        set_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
        assert_eq!(shown_text(cx), "", "Ignore hides every change in the file");
        set_mode(WhitespaceDiffMode::TrimWhitespace, cx);
        assert_trim_shown(cx);
    }

    /// A multi-file diff whose whitespace mode hides every change must say so and offer Show All
    /// Changes, reachable with the default keymap's Tab and pressed with Enter, rather than a blank
    /// pane.
    #[gpui::test]
    async fn test_hidden_changes_notice_shows_all_changes_from_the_keyboard(
        cx: &mut TestAppContext,
    ) {
        use gpui::{KeyUpEvent, Keystroke};

        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            let key_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(key_bindings);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(WhitespaceDiffMode::IgnoreWhitespace);
                });
            });
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old": { "ws.rs": "fn foo() {}\n" },
                "new": { "ws.rs": "    fn foo() {}\n" },
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                MultiDiffView::open(
                    vec![[
                        path!("/test/old/ws.rs").into(),
                        path!("/test/new/ws.rs").into(),
                    ]],
                    workspace,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        cx.focus(&diff_view);

        let shown_text = |cx: &mut VisualTestContext| {
            diff_view.read_with(cx, |view, cx| {
                view.editor
                    .read(cx)
                    .rhs_editor()
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text()
            })
        };
        let view_focused = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| diff_view.read(cx).focus_handle(cx).is_focused(window))
        };
        assert_eq!(shown_text(cx), "", "the only change is hidden whitespace");
        assert!(
            view_focused(cx),
            "the hidden-changes notice holds the tab's focus"
        );

        cx.simulate_keystrokes("tab");
        assert!(!view_focused(cx), "Tab moves focus to Show All Changes");
        cx.simulate_keystrokes("enter");
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        cx.run_until_parked();
        assert!(
            shown_text(cx).contains("    fn foo() {}"),
            "Enter on Show All Changes shows the change: {:?}",
            shown_text(cx)
        );
        assert!(view_focused(cx), "focus lands in the editor showing it");
    }

    /// A whitespace setting changed and then changed back while the view recalculates for the first
    /// change must leave the view showing the setting it ended on, at whichever step of that
    /// recalculation the change back comes, and must keep following later changes.
    #[gpui::test]
    async fn test_whitespace_setting_changed_back_during_recalculation(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old": { "ws.rs": "fn foo() {}\n" },
                "new": { "ws.rs": "    fn foo() {}\n" },
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                MultiDiffView::open(
                    vec![[
                        path!("/test/old/ws.rs").into(),
                        path!("/test/new/ws.rs").into(),
                    ]],
                    workspace,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let set_mode = |mode: WhitespaceDiffMode, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.project.all_languages.defaults.whitespace_diff_mode = Some(mode);
                    });
                });
            });
        };
        let shown_text = |cx: &mut VisualTestContext| {
            diff_view.read_with(cx, |view, cx| {
                view.editor
                    .read(cx)
                    .rhs_editor()
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text()
            })
        };
        assert!(
            shown_text(cx).contains("    fn foo() {}"),
            "Show All shows the re-indented line: {:?}",
            shown_text(cx)
        );

        // The view keeps no record of a running recalculation, so the change back comes after each
        // count of scheduler steps up to well past the steps one recalculation of this file takes.
        for steps in 0..32 {
            set_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
            for _ in 0..steps {
                cx.executor().tick();
            }
            set_mode(WhitespaceDiffMode::None, cx);
            cx.run_until_parked();

            assert!(
                shown_text(cx).contains("    fn foo() {}"),
                "changed back {steps} steps into the recalculation, the view shows \
                 the Show All setting it ended on: {:?}",
                shown_text(cx)
            );
            diff_view.read_with(cx, |view, cx| {
                let entry = view.entries.first().expect("the view has one file");
                assert_eq!(
                    entry.diff.read(cx).snapshot(cx).whitespace_diff_mode(),
                    WhitespaceDiffMode::None,
                    "changed back {steps} steps into the recalculation, the diff holds \
                     the Show All setting it ended on"
                );
            });
            set_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
            cx.run_until_parked();
            assert_eq!(
                shown_text(cx),
                "",
                "after changing back {steps} steps into the recalculation, a later \
                 Ignore still hides the re-indented line"
            );
            set_mode(WhitespaceDiffMode::None, cx);
            cx.run_until_parked();
        }
    }

    /// A file with unsaved edits whose changes a later whitespace mode hides
    /// must still be written by the view's Save.
    #[gpui::test]
    async fn test_save_writes_a_file_whose_changes_a_later_mode_hides(cx: &mut TestAppContext) {
        use workspace::SaveIntent;

        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old": { "ws.rs": "fn foo() {}\n" },
                "new": { "ws.rs": "    fn foo() {}\n" },
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                MultiDiffView::open(
                    vec![[
                        path!("/test/old/ws.rs").into(),
                        path!("/test/new/ws.rs").into(),
                    ]],
                    workspace,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let buffer = diff_view.read_with(cx, |view, _| {
            view.entries
                .first()
                .expect("the view has one file")
                .new_buffer
                .clone()
        });
        buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
        cx.run_until_parked();
        assert!(
            diff_view.read_with(cx, |view, cx| view
                .editor
                .read(cx)
                .rhs_editor()
                .read(cx)
                .text(cx)
                .contains("     fn foo() {}")),
            "the view shows the unsaved edit"
        );
        diff_view.update(cx, |view, cx| {
            view.editor.update(cx, |editor, cx| {
                editor.set_whitespace_diff_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
            });
        });
        cx.run_until_parked();

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            String::from_utf8(fs.read_file_sync(path!("/test/new/ws.rs")).unwrap()).unwrap(),
            "     fn foo() {}\n",
            "Save did not write the unsaved edit"
        );
    }

    #[gpui::test]
    async fn test_unified_diff_view(cx: &mut TestAppContext) {
        let diff_view = test_init(cx, DiffViewStyle::Unified).await;

        // Language detection completes only after the diff view was created,
        // as happens on startup with `zed -n --diff old new`.
        let language = Arc::new(Language::new(
            LanguageConfig {
                name: "Rust".into(),
                ..LanguageConfig::default()
            },
            None,
        ));

        diff_view.update(cx, |diff_view, cx| {
            diff_view.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |rhs_editor, cx| {
                    rhs_editor.buffer().update(cx, |multibuffer, cx| {
                        multibuffer.for_each_buffer(&mut |buffer| {
                            buffer.update(cx, |buffer, cx| {
                                buffer.set_language(Some(language.clone()), cx);
                            })
                        });
                    });
                });
            });
        });

        cx.run_until_parked();

        diff_view.read_with(cx, |diff_view, cx| {
            let rhs_editor = diff_view.editor.read(cx).rhs_editor().clone();
            let multibuffer = rhs_editor.read(cx).buffer().read(cx);

            multibuffer.for_each_buffer(&mut |buffer| {
                let diff = multibuffer
                    .diff_for(buffer.read(cx).remote_id())
                    .expect("should have diff for each buffer");

                let language = diff
                    .read(cx)
                    .base_text_buffer()
                    .read(cx)
                    .language()
                    .map(|language| language.name());

                assert_eq!(language, Some("Rust".into()));
            });
        });
    }

    #[gpui::test]
    async fn test_split_diff_view(cx: &mut TestAppContext) {
        let diff_view = test_init(cx, DiffViewStyle::Split).await;

        // Language detection completes only after the diff view was created,
        // as happens on startup with `zed -n --diff old new`.
        let language = Arc::new(Language::new(
            LanguageConfig {
                name: "Rust".into(),
                ..LanguageConfig::default()
            },
            None,
        ));

        diff_view.update(cx, |diff_view, cx| {
            diff_view.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |rhs_editor, cx| {
                    rhs_editor.buffer().update(cx, |multibuffer, cx| {
                        multibuffer.for_each_buffer(&mut |buffer| {
                            buffer.update(cx, |buffer, cx| {
                                buffer.set_language(Some(language.clone()), cx);
                            })
                        });
                    });
                });
            });
        });

        cx.run_until_parked();

        diff_view.read_with(cx, |diff_view, cx| {
            let lhs_editor = diff_view
                .editor
                .read(cx)
                .lhs_editor()
                .expect("diff view should be split")
                .clone();

            lhs_editor
                .read(cx)
                .buffer()
                .read(cx)
                .for_each_buffer(&mut |buffer| {
                    let lhs_language = buffer.read(cx).language().map(|language| language.name());
                    assert_eq!(lhs_language, Some("Rust".into()));
                });
        });
    }
}
