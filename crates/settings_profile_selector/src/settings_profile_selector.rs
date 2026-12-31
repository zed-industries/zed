use fuzzy::{StringMatch, StringMatchCandidate, match_strings_sync};
use gpui::{
    Action, AnyElement, App, Context, DismissEvent, Entity, EventEmitter, Focusable, Render, Task,
    WeakEntity, Window,
};
use picker::{Picker, PickerDelegate, TogglePreview};
use settings::{ActiveSettingsProfileName, SettingsStore};
use ui::{Button, Color, HighlightedLabel, KeyBinding, ListItem, ListItemSpacing, prelude::*};
use workspace::{DismissDecision, ModalView, MultiWorkspace, MultiWorkspaceEvent, Workspace};

pub fn init(cx: &mut App) {
    cx.on_action(|_: &zed_actions::settings_profile_selector::Toggle, cx| {
        workspace::with_active_or_new_workspace(cx, |workspace, window, cx| {
            toggle_settings_profile_selector(workspace, window, cx);
        });
    });
}

fn toggle_settings_profile_selector(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let owner = cx.weak_entity();
    let workspace_id = owner.entity_id();
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = SettingsProfileSelectorDelegate::new(owner, cx);
        // A new window can open the selector before its MultiWorkspace is attached.
        cx.defer_in(window, move |selector, window, cx| {
            let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() else {
                return;
            };
            selector._subscriptions.push(cx.subscribe(
                &multi_workspace,
                move |this, multi_workspace, event, cx| match event {
                    MultiWorkspaceEvent::WorkspaceRemoved(id) if *id == workspace_id => {
                        this.disable_preview(cx);
                    }
                    MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }
                        if multi_workspace.read(cx).workspace().entity_id() != workspace_id =>
                    {
                        cx.emit(DismissEvent);
                    }
                    _ => {}
                },
            ));
        });
        SettingsProfileSelector::new(delegate, window, cx)
    });
}

pub struct SettingsProfileSelector {
    picker: Entity<Picker<SettingsProfileSelectorDelegate>>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl ModalView for SettingsProfileSelector {
    fn on_before_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) -> DismissDecision {
        self.disable_preview(cx);
        DismissDecision::Dismiss(true)
    }
}

impl EventEmitter<DismissEvent> for SettingsProfileSelector {}

impl Focusable for SettingsProfileSelector {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for SettingsProfileSelector {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .capture_action(cx.listener(|this, _: &picker::TogglePreview, window, cx| {
                this.picker.update(cx, |picker, cx| {
                    picker.delegate.toggle_preview(window, cx);
                });
            }))
            .child(self.picker.clone())
    }
}

impl SettingsProfileSelector {
    pub fn new(
        delegate: SettingsProfileSelectorDelegate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let picker =
            cx.new(|cx| Picker::uniform_list(delegate, window, cx).initial_width(rems(22.)));
        // A retained workspace can keep the selector alive after its window closes.
        let window_id = window.window_handle().window_id();
        let selector = cx.weak_entity();
        let window_closed = cx.on_window_closed(move |cx, closed_id| {
            if closed_id == window_id
                && let Some(selector) = selector.upgrade()
            {
                selector.update(cx, |selector, cx| selector.disable_preview(cx));
            }
        });
        cx.on_release(Self::disable_preview).detach();
        Self {
            picker,
            _subscriptions: vec![window_closed],
        }
    }

    fn disable_preview(&mut self, cx: &mut App) {
        self.picker.update(cx, |picker, cx| {
            picker.cancel_pending_confirmation();
            picker.delegate.dismiss_pending = false;
            picker.delegate.disable_preview(cx);
        });
    }
}

pub struct SettingsProfileSelectorDelegate {
    matches: Vec<StringMatch>,
    profile_names: Vec<SettingsProfile>,
    candidates: Vec<StringMatchCandidate>,
    selected_index: usize,
    preview_enabled: bool,
    dismiss_pending: bool,
    selector: WeakEntity<SettingsProfileSelector>,
    owner: WeakEntity<Workspace>,
}

impl SettingsProfileSelectorDelegate {
    fn new(owner: WeakEntity<Workspace>, cx: &mut Context<SettingsProfileSelector>) -> Self {
        let settings_store = cx.global::<SettingsStore>();
        let mut profile_names: Vec<SettingsProfile> = settings_store
            .configured_settings_profiles()
            .map(|name| SettingsProfile::Named(name.to_string()))
            .collect();
        profile_names.insert(0, SettingsProfile::Disabled);

        let candidates = profile_names
            .iter()
            .enumerate()
            .map(|(id, profile_name)| StringMatchCandidate::new(id, &display_name(profile_name)))
            .collect::<Vec<_>>();
        let active = cx
            .try_global::<ActiveSettingsProfileName>()
            .map(|name| name.0.as_str());
        let selected_index = profile_names
            .iter()
            .position(|profile| profile.name() == active)
            .unwrap_or(0);

        Self {
            matches: Vec::new(),
            profile_names,
            candidates,
            selected_index,
            preview_enabled: false,
            dismiss_pending: false,
            selector: cx.weak_entity(),
            owner,
        }
    }

    fn selected_profile_name(&self) -> Option<&SettingsProfile> {
        let selected_match = self.matches.get(self.selected_index)?;
        self.profile_names.get(selected_match.candidate_id)
    }

    // A stashed picker can still receive queued actions and mouse events from its last frame.
    fn is_active(&self, window: &Window, cx: &App) -> bool {
        Workspace::for_window(window, cx)
            .is_some_and(|workspace| workspace.entity_id() == self.owner.entity_id())
            && self.is_open(cx)
    }

    fn is_open(&self, cx: &App) -> bool {
        !self.dismiss_pending
            && self
                .owner
                .upgrade()
                .and_then(|workspace| {
                    workspace
                        .read(cx)
                        .active_modal::<SettingsProfileSelector>(cx)
                })
                .is_some_and(|selector| selector.entity_id() == self.selector.entity_id())
    }

    fn update_preview(&self, cx: &mut App) {
        let selector = self.selector.entity_id();
        let profile = self
            .selected_profile_name()
            .filter(|profile| self.preview_enabled && profile.is_configured(cx));
        if let Some(profile) = profile {
            SettingsStore::preview_profile(selector, profile.clone().into_active_name(), cx);
        } else {
            SettingsStore::dismiss_profile_preview(selector, cx);
        }
    }

    fn toggle_preview(&mut self, window: &Window, cx: &mut Context<Picker<Self>>) {
        if !self.is_active(window, cx) {
            return;
        }
        self.preview_enabled = !self.preview_enabled;
        self.update_preview(cx);
        cx.notify();
    }

    fn disable_preview(&mut self, cx: &mut App) {
        if self.preview_enabled {
            self.preview_enabled = false;
            self.update_preview(cx);
        }
    }
}

