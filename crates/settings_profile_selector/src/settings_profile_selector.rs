use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    Action, AnyElement, App, Context, DismissEvent, Entity, EventEmitter, Focusable, Render, Task,
    WeakEntity, Window,
};
use picker::{Picker, PickerDelegate, TogglePreview};
use settings::{ActiveSettingsProfileName, SettingsStore};
use std::sync::Arc;
use ui::{Button, Color, HighlightedLabel, KeyBinding, ListItem, ListItemSpacing, prelude::*};
use workspace::{DismissDecision, ModalView, Workspace};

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
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = SettingsProfileSelectorDelegate::new(cx.entity().downgrade(), window, cx);
        SettingsProfileSelector::new(delegate, window, cx)
    });
}

pub struct SettingsProfileSelector {
    picker: Entity<Picker<SettingsProfileSelectorDelegate>>,
    _window_closed: gpui::Subscription,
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
            .capture_action(cx.listener(|this, _: &picker::TogglePreview, _, cx| {
                this.picker.update(cx, |picker, cx| {
                    picker.delegate.toggle_preview(cx);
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
            _window_closed: window_closed,
        }
    }

    fn disable_preview(&mut self, cx: &mut App) {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.disable_preview(cx);
        });
    }
}

pub struct SettingsProfileSelectorDelegate {
    matches: Vec<StringMatch>,
    profile_names: Vec<SettingsProfile>,
    candidates: Arc<Vec<StringMatchCandidate>>,
    selected_index: usize,
    preview_enabled: bool,
    selector: WeakEntity<SettingsProfileSelector>,
}

impl SettingsProfileSelectorDelegate {
    fn new(
        selector: WeakEntity<SettingsProfileSelector>,
        _: &mut Window,
        cx: &mut Context<SettingsProfileSelector>,
    ) -> Self {
        let settings_store = cx.global::<SettingsStore>();
        let mut profile_names: Vec<SettingsProfile> = settings_store
            .configured_settings_profiles()
            .map(|name| SettingsProfile::Named(name.to_string()))
            .collect();
        profile_names.insert(0, SettingsProfile::Disabled);

        let candidates = Arc::new(
            profile_names
                .iter()
                .enumerate()
                .map(|(id, profile_name)| {
                    StringMatchCandidate::new(id, &display_name(profile_name))
                })
                .collect::<Vec<_>>(),
        );
        let matches = candidates
            .iter()
            .map(|candidate| StringMatch {
                candidate_id: candidate.id,
                score: 0.0,
                positions: Default::default(),
                string: candidate.string.clone(),
            })
            .collect();

        let profile_name = cx
            .try_global::<ActiveSettingsProfileName>()
            .map(|p| p.0.clone());

        let mut this = Self {
            matches,
            profile_names,
            candidates,
            selected_index: 0,
            preview_enabled: false,
            selector,
        };

        if let Some(profile_name) = profile_name {
            this.select_if_matching(&profile_name);
        }

        this
    }

    fn select_if_matching(&mut self, profile_name: &str) {
        self.selected_index = self
            .matches
            .iter()
            .position(|mat| mat.string == profile_name)
            .unwrap_or(self.selected_index);
    }

    fn selected_profile_name(&self) -> Option<&SettingsProfile> {
        let selected_match = self.matches.get(self.selected_index)?;
        self.profile_names.get(selected_match.candidate_id)
    }

    fn update_preview(&self, cx: &mut App) {
        if self.preview_enabled {
            self.preview(self.selected_profile_name().cloned(), cx);
        }
    }

    fn toggle_preview(&mut self, cx: &mut Context<Picker<Self>>) {
        if self.preview_enabled {
            self.disable_preview(cx);
        } else {
            self.preview_enabled = true;
            self.update_preview(cx);
        }
        cx.notify();
    }

    fn disable_preview(&mut self, cx: &mut App) {
        if self.preview_enabled {
            self.preview_enabled = false;
            self.preview(None, cx);
        }
    }

    fn preview(&self, profile: Option<SettingsProfile>, cx: &mut App) {
        let selector = self.selector.entity_id();
        match profile {
            Some(profile) => {
                SettingsStore::preview_profile(selector, profile.into_active_name(), cx)
            }
            None => SettingsStore::dismiss_profile_preview(selector, cx),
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

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _: &mut Window,
        cx: &mut Context<Picker<SettingsProfileSelectorDelegate>>,
    ) {
        self.selected_index = ix;
        self.update_preview(cx);
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<SettingsProfileSelectorDelegate>>,
    ) -> Task<()> {
        let background = cx.background_executor().clone();
        let candidates = self.candidates.clone();

        cx.spawn_in(window, async move |this, cx| {
            let matches = match_strings(
                candidates,
                &query,
                false,
                true,
                100,
                Default::default(),
                background,
            )
            .await;

            this.update_in(cx, |this, _, cx| {
                this.delegate.matches = matches;
                this.delegate.selected_index = this
                    .delegate
                    .selected_index
                    .min(this.delegate.matches.len().saturating_sub(1));
                this.delegate.update_preview(cx);
            })
            .ok();
        })
    }

    fn confirm(
        &mut self,
        _: bool,
        _: &mut Window,
        cx: &mut Context<Picker<SettingsProfileSelectorDelegate>>,
    ) {
        let Some(profile_name) = self.selected_profile_name().cloned() else {
            return;
        };
        self.preview_enabled = false;
        SettingsStore::confirm_profile(profile_name.into_active_name(), cx);
        self.selector
            .update(cx, |_, cx| {
                cx.emit(DismissEvent);
            })
            .ok();
    }

    fn dismissed(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Picker<SettingsProfileSelectorDelegate>>,
    ) {
        self.selector.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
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
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::Settings;
    use theme_settings::ThemeSettings;
    use workspace::{self, AppState, MultiWorkspace};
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
            let state = AppState::test(cx);
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            super::init(cx);
            editor::init(cx);
            state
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
    async fn test_settings_profile_selector_preview(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(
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
        cx.dispatch_action(picker::TogglePreview);
        assert_active(cx, None);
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
