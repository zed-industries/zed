use fs::Fs;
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
    let fs = workspace.app_state().fs.clone();
    workspace.toggle_modal(window, cx, move |window, cx| {
        let delegate = SettingsProfileSelectorDelegate::new(cx.entity().downgrade(), window, cx);
        SettingsProfileSelector::new(delegate, fs, window, cx)
    });
}

pub struct SettingsProfileSelector {
    picker: Entity<Picker<SettingsProfileSelectorDelegate>>,
    fs: Arc<dyn Fs>,
}

impl ModalView for SettingsProfileSelector {
    fn on_before_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) -> DismissDecision {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.preview.disable(cx);
        });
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
                let enabled = this.picker.update(cx, |picker, cx| {
                    picker.delegate.toggle_preview(cx);
                    picker.delegate.preview.enabled
                });
                settings::update_settings_file(this.fs.clone(), cx, move |settings, _| {
                    settings.settings_profile_live_preview = Some(enabled);
                });
            }))
            .child(self.picker.clone())
    }
}

impl SettingsProfileSelector {
    pub fn new(
        delegate: SettingsProfileSelectorDelegate,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let picker =
            cx.new(|cx| Picker::uniform_list(delegate, window, cx).initial_width(rems(22.)));
        Self { picker, fs }
    }
}

pub struct SettingsProfileSelectorDelegate {
    matches: Vec<StringMatch>,
    profile_names: Vec<SettingsProfile>,
    selected_index: usize,
    preview: ProfilePreview,
    selector: WeakEntity<SettingsProfileSelector>,
}

struct ProfilePreview {
    enabled: bool,
    change: Option<ProfilePreviewChange>,
}

struct ProfilePreviewChange {
    previous: SettingsProfile,
    applied: SettingsProfile,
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

        let matches = profile_names
            .iter()
            .enumerate()
            .map(|(ix, profile_name)| StringMatch {
                candidate_id: ix,
                score: 0.0,
                positions: Default::default(),
                string: display_name(profile_name),
            })
            .collect();

        let profile_name = cx
            .try_global::<ActiveSettingsProfileName>()
            .map(|p| p.0.clone());

        let mut this = Self {
            matches,
            profile_names,
            selected_index: 0,
            preview: ProfilePreview {
                enabled: settings_store
                    .raw_user_settings()
                    .and_then(|settings| settings.content.settings_profile_live_preview)
                    .unwrap_or(false),
                change: None,
            },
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

    fn update_preview(&mut self, cx: &mut App) {
        let profile = self.selected_profile_name().cloned();
        self.preview.update(profile, cx);
    }

    fn toggle_preview(&mut self, cx: &mut Context<Picker<Self>>) {
        let profile = self.selected_profile_name().cloned();
        self.preview.toggle(profile, cx);
        cx.notify();
    }
}

impl ProfilePreview {
    fn toggle(&mut self, profile: Option<SettingsProfile>, cx: &mut App) {
        if self.enabled {
            self.disable(cx);
        } else {
            self.enabled = true;
            self.update(profile, cx);
        }
    }

    fn disable(&mut self, cx: &mut App) {
        self.enabled = false;
        self.restore_preview(cx);
    }

    fn confirm(&mut self, profile: SettingsProfile, cx: &mut App) {
        self.change = None;
        Self::apply_profile(profile, cx);
    }

    fn active_profile(cx: &App) -> SettingsProfile {
        cx.try_global::<ActiveSettingsProfileName>()
            .map(|name| SettingsProfile::Named(name.0.clone()))
            .unwrap_or(SettingsProfile::Disabled)
    }

    fn apply_profile(profile: SettingsProfile, cx: &mut App) {
        if let SettingsProfile::Named(profile) = profile {
            cx.set_global(ActiveSettingsProfileName(profile));
        } else if cx.has_global::<ActiveSettingsProfileName>() {
            cx.remove_global::<ActiveSettingsProfileName>();
        }
    }