impl PickerDelegate for SettingsProfileSelectorDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "settings profile selector"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> std::sync::Arc<str> {
        "Select a settings profile...".into()
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn match_id(&self, ix: usize) -> Option<usize> {
        self.matches.get(ix).map(|mat| mat.candidate_id)
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Picker<SettingsProfileSelectorDelegate>>,
    ) {
        if self.is_active(window, cx) {
            self.selected_index = ix;
            if self.preview_enabled {
                self.update_preview(cx);
            }
        }
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<SettingsProfileSelectorDelegate>>,
    ) -> Task<()> {
        // Match the small list of profile names before another selector can confirm.
        self.matches = match_strings_sync(
            &self.candidates,
            &query,
            false,
            true,
            100,
            &Default::default(),
        );
        self.selected_index = self
            .selected_index
            .min(self.matches.len().saturating_sub(1));
        if self.preview_enabled && self.is_active(window, cx) {
            self.update_preview(cx);
        }
        Task::ready(())
    }

    fn confirm(
        &mut self,
        _: bool,
        window: &mut Window,
        cx: &mut Context<Picker<SettingsProfileSelectorDelegate>>,
    ) {
        if !self.is_active(window, cx) {
            return;
        }
        let Some(profile_name) = self.selected_profile_name().cloned() else {
            return;
        };
        if profile_name.is_configured(cx) {
            self.preview_enabled = false;
            SettingsStore::confirm_profile(profile_name.into_active_name(), cx);
        }
        self.dismissed(window, cx);
    }

    fn dismissed(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Picker<SettingsProfileSelectorDelegate>>,
    ) {
        if self.is_open(cx) {
            // The modal stays active until the queued dismissal is processed.
            self.dismiss_pending = true;
            self.selector.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
        }
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Button::new("settings-profile-preview", "Preview")
                        .when(self.preview_enabled, |button| button.color(Color::Accent))
                        .key_binding(
                            KeyBinding::for_action(&TogglePreview, cx).size(rems_from_px(12_f32)),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(picker::TogglePreview.boxed_clone(), cx);
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let mat = &self.matches.get(ix)?;
        let profile_name = &self.profile_names.get(mat.candidate_id)?;

        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(HighlightedLabel::new(
                    display_name(profile_name),
                    mat.positions.clone(),
                )),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SettingsProfile {
    Disabled,
    Named(String),
}

impl SettingsProfile {
    fn is_configured(&self, cx: &App) -> bool {
        self.name().is_none_or(|name| {
            cx.global::<SettingsStore>()
                .configured_settings_profiles()
                .any(|configured| configured == name)
        })
    }

    fn into_active_name(self) -> Option<ActiveSettingsProfileName> {
        match self {
            Self::Disabled => None,
            Self::Named(name) => Some(ActiveSettingsProfileName(name)),
        }
    }

    fn name(&self) -> Option<&str> {
        match self {
            Self::Disabled => None,
            Self::Named(name) => Some(name),
        }
    }
}

fn display_name(profile: &SettingsProfile) -> String {
    profile.name().unwrap_or("Disabled").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal, VisualTestContext};
    use menu::{Cancel, Confirm, SelectNext};
    use project::{FakeFs, Fs, Project};
    use serde_json::json;
    use settings::Settings;
    use theme_settings::ThemeSettings;
    use zed_actions::settings_profile_selector;

    fn active_profile(cx: &App) -> SettingsProfile {
        cx.try_global::<ActiveSettingsProfileName>()
            .map(|name| SettingsProfile::Named(name.0.clone()))
            .unwrap_or(SettingsProfile::Disabled)
    }

    async fn init_test(
        user_settings_json: serde_json::Value,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        cx.update(|cx| {
            <dyn Fs>::set_global(FakeFs::new(cx.background_executor().clone()), cx);
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            super::init(cx);
            editor::init(cx);
        });

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(&user_settings_json.to_string(), cx)
                    .unwrap();
            });
        });

        cx.read(|cx| assert!(!cx.has_global::<ActiveSettingsProfileName>()));
        add_test_window(cx).await
    }

    async fn add_test_window(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, ["/test".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let cx = VisualTestContext::from_window(*window, cx).into_mut();
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        (workspace, cx)
    }

    #[track_caller]
    fn active_settings_profile_picker(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<Picker<SettingsProfileSelectorDelegate>> {
        workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<SettingsProfileSelector>(cx)
                .expect("settings profile selector is not open")
                .read(cx)
                .picker
                .clone()
        })
    }

    #[gpui::test]
    async fn test_settings_profile_selector_state(cx: &mut TestAppContext) {
        let classroom_and_streaming_profile_name = "Classroom / Streaming".to_string();
        let demo_videos_profile_name = "Demo Videos".to_string();

        let user_settings_json = json!({
            "buffer_font_size": 10.0,
            "profiles": {
                classroom_and_streaming_profile_name.clone(): {
                    "settings": {
                        "buffer_font_size": 20.0,
                    }
                },
                demo_videos_profile_name.clone(): {
                    "settings": {
                        "buffer_font_size": 15.0
                    }
                }
            }
        });
        let (workspace, cx) = init_test(user_settings_json, cx).await;

        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);

        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.delegate.matches.len(), 3);
            assert_eq!(
                picker.delegate.matches[0].string,
                display_name(&SettingsProfile::Disabled)
            );
            assert_eq!(
                picker.delegate.matches[1].string,
                classroom_and_streaming_profile_name
            );
            assert_eq!(picker.delegate.matches[2].string, demo_videos_profile_name);
            assert_eq!(picker.delegate.matches.get(3), None);

            assert_eq!(picker.delegate.selected_index, 0);

            assert_eq!(cx.try_global::<ActiveSettingsProfileName>(), None);
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(10.0));
        });

        cx.dispatch_action(SelectNext);
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.delegate.selected_index, 1);
            assert_eq!(cx.try_global::<ActiveSettingsProfileName>(), None);
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(10.0));
        });
        cx.dispatch_action(Cancel);

        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("Demo Videos", window, cx)
        });
        cx.run_until_parked();
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.delegate.matches.len(), 1);
            assert_eq!(picker.delegate.matches[0].string, demo_videos_profile_name);
            assert_eq!(cx.try_global::<ActiveSettingsProfileName>(), None);
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(10.0));
        });
        cx.dispatch_action(Confirm);
        cx.update(|_, cx| {
            assert_eq!(
                cx.try_global::<ActiveSettingsProfileName>()
                    .map(|name| name.0.as_str()),
                Some(demo_videos_profile_name.as_str())
            );
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(15.0));
        });

        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.selected_index, 2)
        });
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("zzzzzz", window, cx)
        });
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| assert!(picker.delegate.matches.is_empty()));
        cx.dispatch_action(Confirm);
        active_settings_profile_picker(&workspace, cx);
        cx.update(|_, cx| {
            assert_eq!(
                cx.try_global::<ActiveSettingsProfileName>()
                    .map(|name| name.0.as_str()),
                Some(demo_videos_profile_name.as_str())
            );
        });

        picker.update_in(cx, |picker, window, cx| picker.set_query("", window, cx));
        cx.run_until_parked();
        cx.dispatch_action(Confirm);
        cx.update(|_, cx| {
            assert_eq!(cx.try_global::<ActiveSettingsProfileName>(), None);
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(10.0));
        });
    }

    #[gpui::test]
    async fn test_preview_keeps_runnables_on_committed_profile(cx: &mut TestAppContext) {
        use editor::EditorSettings;
        use project::project_settings::ProjectSettings;

        let (_, cx) = init_test(
            json!({
                "gutter": {"runnables": false, "line_numbers": true},
                "lsp": {"rust-analyzer": {"enable_lsp_tasks": true}},
                "profiles": {"Work": {"settings": {
                    "gutter": {"runnables": true, "line_numbers": false},
                    "lsp": {"rust-analyzer": {"enable_lsp_tasks": false}}
                }}}
            }),
            cx,
        )
        .await;
        let lsp_tasks_enabled = |cx: &App| {
            ProjectSettings::get_global(cx)
                .lsp
                .get(&"rust-analyzer".into())
                .is_none_or(|settings| settings.enable_lsp_tasks)
        };
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(picker::TogglePreview);
        cx.read(|cx| {
            let gutter = &EditorSettings::get_global(cx).gutter;
            assert!(!gutter.line_numbers);
            assert!(lsp_tasks_enabled(cx));
            assert!(!gutter.runnables);
        });
        cx.dispatch_action(Confirm);
        cx.read(|cx| {
            assert!(EditorSettings::get_global(cx).gutter.runnables);
            assert!(!lsp_tasks_enabled(cx));
        });
    }

    #[gpui::test]
    async fn test_preview_preserves_editor_toggles(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(
            json!({
                "toolbar": {"breadcrumbs": true},
                "minimap": {"show": "never"},
                "profiles": {
                    "W": {"settings": {"toolbar": {"breadcrumbs": false}, "minimap": {"show": "always"}}},
                    "Work": {"settings": {}}
                }
            }),
            cx,
        )
        .await;
        let editor = workspace
            .update_in(cx, editor::Editor::new_in_workspace)
            .await
            .unwrap();
        cx.dispatch_action(editor::actions::ToggleBreadcrumb);
        cx.dispatch_action(editor::actions::ToggleMinimap);
        let assert_toggles = |cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                assert!(!editor.breadcrumbs_visible());
                assert!(editor.minimap().is_some());
            });
        };
        assert_toggles(cx);
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(picker::TogglePreview);
        cx.dispatch_action(workspace::SendKeystrokes("w o".into()));
        cx.read(|cx| assert_eq!(active_profile(cx).name(), Some("Work")));
        cx.dispatch_action(Cancel);
        assert_toggles(cx);

        let other = workspace
            .update_in(cx, editor::Editor::new_in_workspace)
            .await
            .unwrap();
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(picker::TogglePreview);
        cx.dispatch_action(workspace::SendKeystrokes("w".into()));
        cx.read(|cx| assert_eq!(active_profile(cx).name(), Some("W")));
        other.read_with(cx, |editor, _| {
            assert!(!editor.breadcrumbs_visible());
            assert!(editor.minimap().is_some());
        });
        cx.dispatch_action(Cancel);
        assert_toggles(cx);
        other.read_with(cx, |editor, _| {
            assert!(editor.breadcrumbs_visible());
            assert!(editor.minimap().is_none());
        });
    }

    #[gpui::test]
    async fn test_editor_toggles_during_preview(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, cx) = init_test(
            json!({
                "toolbar": {"breadcrumbs": true},
                "minimap": {"show": "never"},
                "profiles": {"W": {"settings": {
                    "toolbar": {"breadcrumbs": false},
                    "minimap": {"show": "always"}
                }}}
            }),
            cx,
        )
        .await;
        let (workspace, second) = add_test_window(&mut other_app).await;
        let editor = workspace
            .update_in(second, editor::Editor::new_in_workspace)
            .await
            .unwrap();
        let toggle = |second: &mut VisualTestContext| {
            second.dispatch_action(editor::actions::ToggleBreadcrumb);
            second.dispatch_action(editor::actions::ToggleMinimap);
        };
        let visibility = |second: &mut VisualTestContext| {
            editor.read_with(second, |editor, _| {
                (editor.breadcrumbs_visible(), editor.minimap().is_some())
            })
        };
        toggle(second);
        assert_eq!(visibility(second), (false, true));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        for confirm in [false, true] {
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(SelectNext);
            cx.dispatch_action(picker::TogglePreview);
            assert_profile(cx, Some("W"), true);
            toggle(second);
            assert_eq!(visibility(second), (true, false));
            if confirm {
                cx.dispatch_action(Confirm);
                assert_profile(cx, Some("W"), false);
                assert_eq!(visibility(second), (true, false));
            } else {
                toggle(second);
                cx.dispatch_action(Cancel);
                assert_eq!(visibility(second), (false, true));
            }
        }

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(picker::TogglePreview);
        assert_profile(cx, None, true);
        let log_editor = workspace
            .update_in(second, editor::Editor::new_in_workspace)
            .await
            .unwrap();
        log_editor.update_in(second, |editor, window, cx| {
            editor.hide_minimap_by_default(window, cx);
        });
        cx.dispatch_action(Cancel);
        assert_profile(cx, Some("W"), false);
        log_editor.read_with(second, |editor, _| assert!(editor.minimap().is_none()));
    }

    #[gpui::test]
    async fn test_editor_toggles_follow_confirmed_settings(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, cx) = init_test(
            json!({
                "gutter": {"line_numbers": true},
                "git": {"inline_blame": {"enabled": false}},
                "diagnostics": {"inline": {"enabled": false}},
                "code_lens": "off",
                "profiles": {"W": {"settings": {
                    "buffer_font_size": 21,
                    "gutter": {"line_numbers": false},
                    "git": {"inline_blame": {"enabled": true}},
                    "diagnostics": {"inline": {"enabled": true}},
                    "code_lens": "menu"
                }}}
            }),
            cx,
        )
        .await;
        let editor = workspace
            .update_in(cx, editor::Editor::new_in_workspace)
            .await
            .unwrap();
        let visibility = |cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, cx| {
                (
                    editor.line_numbers_enabled(cx),
                    editor.show_inline_diagnostics(),
                    editor.git_blame_inline_enabled(),
                    editor.code_lens_enabled(),
                )
            })
        };
        cx.dispatch_action(editor::actions::ToggleLineNumbers);
        cx.dispatch_action(editor::actions::ToggleInlineDiagnostics);
        cx.dispatch_action(editor::actions::ToggleGitBlameInline);
        cx.dispatch_action(editor::actions::ToggleCodeLens);
        let toggled = visibility(cx);
        assert_eq!(toggled, (false, true, true, true));

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(picker::TogglePreview);
        cx.dispatch_action(workspace::SendKeystrokes("w x".into()));
        assert!(cx.read(|cx| !cx.has_global::<ActiveSettingsProfileName>()));
        cx.dispatch_action(Cancel);
        assert_eq!(visibility(cx), toggled);

        let (second_workspace, second) = add_test_window(&mut other_app).await;
        let other = second_workspace
            .update_in(second, editor::Editor::new_in_workspace)
            .await
            .unwrap();
        other.read_with(second, |editor, cx| {
            assert!(!editor.line_numbers_enabled(cx));
            assert!(!editor.show_inline_diagnostics());
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        for before_preview in [false, true] {
            assert_eq!(visibility(cx).0, before_preview);
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(SelectNext);
            cx.dispatch_action(picker::TogglePreview);
            assert_profile(cx, Some("W"), true);
            assert_eq!(visibility(cx), toggled);
            second.dispatch_action(editor::actions::ToggleLineNumbers);
            assert!(visibility(cx).0);
            second.dispatch_action(editor::actions::ToggleLineNumbers);
            assert!(!visibility(cx).0);
            assert_profile(cx, Some("W"), true);
            cx.dispatch_action(Cancel);
            assert_profile(cx, None, false);
            assert_eq!(visibility(cx).0, before_preview);
            second.dispatch_action(editor::actions::ToggleLineNumbers);
        }

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(Confirm);
        assert_profile(cx, Some("W"), false);
        assert_eq!(visibility(cx), (false, true, true, false));
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(Confirm);
        assert_eq!(visibility(cx), (true, false, false, false));
    }

    #[gpui::test]
    async fn test_settings_profile_selector_preview(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(
            json!({
                "profiles": {
                    "Preview": {
                        "settings": {
                            "tabs": {"file_icons": true},
                            "disable_ai": true,
                            "edit_predictions": {"ollama": {"api_url": "http://preview.invalid"}}
                        }
                    }
                }
            }),
            cx,
        )
        .await;
        let prediction_url = |cx: &App| {
            cx.global::<SettingsStore>()
                .merged_settings()
                .project
                .all_languages
                .edit_predictions
                .as_ref()?
                .ollama
                .as_ref()?
                .api_url
                .clone()
        };
        let initial_url = cx.read(prediction_url);
        let assert_active = |cx: &mut VisualTestContext, expected| {
            cx.update(|_, cx| {
                assert_eq!(active_profile(cx).name(), expected);
            });
        };

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        assert_active(cx, None);
        cx.dispatch_action(picker::TogglePreview);
        assert_active(cx, Some("Preview"));
        cx.read(|cx| {
            assert!(workspace::item::ItemSettings::get_global(cx).file_icons);
            assert!(!project::DisableAiSettings::get_global(cx).disable_ai);
            assert_eq!(prediction_url(cx), initial_url);
        });
        cx.dispatch_action(picker::TogglePreview);
        assert_active(cx, None);
        cx.read(|cx| assert!(!workspace::item::ItemSettings::get_global(cx).file_icons));
        cx.dispatch_action(picker::TogglePreview);
        assert_active(cx, Some("Preview"));
        cx.run_until_parked();
        cx.simulate_click(gpui::point(px(5.), px(200.)), gpui::Modifiers::none());
        assert_active(cx, None);
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                workspace
                    .active_modal::<SettingsProfileSelector>(cx)
                    .is_none()
            );
        });

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(Confirm);
        assert_active(cx, Some("Preview"));
        cx.read(|cx| {
            assert!(project::DisableAiSettings::get_global(cx).disable_ai);
            assert_eq!(
                prediction_url(cx).as_deref(),
                Some("http://preview.invalid")
            );
        });

        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);
        cx.dispatch_action(picker::TogglePreview);
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("Disabled", window, cx);
        });
        cx.run_until_parked();
        assert_active(cx, None);
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("no matching profile", window, cx);
        });
        cx.run_until_parked();
        assert_active(cx, Some("Preview"));
        cx.dispatch_action(Cancel);
        assert_active(cx, Some("Preview"));
    }

    #[track_caller]
    fn assert_profile(cx: &mut VisualTestContext, name: Option<&str>, previewing: bool) {
        cx.read(|cx| {
            assert_eq!(active_profile(cx).name(), name);
            assert_eq!(
                cx.global::<SettingsStore>().is_previewing_profile(),
                previewing
            );
        });
    }

    #[gpui::test]
    async fn test_preview_across_windows(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, first) = init_test(
            json!({"profiles": {
                "Personal": {"settings": {}}, "Work": {"settings": {}}
            }}),
            cx,
        )
        .await;
        let (_, second) = add_test_window(&mut other_app).await;

        enum Dismissal {
            CancelFirst,
            CancelSecond,
            ConfirmSecond,
            SharePreview,
        }
        for dismissal in [
            Dismissal::CancelFirst,
            Dismissal::CancelSecond,
            Dismissal::ConfirmSecond,
            Dismissal::SharePreview,
        ] {
            first.update(|window, _| window.activate_window());
            first.run_until_parked();
            first.dispatch_action(settings_profile_selector::Toggle);
            first.dispatch_action(menu::SelectLast);
            first.dispatch_action(picker::TogglePreview);
            assert_profile(first, Some("Work"), true);

            second.update(|window, _| window.activate_window());
            second.run_until_parked();
            second.dispatch_action(settings_profile_selector::Toggle);
            second.dispatch_action(menu::SelectFirst);
            second.dispatch_action(picker::TogglePreview);
            assert_profile(second, None, true);

            match dismissal {
                Dismissal::CancelFirst => {
                    first.dispatch_action(Cancel);
                    assert_profile(second, None, true);
                    second.dispatch_action(Cancel);
                }
                Dismissal::CancelSecond => {
                    second.dispatch_action(Cancel);
                    assert_profile(first, Some("Work"), true);
                    first.dispatch_action(Cancel);
                }
                Dismissal::ConfirmSecond => {
                    second.dispatch_action(Confirm);
                    assert_profile(first, None, false);
                    first.dispatch_action(Cancel);
                }
                Dismissal::SharePreview => {
                    second.dispatch_action(SelectNext);
                    assert_profile(second, Some("Personal"), true);
                    first.update(|window, _| window.activate_window());
                    first.run_until_parked();
                    first.dispatch_action(menu::SelectPrevious);
                    second.dispatch_action(Cancel);
                    assert_profile(first, Some("Personal"), true);
                    first.dispatch_action(Cancel);
                }
            }
            assert_profile(first, None, false);
        }
    }

    #[gpui::test]
    async fn test_preview_profile_removed_from_settings(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let mut settings = json!({
            "buffer_font_size": 10,
            "profiles": {
                "Home": {"settings": {"buffer_font_size": 15}},
                "Work": {"settings": {"buffer_font_size": 20}},
                "Talk": {"settings": {"buffer_font_size": 30}}
            }
        });
        let (_, first) = init_test(settings.clone(), cx).await;
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(Confirm);
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, Some("Work"), true);

        let (_, second) = add_test_window(&mut other_app).await;
        second.run_until_parked();
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(SelectNext);
        second.dispatch_action(picker::TogglePreview);
        assert_profile(second, Some("Talk"), true);

        settings["profiles"].as_object_mut().unwrap().remove("Work");
        second.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&settings.to_string(), cx).unwrap();
        });
        assert_profile(second, Some("Talk"), true);
        second.dispatch_action(Cancel);
        assert_profile(second, Some("Home"), false);
        second.read(|cx| assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(15.0)));

        first.update(|window, _| window.activate_window());
        first.run_until_parked();
        first.dispatch_action(menu::SelectLast);
        assert_profile(first, Some("Talk"), true);
        settings["profiles"].as_object_mut().unwrap().remove("Talk");
        first.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&settings.to_string(), cx).unwrap();
        });
        assert_profile(first, Some("Home"), false);
        first.dispatch_action(Cancel);
        assert_profile(first, Some("Home"), false);
    }

    #[gpui::test]
    async fn test_confirmed_profile_removed_during_preview(cx: &mut TestAppContext) {
        let settings = json!({
            "buffer_font_size": 10,
            "profiles": {
                "Home": {"settings": {"buffer_font_size": 15}},
                "Work": {"settings": {"buffer_font_size": 20}}
            }
        });
        let (_, cx) = init_test(settings.clone(), cx).await;
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(Confirm);
        assert_profile(cx, Some("Home"), false);
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(picker::TogglePreview);

        let mut without_home = settings.clone();
        without_home["profiles"]
            .as_object_mut()
            .unwrap()
            .remove("Home");
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(&without_home.to_string(), cx)
                .unwrap();
        });
        assert_profile(cx, Some("Work"), true);
        cx.dispatch_action(Cancel);
        assert_profile(cx, None, false);
        assert_eq!(
            cx.read(|cx| ThemeSettings::get_global(cx).buffer_font_size(cx)),
            px(10.0)
        );

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&settings.to_string(), cx).unwrap();
        });
        assert_profile(cx, None, false);
    }

    #[gpui::test]
    async fn test_preview_restores_temporary_zoom_across_windows(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, first) = init_test(
            json!({
                "buffer_font_size": 10,
                "profiles": {
                    "Work": {"settings": {"buffer_font_size": 20}},
                    "Talk": {"settings": {"buffer_font_size": 30}}
                }
            }),
            cx,
        )
        .await;
        let font_size = |cx: &App| ThemeSettings::get_global(cx).buffer_font_size(cx);
        first.update(|_, cx| theme_settings::increase_buffer_font_size(cx));
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        first.update(|_, cx| theme_settings::increase_buffer_font_size(cx));
        assert_eq!(first.read(font_size), px(21.0));

        let (_, second) = add_test_window(&mut other_app).await;
        second.run_until_parked();
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(SelectNext);
        second.dispatch_action(picker::TogglePreview);
        assert_eq!(second.read(font_size), px(30.0));
        second.dispatch_action(Cancel);
        assert_profile(first, Some("Work"), true);
        assert_eq!(first.read(font_size), px(21.0));
        first.dispatch_action(Cancel);
        assert_eq!(first.read(font_size), px(11.0));

        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(SelectNext);
        second.dispatch_action(picker::TogglePreview);
        assert_eq!(second.read(font_size), px(20.0));
        second.dispatch_action(Cancel);
    }

    #[gpui::test]
    async fn test_preview_preserves_temporary_font_size(cx: &mut TestAppContext) {
        let (_, cx) = init_test(
            json!({
                "buffer_font_size": 10,
                "ui_font_size": 12,
                "profiles": {
                    "W": {"settings": {"buffer_font_size": 20, "ui_font_size": 22}},
                    "Work": {"settings": {}}
                }
            }),
            cx,
        )
        .await;
        let font_sizes = |cx: &App| {
            let settings = ThemeSettings::get_global(cx);
            (settings.buffer_font_size(cx), settings.ui_font_size(cx))
        };
        cx.update(|_, cx| {
            theme_settings::increase_buffer_font_size(cx);
            theme_settings::adjust_ui_font_size(cx, |size| size + px(2.0));
        });
        assert_eq!(cx.read(font_sizes), (px(11.0), px(14.0)));
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(picker::TogglePreview);
        cx.dispatch_action(workspace::SendKeystrokes("w o".into()));
        assert_profile(cx, Some("Work"), true);
        cx.dispatch_action(Cancel);
        assert_eq!(cx.read(font_sizes), (px(11.0), px(14.0)));

        for confirm in [false, true] {
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(SelectNext);
            cx.dispatch_action(picker::TogglePreview);
            assert_eq!(cx.read(font_sizes), (px(20.0), px(22.0)));
            if confirm {
                cx.dispatch_action(Confirm);
                assert_eq!(cx.read(font_sizes), (px(20.0), px(22.0)));
            } else {
                cx.dispatch_action(Cancel);
                assert_eq!(cx.read(font_sizes), (px(11.0), px(14.0)));
            }
        }
    }

    #[gpui::test]
    async fn test_profile_pending_match(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(json!({"profiles":{"Work":{"settings":{}}}}), cx).await;
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(picker::TogglePreview);
        assert_profile(cx, Some("Work"), true);
        let picker = active_settings_profile_picker(&workspace, cx);
        picker.update_in(cx, |picker, window, cx| {
            picker.update_matches("Work".into(), window, cx);
            SettingsStore::confirm_profile(None, cx);
        });
        cx.run_until_parked();
        assert_profile(cx, None, false);
        picker.update_in(cx, |picker, window, cx| {
            picker.update_matches("Wo".into(), window, cx);
        });
        cx.run_until_parked();
        assert_profile(cx, Some("Work"), true);
        picker.update_in(cx, |picker, window, cx| {
            picker.cancel(&Cancel, window, cx);
            picker.update_matches("Disabled".into(), window, cx);
            assert_eq!(active_profile(cx), SettingsProfile::Named("Work".into()));
        });
        cx.run_until_parked();
        assert_profile(cx, None, false);
    }

    #[cfg(debug_assertions)] // GPUI records row bounds only in debug builds.
    #[gpui::test]
    async fn test_profile_stale_mouse_up(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton, MouseUpEvent, PlatformInput};

        let mut other_app = cx.clone();
        let (_, first) = init_test(json!({"profiles": {"Work": {"settings": {}}}}), cx).await;
        let (workspace, second) = add_test_window(&mut other_app).await;
        for button in [MouseButton::Left, MouseButton::Right] {
            first.update(|window, _| window.activate_window());
            first.run_until_parked();
            first.dispatch_action(settings_profile_selector::Toggle);
            first.dispatch_action(SelectNext);
            first.dispatch_action(picker::TogglePreview);
            assert_profile(first, Some("Work"), true);

            second.update(|window, _| window.activate_window());
            second.run_until_parked();
            second.dispatch_action(settings_profile_selector::Toggle);
            let picker = active_settings_profile_picker(&workspace, second);
            let position = second
                .debug_bounds("picker-item-1")
                .expect("Work row")
                .center();
            second.simulate_mouse_down(position, button, Modifiers::none());
            second.dispatch_action(menu::SelectFirst);
            second.update(|window, cx| {
                // Release before the next frame clears the hidden picker's handlers.
                assert!(workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx)));
                window.dispatch_event(
                    PlatformInput::MouseUp(MouseUpEvent {
                        position,
                        button,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                    }),
                    cx,
                );
            });
            second.run_until_parked();
            picker.read_with(second, |picker, _| {
                assert_eq!(picker.delegate.selected_index(), 0)
            });
            assert_profile(first, Some("Work"), true);
            first.dispatch_action(Cancel);
            assert_profile(first, None, false);
        }

        second.dispatch_action(workspace::ReopenLastPicker);
        let picker = active_settings_profile_picker(&workspace, second);
        let position = second
            .debug_bounds("picker-item-0")
            .expect("Disabled row")
            .center();
        second.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
        picker.update_in(second, |picker, window, cx| {
            picker.update_matches("Work".into(), window, cx);
        });
        second.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
        assert_profile(second, None, false);
        second.simulate_click(position, Modifiers::none());
        assert_profile(second, Some("Work"), false);
    }

    #[gpui::test]
    async fn test_profile_early_workspace_removal(cx: &mut TestAppContext) {
        let mut other = cx.clone();
        let (_, spare) = init_test(json!({"profiles":{"Work":{"settings":{}}}}), cx).await;
        let project = Project::test(
            FakeFs::new(other.executor()),
            ["/test".as_ref()],
            &mut other,
        )
        .await;
        let (mw, first) = other.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                let mut workspace = Workspace::test_new(project, window, cx);
                assert!(workspace.multi_workspace().is_none());
                toggle_settings_profile_selector(&mut workspace, window, cx);
                workspace
            });
            MultiWorkspace::new(workspace, window, cx)
        });
        let workspace = mw.read_with(first, |mw, _| mw.workspace().clone());
        first.update(|window, _| window.activate_window());
        first.run_until_parked();
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, Some("Work"), true);
        let removal = first.update(|window, cx| {
            let key = workspace.read(cx).project_group_key(cx);
            mw.update(cx, |mw, cx| mw.remove_project_group(&key, window, cx))
        });
        spare.update(|window, _| window.activate_window());
        assert!(removal.await.unwrap());
        spare.run_until_parked();
        spare.read(|cx| assert_eq!(cx.windows().len(), 2));
        assert_profile(spare, None, false);
    }

    #[gpui::test]
    async fn test_dismissed_picker_ignores_pending_actions(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, first) = init_test(json!({"profiles":{"Work":{"settings": {}}}}), cx).await;
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, Some("Work"), true);

        let (workspace, second) = add_test_window(&mut other_app).await;
        second.update(|window, _| window.activate_window());
        second.run_until_parked();
        second.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("enter", Confirm, None),
                gpui::KeyBinding::new("backspace", editor::actions::Backspace, None),
            ]);
        });
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(workspace::SendKeystrokes("w x enter backspace".into()));
        assert_profile(first, Some("Work"), true);

        let picker = active_settings_profile_picker(&workspace, second);
        picker.update_in(second, |picker, window, cx| {
            picker.update_matches("Work".into(), window, cx);
            window.dispatch_action(Confirm.boxed_clone(), cx);
            window.dispatch_action(Cancel.boxed_clone(), cx);
        });
        second.run_until_parked();
        assert_profile(first, Some("Work"), true);

        second.dispatch_action(workspace::ReopenLastPicker);
        second.dispatch_action(settings::ActionSequence(vec![
            Cancel.boxed_clone(),
            Confirm.boxed_clone(),
        ]));
        assert_profile(first, Some("Work"), true);

        second.dispatch_action(workspace::ReopenLastPicker);
        second.update(|window, cx| {
            window.dispatch_action(picker::TogglePreview.boxed_clone(), cx);
            assert!(workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx)));
        });
        second.run_until_parked();
        first.dispatch_action(Cancel);
        assert_profile(first, None, false);
    }

    #[gpui::test]
    async fn test_preview_settings_notifications(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, cx) = init_test(
            json!({
                "buffer_font_size": 10.0,
                "profiles": {"Work": {"settings": {"buffer_font_size": 20.0}}}
            }),
            cx,
        )
        .await;
        let changes = cx.new(|_| Vec::new());
        let _subscription = cx.update(|_, cx| {
            let changes = changes.clone();
            cx.observe_global::<SettingsStore>(move |cx| {
                changes.update(cx, |changes, cx| {
                    changes.push((
                        active_profile(cx),
                        cx.global::<SettingsStore>().is_previewing_profile(),
                        ThemeSettings::get_global(cx).buffer_font_size(cx),
                    ));
                });
            })
        });

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(picker::TogglePreview);
        let picker = active_settings_profile_picker(&workspace, cx);
        for end in 1..="disabled".len() {
            picker.update_in(cx, |picker, window, cx| {
                picker.set_query(&"disabled"[..end], window, cx);
            });
            cx.run_until_parked();
        }
        cx.dispatch_action(Cancel);
        changes.read_with(cx, |changes, _| assert_eq!(changes.len(), 0));

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(picker::TogglePreview);
        let (_, second) = add_test_window(&mut other_app).await;
        second.update(|window, _| window.activate_window());
        second.run_until_parked();
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(picker::TogglePreview);
        second.dispatch_action(Cancel);
        changes.read_with(cx, |changes, _| assert_eq!(changes.len(), 1));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.dispatch_action(Cancel);
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(picker::TogglePreview);
        cx.dispatch_action(Confirm);
        changes.read_with(cx, |changes, _| {
            assert_eq!(
                changes.as_slice(),
                &[
                    (SettingsProfile::Named("Work".into()), true, px(20.0)),
                    (SettingsProfile::Disabled, false, px(10.0)),
                    (SettingsProfile::Named("Work".into()), true, px(20.0)),
                    (SettingsProfile::Named("Work".into()), false, px(20.0)),
                ]
            );
        });
    }

    #[gpui::test]
    async fn test_preview_preserves_workspaces_until_confirmed(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, cx) = init_test(
            json!({"profiles": {
                "W": {"settings": {"disable_ai": true}},
                "Work": {"settings": {}}
            }}),
            cx,
        )
        .await;
        let fs = workspace.read_with(cx, |workspace, _| workspace.app_state().fs.as_fake());
        fs.insert_tree("/", json!({"test": {}, "other": {}})).await;
        let multi_workspace =
            cx.update(|window, _| window.root::<MultiWorkspace>().flatten().unwrap());
        let open_project = |path: &str, cx: &mut VisualTestContext| {
            multi_workspace.update_in(cx, |mw, window, cx| {
                mw.open_project(vec![path.into()], workspace::OpenMode::Activate, window, cx)
            })
        };
        let second_workspace = open_project("/other", cx).await.unwrap();
        cx.run_until_parked();
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(picker::TogglePreview);
        cx.dispatch_action(workspace::SendKeystrokes("w o".into()));
        assert_profile(cx, Some("Work"), true);
        cx.dispatch_action(Cancel);
        multi_workspace.read_with(cx, |mw, _| assert_eq!(mw.workspaces().count(), 2));

        let (_, other) = add_test_window(&mut other_app).await;
        other.update(|window, _| window.activate_window());
        other.run_until_parked();
        other.dispatch_action(settings_profile_selector::Toggle);
        other.dispatch_action(picker::TogglePreview);
        other.dispatch_action(workspace::SendKeystrokes("w".into()));
        assert_profile(other, Some("W"), true);
        let reopened = open_project("/test", cx).await.unwrap();
        other.dispatch_action(Cancel);
        assert_eq!(reopened, workspace);
        multi_workspace.read_with(cx, |mw, cx| {
            assert_eq!(mw.workspaces().count(), 2);
            assert!(second_workspace.read(cx).session_id().is_some());
        });

        other.dispatch_action(settings_profile_selector::Toggle);
        other.dispatch_action(picker::TogglePreview);
        other.dispatch_action(workspace::SendKeystrokes("w".into()));
        assert_profile(other, Some("W"), true);
        multi_workspace.read_with(cx, |mw, _| assert_eq!(mw.workspaces().count(), 2));
        other.dispatch_action(Confirm);
        assert_profile(other, Some("W"), false);
        multi_workspace.read_with(cx, |mw, _| {
            assert_eq!(mw.workspaces().count(), 1);
            assert!(!mw.sidebar_open());
            assert!(mw.project_group_keys().is_empty());
        });
    }

    #[gpui::test]
    async fn test_preview_preserves_save_prompt_in_other_window(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, first) = init_test(
            json!({
                "agent": {"enabled": false},
                "session": {"restore_unsaved_buffers": false},
                "profiles": {"On": {"settings": {"agent": {"enabled": true}}}}
            }),
            cx,
        )
        .await;
        let fs = workspace.read_with(first, |workspace, _| workspace.app_state().fs.as_fake());
        fs.insert_tree("/", json!({"test": {}, "other": {}})).await;
        let multi_workspace =
            first.update(|window, _| window.root::<MultiWorkspace>().flatten().unwrap());
        let buffer = workspace
            .update_in(first, editor::Editor::new_in_workspace)
            .await
            .unwrap()
            .update_in(first, |editor, window, cx| {
                editor.set_text("unsaved", window, cx);
                let buffer = editor.buffer().read(cx).as_singleton().unwrap();
                assert!(buffer.read(cx).is_dirty());
                buffer.downgrade()
            });
        // Keeping a strong handle would mask losing the draft on dismissal.
        drop(workspace);

        let (_, second) = add_test_window(&mut other_app).await;
        second.update(|window, _| window.activate_window());
        second.run_until_parked();
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(SelectNext);
        second.dispatch_action(picker::TogglePreview);
        assert_profile(second, Some("On"), true);
        second.dispatch_action(menu::SelectFirst);
        assert_profile(second, None, true);

        let opening = multi_workspace.update_in(first, |mw, window, cx| {
            assert!(!mw.multi_workspace_enabled(cx));
            mw.open_project(
                vec!["/other".into()],
                workspace::OpenMode::Activate,
                window,
                cx,
            )
        });
        first.run_until_parked();
        assert!(first.has_pending_prompt());
        first.simulate_prompt_answer("Cancel");
        opening.await.unwrap();
        multi_workspace.read_with(first, |mw, _| assert_eq!(mw.workspaces().count(), 1));

        second.dispatch_action(Cancel);
        assert_profile(second, None, false);
        assert!(buffer.upgrade().is_some());
    }

    #[gpui::test]
    async fn test_preview_dismissed_on_open_paths_workspace_switch(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, cx) = init_test(
            json!({
                "buffer_font_size": 10.0,
                "profiles": {"Work": {"settings": {"buffer_font_size": 20.0}}}
            }),
            cx,
        )
        .await;
        let app_state = workspace.read_with(cx, |workspace, _| workspace.app_state().clone());
        let fs = app_state.fs.as_fake();
        fs.insert_tree("/", json!({"test": {}, "other": {}})).await;
        let multi_workspace =
            cx.update(|window, _| window.root::<MultiWorkspace>().flatten().unwrap());
        let other = multi_workspace
            .update_in(cx, |mw, window, cx| {
                mw.open_project(
                    vec!["/other".into()],
                    workspace::OpenMode::Activate,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        for inactive in [false, true] {
            multi_workspace.update_in(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(other.clone(), None, window, cx);
            });
            cx.run_until_parked();
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(SelectNext);
            cx.dispatch_action(picker::TogglePreview);
            assert_profile(cx, Some("Work"), true);
            assert_eq!(
                cx.read(|cx| ThemeSettings::get_global(cx).buffer_font_size(cx)),
                px(20.0)
            );

            if inactive {
                let project = Project::test(
                    FakeFs::new(other_app.executor()),
                    ["/unrelated".as_ref()],
                    &mut other_app,
                )
                .await;
                other_app.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
                cx.run_until_parked();
                assert_profile(cx, Some("Work"), true);
            }
            let opened = cx
                .update(|_, cx| {
                    workspace::open_paths(
                        &["/test".into()],
                        app_state.clone(),
                        workspace::OpenOptions::default(),
                        cx,
                    )
                })
                .await
                .unwrap();
            cx.run_until_parked();
            assert_eq!(opened.workspace, workspace);
            multi_workspace.read_with(cx, |mw, _| assert_eq!(mw.workspace(), &workspace));
            other.read_with(cx, |workspace, cx| {
                assert!(
                    workspace
                        .active_modal::<SettingsProfileSelector>(cx)
                        .is_none()
                );
            });
            assert_profile(cx, None, false);
            assert_eq!(
                cx.read(|cx| ThemeSettings::get_global(cx).buffer_font_size(cx)),
                px(10.0)
            );
        }
    }

    #[gpui::test]
    async fn test_preview_workspace_removal(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, first) =
            init_test(json!({"profiles": {"Work": {"settings": {}}}}), cx).await;
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, Some("Work"), true);

        let (_, second) = add_test_window(&mut other_app).await;
        second.update(|window, _| window.activate_window());
        second.run_until_parked();
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(menu::SelectFirst);
        second.dispatch_action(picker::TogglePreview);
        assert_profile(second, None, true);

        first.update(|window, _| window.activate_window());
        first.run_until_parked();
        let removal = first.update(|window, cx| {
            let key = workspace.read(cx).project_group_key(cx);
            window
                .root::<MultiWorkspace>()
                .flatten()
                .unwrap()
                .update(cx, |mw, cx| mw.remove_project_group(&key, window, cx))
        });
        second.update(|window, _| window.activate_window());
        assert!(removal.await.expect("removing the project group"));
        second.run_until_parked();
        second.read(|cx| assert_eq!(cx.windows().len(), 2));
        assert_profile(second, None, true);
        second.dispatch_action(Cancel);
        assert_profile(second, None, false);
    }

    #[gpui::test]
    async fn test_preview_window_close(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        // The workspace may outlive its window while another operation holds a handle.
        let (_workspace, first) =
            init_test(json!({"profiles": {"Work": {"settings": {}}}}), cx).await;
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, Some("Work"), true);

        let (_, second) = add_test_window(&mut other_app).await;
        second.update(|window, _| window.activate_window());
        second.run_until_parked();
        first.update(|window, cx| {
            window
                .root::<MultiWorkspace>()
                .flatten()
                .unwrap()
                .update(cx, |mw, cx| {
                    mw.close_window(&workspace::CloseWindow, window, cx);
                });
        });
        second.run_until_parked();
        second.read(|cx| assert_eq!(cx.windows().len(), 1));
        assert_profile(second, None, false);
    }

    #[gpui::test]
    async fn test_preview_keybindings(cx: &mut TestAppContext) {
        let (_, cx) = init_test(
            json!({
                "profiles": {
                    "Preview": {
                        "settings": {}
                    }
                }
            }),
            cx,
        )
        .await;

        for (keymap, keystroke) in [
            ("keymaps/specific-overrides-macos.json", "cmd-alt-p"),
            ("keymaps/specific-overrides.json", "ctrl-alt-p"),
        ] {
            cx.update(|_, cx| {
                cx.clear_key_bindings();
                let bindings = settings::KeymapFile::load_asset_allow_partial_failure(keymap, cx)
                    .expect("preview keymap should load");
                cx.bind_keys(bindings);
            });
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(SelectNext);
            cx.simulate_keystrokes(keystroke);
            cx.update(|_, cx| {
                assert_eq!(active_profile(cx).name(), Some("Preview"));
            });
            cx.simulate_keystrokes(keystroke);
            cx.update(|_, cx| {
                assert_eq!(active_profile(cx), SettingsProfile::Disabled);
            });
            cx.dispatch_action(Cancel);
        }
    }

    #[gpui::test]
    async fn test_preview_rollback_on_dismiss(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(
            json!({
                "profiles": {
                    "Preview": {
                        "settings": {}
                    },
                    "External": {
                        "settings": {}
                    }
                }
            }),
            cx,
        )
        .await;

        enum Dismissal {
            Toggle,
            CancelAfterExternalChange,
            Confirm,
        }

        for (dismissal, expected) in [
            (Dismissal::Toggle, None),
            (Dismissal::CancelAfterExternalChange, Some("External")),
            (Dismissal::Confirm, Some("Preview")),
        ] {
            cx.update(|_, cx| SettingsStore::confirm_profile(None, cx));
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(picker::TogglePreview);
            cx.dispatch_action(SelectNext);
            cx.update(|_, cx| {
                assert_eq!(active_profile(cx).name(), Some("Preview"));
            });

            match dismissal {
                Dismissal::Toggle => cx.dispatch_action(settings_profile_selector::Toggle),
                Dismissal::CancelAfterExternalChange => {
                    cx.update(|_, cx| {
                        cx.set_global(ActiveSettingsProfileName("External".into()));
                    });
                    cx.dispatch_action(Cancel);
                }
                Dismissal::Confirm => cx.dispatch_action(Confirm),
            }

            workspace.read_with(cx, |workspace, cx| {
                assert!(
                    workspace
                        .active_modal::<SettingsProfileSelector>(cx)
                        .is_none()
                );
                assert_eq!(active_profile(cx).name(), expected);
                assert!(!cx.global::<SettingsStore>().is_previewing_profile());
            });
        }
    }

    #[gpui::test]
    async fn test_settings_profile_with_user_base(cx: &mut TestAppContext) {
        let user_settings_json = json!({
            "buffer_font_size": 10.0,
            "profiles": {
                "Explicit User": {
                    "base": "user",
                    "settings": {
                        "buffer_font_size": 20.0
                    }
                },
                "Implicit User": {
                    "settings": {
                        "buffer_font_size": 20.0
                    }
                }
            }
        });
        let (workspace, cx) = init_test(user_settings_json, cx).await;

        // Select "Explicit User" (index 1) — profile applies on top of user settings.
        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);
        cx.dispatch_action(SelectNext);

        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker
                    .delegate
                    .selected_profile_name()
                    .and_then(SettingsProfile::name),
                Some("Explicit User")
            );
        });
        cx.dispatch_action(Confirm);
        cx.update(|_, cx| {
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(20.0));
        });

        // Select "Implicit User" (index 2) — no base specified, same behavior.
        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);
        cx.dispatch_action(SelectNext);

        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker
                    .delegate
                    .selected_profile_name()
                    .and_then(SettingsProfile::name),
                Some("Implicit User")
            );
        });
        cx.dispatch_action(Confirm);
        cx.update(|_, cx| {
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(20.0));
        });
    }

    #[gpui::test]
    async fn test_settings_profile_with_default_base(cx: &mut TestAppContext) {
        let user_settings_json = json!({
            "buffer_font_size": 10.0,
            "profiles": {
                "Clean Slate": {
                    "base": "default"
                },
                "Custom on Defaults": {
                    "base": "default",
                    "settings": {
                        "buffer_font_size": 30.0
                    }
                }
            }
        });
        let (workspace, cx) = init_test(user_settings_json, cx).await;

        // User has buffer_font_size: 10, factory default is 15.
        cx.update(|_, cx| {
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(10.0));
        });

        // "Clean Slate" has base: "default" with no settings overrides,
        // so we get the factory default (15), not the user's value (10).
        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);
        cx.dispatch_action(SelectNext);

        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker
                    .delegate
                    .selected_profile_name()
                    .and_then(SettingsProfile::name),
                Some("Clean Slate")
            );
        });
        cx.dispatch_action(Confirm);
        cx.update(|_, cx| {
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(15.0));
        });
        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);

        // "Custom on Defaults" has base: "default" with buffer_font_size: 30,
        // so the profile's override (30) applies on top of the factory default,
        // not on top of the user's value (10).
        cx.dispatch_action(SelectNext);

        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker
                    .delegate
                    .selected_profile_name()
                    .and_then(SettingsProfile::name),
                Some("Custom on Defaults")
            );
        });

        cx.dispatch_action(Confirm);

        cx.update(|_, cx| {
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(30.0));
        });
    }

    #[gpui::test]
    async fn test_settings_profile_selector_is_in_user_configuration_order(
        cx: &mut TestAppContext,
    ) {
        // Must be unique names (HashMap)
        let user_settings_json = json!({
            "profiles": {
                "z": { "settings": {} },
                "e": { "settings": {} },
                "d": { "settings": {} },
                " ": { "settings": {} },
                "r": { "settings": {} },
                "u": { "settings": {} },
                "l": { "settings": {} },
                "3": { "settings": {} },
                "s": { "settings": {} },
                "!": { "settings": {} },
            }
        });
        let (workspace, cx) = init_test(user_settings_json, cx).await;

        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);

        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.matches.len(), 11);
            assert_eq!(
                picker.delegate.matches[0].string,
                display_name(&SettingsProfile::Disabled)
            );
            assert_eq!(picker.delegate.matches[1].string, "z");
            assert_eq!(picker.delegate.matches[2].string, "e");
            assert_eq!(picker.delegate.matches[3].string, "d");
            assert_eq!(picker.delegate.matches[4].string, " ");
            assert_eq!(picker.delegate.matches[5].string, "r");
            assert_eq!(picker.delegate.matches[6].string, "u");
            assert_eq!(picker.delegate.matches[7].string, "l");
            assert_eq!(picker.delegate.matches[8].string, "3");
            assert_eq!(picker.delegate.matches[9].string, "s");
            assert_eq!(picker.delegate.matches[10].string, "!");
        });
    }
}