    fn restore_preview(&mut self, cx: &mut App) {
        if let Some(preview) = self.change.take()
            && Self::active_profile(cx) == preview.applied
        {
            Self::apply_profile(preview.previous, cx);
        }
    }

    fn update(&mut self, profile: Option<SettingsProfile>, cx: &mut App) {
        if !self.enabled {
            return;
        }
        let Some(profile) = profile else {
            self.restore_preview(cx);
            return;
        };
        let active = Self::active_profile(cx);
        if profile == active {
            if self
                .change
                .as_ref()
                .is_some_and(|preview| preview.applied != active)
            {
                self.change = None;
            }
            return;
        }
        let previous = match self.change.take() {
            Some(preview) if preview.applied == active => preview.previous,
            _ => active,
        };
        Self::apply_profile(profile.clone(), cx);
        self.change = Some(ProfilePreviewChange {
            previous,
            applied: profile,
        });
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
        let candidates = self
            .profile_names
            .iter()
            .enumerate()
            .map(|(id, profile_name)| StringMatchCandidate::new(id, &display_name(profile_name)))
            .collect::<Vec<_>>();

        cx.spawn_in(window, async move |this, cx| {
            let matches = if query.is_empty() {
                candidates
                    .into_iter()
                    .enumerate()
                    .map(|(index, candidate)| StringMatch {
                        candidate_id: index,
                        string: candidate.string,
                        positions: Vec::new(),
                        score: 0.0,
                    })
                    .collect()
            } else {
                match_strings(
                    &candidates,
                    &query,
                    false,
                    true,
                    100,
                    &Default::default(),
                    background,
                )
                .await
            };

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
        self.preview.confirm(profile_name, cx);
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
                        .when(self.preview.enabled, |button| button.color(Color::Accent))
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

    async fn init_test(
        user_settings_json: serde_json::Value,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        let user_settings_json = user_settings_json.to_string();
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
                store.set_user_settings(&user_settings_json, cx).unwrap();
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.atomic_write(paths::settings_file().clone(), user_settings_json)
            .await
            .unwrap();
        let project = Project::test(fs, ["/test".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let cx = VisualTestContext::from_window(*window, cx).into_mut();
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        cx.update(|_, cx| {
            assert!(!cx.has_global::<ActiveSettingsProfileName>());
        });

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
                assert_eq!(ProfilePreview::active_profile(cx).name(), expected);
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
        assert_active(cx, Some("Preview"));
        cx.dispatch_action(Confirm);
        assert_active(cx, Some("Preview"));

        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);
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
        cx.dispatch_action(picker::TogglePreview);
        cx.run_until_parked();
        cx.dispatch_action(Cancel);
        assert_active(cx, Some("Preview"));

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(menu::SelectPrevious);
        assert_active(cx, Some("Preview"));
        cx.dispatch_action(Cancel);

        let fs = workspace.read_with(cx, |workspace, _| workspace.app_state().fs.clone());
        let settings_text = SettingsStore::load_settings(&fs).await.unwrap();
        let persisted: serde_json::Value = serde_json::from_str(&settings_text).unwrap();
        assert_eq!(persisted["settings_profile_live_preview"], false);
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
                assert_eq!(ProfilePreview::active_profile(cx).name(), Some("Preview"));
            });
            cx.simulate_keystrokes(keystroke);
            cx.update(|_, cx| {
                assert_eq!(
                    ProfilePreview::active_profile(cx),
                    SettingsProfile::Disabled
                );
            });
            cx.dispatch_action(Cancel);
        }
    }

    #[gpui::test]
    async fn test_preview_rollback_on_dismiss(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(
            json!({
                "settings_profile_live_preview": true,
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
            cx.update(|_, cx| ProfilePreview::apply_profile(SettingsProfile::Disabled, cx));
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(SelectNext);
            cx.update(|_, cx| {
                assert_eq!(ProfilePreview::active_profile(cx).name(), Some("Preview"));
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
                assert_eq!(ProfilePreview::active_profile(cx).name(), expected);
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
