use fuzzy::{StringMatch, StringMatchCandidate, match_strings_sync};
use gpui::{
    Action, AnyElement, App, Context, DismissEvent, Entity, EventEmitter, Focusable, Render, Task,
    WeakEntity, Window,
};
use picker::{Picker, PickerDelegate, TogglePreview};
use settings::{ActiveSettingsProfileName, SettingsStore};
use std::time::Duration;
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
                move |_, multi_workspace, event, cx| {
                    // This also covers removal, which first activates another workspace.
                    if matches!(event, MultiWorkspaceEvent::ActiveWorkspaceChanged { .. })
                        && multi_workspace.read(cx).workspace().entity_id() != workspace_id
                    {
                        cx.emit(DismissEvent);
                    }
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
            .filter(|_| self.preview_enabled);
        if let Some(profile) = profile {
            let name = profile.name().map(str::to_owned);
            theme_settings::preview_profile_theme(selector, name, cx);
        } else {
            theme_settings::dismiss_profile_theme_preview(selector, cx);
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

    // Matching is synchronous, so confirming never has to wait for a later query's matches.
    fn finalize_update_matches(
        &mut self,
        _: String,
        _: Duration,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> bool {
        true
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
            if let SettingsProfile::Named(name) = profile_name {
                cx.set_global(ActiveSettingsProfileName(name));
            } else if cx.has_global::<ActiveSettingsProfileName>() {
                cx.remove_global::<ActiveSettingsProfileName>();
            }
            theme_settings::clear_profile_theme_previews(cx);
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
    use editor::EditorSettings;
    use gpui::{TestAppContext, UpdateGlobal, VisualTestContext};
    use menu::{Cancel, Confirm, SelectNext};
    use project::{FakeFs, Fs, Project};
    use serde_json::json;
    use settings::Settings;
    use theme::{Appearance, GlobalTheme, IconTheme, SystemAppearance, Theme, ThemeRegistry};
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
            // Unregistered themes would all fall back to the same default theme.
            let themes = ThemeRegistry::global(cx);
            let base = themes.get(theme::DEFAULT_DARK_THEME).unwrap();
            themes.insert_themes(["Base", "Home", "Work", "Talk"].map(|name| Theme {
                name: name.into(),
                ..base.as_ref().clone()
            }));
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

    /// Each profile selects a theme named after itself, on top of the "Base" theme.
    fn themed_profiles(names: &[&str]) -> serde_json::Value {
        let profiles = names
            .iter()
            .map(|name| (name.to_string(), json!({"settings": {"theme": name}})))
            .collect::<serde_json::Map<_, _>>();
        json!({"theme": "Base", "profiles": profiles})
    }

    #[track_caller]
    fn assert_profile(cx: &mut VisualTestContext, committed: Option<&str>, displayed_theme: &str) {
        let (profile, theme) = cx.read(|cx| (active_profile(cx), cx.theme().name.clone()));
        assert_eq!(profile.name(), committed);
        assert_eq!(theme, displayed_theme);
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
        let mut settings = themed_profiles(&["Work"]);
        settings["profiles"]["Work"]["settings"]["icon_theme"] = "Work Icons".into();
        settings["profiles"]["Work"]["settings"]["buffer_font_size"] = 30.into();
        let (workspace, cx) = init_test(settings, cx).await;
        let (base_icon_theme, base_font_size) = cx.update(|_, cx| {
            let base = GlobalTheme::icon_theme(cx).clone();
            ThemeRegistry::global(cx).register_test_icon_themes([IconTheme {
                id: "work-icons".into(),
                name: "Work Icons".into(),
                appearance: base.appearance,
                directory_icons: base.directory_icons.clone(),
                named_directory_icons: Default::default(),
                chevron_icons: theme::ChevronIcons {
                    collapsed: None,
                    expanded: None,
                },
                file_stems: Default::default(),
                file_suffixes: Default::default(),
                file_icons: Default::default(),
            }]);
            let font_size = ThemeSettings::get_global(cx).buffer_font_size(cx);
            (base.name.clone(), font_size)
        });
        let assert_displayed = |cx: &mut VisualTestContext, theme: &str, icon_theme: &str| {
            assert_profile(cx, None, theme);
            cx.read(|cx| {
                assert_eq!(GlobalTheme::icon_theme(cx).name, icon_theme);
                let font_size = ThemeSettings::get_global(cx).buffer_font_size(cx);
                assert_eq!(font_size, base_font_size);
            });
        };

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        assert_displayed(cx, "Base", &base_icon_theme);
        cx.dispatch_action(picker::TogglePreview);
        assert_displayed(cx, "Work", "Work Icons");

        // The system appearance and theme extensions can reload the theme at any time.
        cx.update(|_, cx| {
            theme_settings::reload_theme(cx);
            theme_settings::reload_icon_theme(cx);
        });
        assert_displayed(cx, "Work", "Work Icons");

        cx.dispatch_action(picker::TogglePreview);
        assert_displayed(cx, "Base", &base_icon_theme);
        cx.dispatch_action(picker::TogglePreview);
        assert_displayed(cx, "Work", "Work Icons");
        cx.run_until_parked();
        cx.simulate_click(gpui::point(px(5.), px(200.)), gpui::Modifiers::none());
        assert_displayed(cx, "Base", &base_icon_theme);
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
        assert_profile(cx, Some("Work"), "Work");
        cx.read(|cx| {
            assert_eq!(ThemeSettings::get_global(cx).buffer_font_size(cx), px(30.));
        });

        cx.dispatch_action(settings_profile_selector::Toggle);
        let picker = active_settings_profile_picker(&workspace, cx);
        cx.dispatch_action(picker::TogglePreview);
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("Disabled", window, cx);
        });
        cx.run_until_parked();
        assert_profile(cx, Some("Work"), "Base");
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("no matching profile", window, cx);
        });
        cx.run_until_parked();
        assert_profile(cx, Some("Work"), "Work");
        cx.dispatch_action(Cancel);
        assert_profile(cx, Some("Work"), "Work");
    }

    #[gpui::test]
    async fn test_preview_matches_confirmed_theme(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(
            json!({
                "theme": "Base",
                "experimental.theme_overrides": {"border": "#0000ff"},
                "profiles": {
                    "Overrides": {"settings": {
                        "theme": "Work",
                        "experimental.theme_overrides": {"text": "#00ff00"},
                        "theme_overrides": {"Work": {"background": "#ff0000"}}
                    }},
                    "Defaults": {"base": "default", "settings": {}},
                    "System": {"settings": {
                        "theme": {"mode": "system", "light": "Home", "dark": "Talk"}
                    }}
                }
            }),
            cx,
        )
        .await;
        let displayed = |cx: &mut VisualTestContext| {
            cx.read(|cx| {
                let colors = cx.theme().colors();
                let name = cx.theme().name.clone();
                (name, colors.background, colors.border, colors.text)
            })
        };
        let initial = displayed(cx);

        for profile in ["Overrides", "Defaults", "System"] {
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(picker::TogglePreview);
            active_settings_profile_picker(&workspace, cx).update_in(cx, |picker, window, cx| {
                picker.set_query(profile, window, cx);
            });
            cx.run_until_parked();
            let previewed = displayed(cx);
            assert_ne!(previewed, initial, "{profile}");
            cx.read(|cx| assert_eq!(active_profile(cx), SettingsProfile::Disabled));

            cx.dispatch_action(Confirm);
            cx.read(|cx| assert_eq!(active_profile(cx).name(), Some(profile)));
            assert_eq!(displayed(cx), previewed, "{profile}");

            cx.update(|_, cx| cx.remove_global::<ActiveSettingsProfileName>());
            assert_eq!(displayed(cx), initial, "{profile}");
        }
    }

    #[gpui::test]
    async fn test_preview_follows_system_appearance(cx: &mut TestAppContext) {
        let mut settings = themed_profiles(&["Work"]);
        settings["theme"] = json!({"mode": "system", "light": "Base", "dark": "Work"});
        settings["profiles"]["Work"]["settings"]["theme"] =
            json!({"mode": "system", "light": "Home", "dark": "Talk"});
        let (_, cx) = init_test(settings.clone(), cx).await;
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(picker::TogglePreview);

        for (appearance, theme, font_size) in [
            (Appearance::Dark, "Talk", 30),
            (Appearance::Light, "Home", 31),
        ] {
            cx.update(|_, cx| {
                *SystemAppearance::global_mut(cx) = SystemAppearance(appearance);
                theme_settings::reload_theme(cx);
            });
            assert_profile(cx, None, theme);
            // The configured theme now has another name, but its setting did not change.
            settings["buffer_font_size"] = font_size.into();
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(&settings.to_string(), cx).unwrap();
            });
            assert_profile(cx, None, theme);
        }
        cx.dispatch_action(Cancel);
        assert_profile(cx, None, "Base");
    }

    #[gpui::test]
    async fn test_theme_selector_replaces_preview_in_other_window(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, first) = init_test(themed_profiles(&["Work"]), cx).await;
        first.update(|_, cx| theme_selector::init(cx));
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, None, "Work");

        let (_, second) = add_test_window(&mut other_app).await;
        second.update(|window, _| window.activate_window());
        second.run_until_parked();
        second.dispatch_action(zed_actions::theme_selector::Toggle::default());
        second.simulate_input("Talk");
        assert_profile(second, None, "Talk");
        second.dispatch_action(Cancel);
        assert_profile(second, None, "Base");

        first.update(|window, _| window.activate_window());
        first.run_until_parked();
        first.dispatch_action(menu::SelectFirst);
        first.dispatch_action(SelectNext);
        assert_profile(first, None, "Work");
        first.dispatch_action(Cancel);
        assert_profile(first, None, "Base");
    }

    #[gpui::test]
    async fn test_preview_preserves_temporary_settings(cx: &mut TestAppContext) {
        let mut settings = themed_profiles(&["Home", "Work"]);
        for profile in ["Home", "Work"] {
            let settings = &mut settings["profiles"][profile]["settings"];
            settings["buffer_font_size"] = 30.into();
            settings["gutter"] = json!({"line_numbers": true});
        }
        let (workspace, cx) = init_test(settings, cx).await;
        workspace
            .update_in(cx, editor::Editor::new_in_workspace)
            .await
            .unwrap();
        let temporary_settings = |cx: &mut VisualTestContext| {
            cx.read(|cx| {
                (
                    EditorSettings::get_global(cx).gutter.line_numbers,
                    ThemeSettings::get_global(cx).buffer_font_size(cx),
                )
            })
        };
        let (_, configured_font_size) = temporary_settings(cx);
        cx.dispatch_action(editor::actions::ToggleLineNumbers);
        cx.update(|_, cx| theme_settings::increase_buffer_font_size(cx));
        let expected = (false, configured_font_size + px(1.));
        assert_eq!(temporary_settings(cx), expected);

        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(picker::TogglePreview);
        for (action, theme) in [
            (SelectNext.boxed_clone(), "Home"),
            (SelectNext.boxed_clone(), "Work"),
            (Cancel.boxed_clone(), "Base"),
        ] {
            cx.update(|window, cx| window.dispatch_action(action, cx));
            cx.run_until_parked();
            assert_profile(cx, None, theme);
            assert_eq!(temporary_settings(cx), expected);
        }
    }

    #[gpui::test]
    async fn test_preview_across_windows(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, first) = init_test(themed_profiles(&["Home", "Work"]), cx).await;
        let (_, second) = add_test_window(&mut other_app).await;

        enum Dismissal {
            CancelFirst,
            CancelSecond,
            ConfirmSecond,
            ConfirmSecondWithoutPreview,
            SharePreview,
        }
        for dismissal in [
            Dismissal::CancelFirst,
            Dismissal::CancelSecond,
            Dismissal::ConfirmSecond,
            Dismissal::ConfirmSecondWithoutPreview,
            Dismissal::SharePreview,
        ] {
            first.update(|window, _| window.activate_window());
            first.run_until_parked();
            first.dispatch_action(settings_profile_selector::Toggle);
            first.dispatch_action(menu::SelectLast);
            first.dispatch_action(picker::TogglePreview);
            assert_profile(first, None, "Work");

            second.update(|window, _| window.activate_window());
            second.run_until_parked();
            second.dispatch_action(settings_profile_selector::Toggle);
            second.dispatch_action(menu::SelectFirst);
            second.dispatch_action(picker::TogglePreview);
            assert_profile(second, None, "Base");

            match dismissal {
                Dismissal::CancelFirst => {
                    first.dispatch_action(Cancel);
                    assert_profile(second, None, "Base");
                    second.dispatch_action(SelectNext);
                    assert_profile(second, None, "Home");
                    second.dispatch_action(Cancel);
                }
                Dismissal::CancelSecond => {
                    second.dispatch_action(Cancel);
                    assert_profile(first, None, "Work");
                    first.dispatch_action(Cancel);
                }
                Dismissal::ConfirmSecond => {
                    second.dispatch_action(SelectNext);
                    second.dispatch_action(Confirm);
                    assert_profile(first, Some("Home"), "Home");
                    first.dispatch_action(Cancel);
                    assert_profile(first, Some("Home"), "Home");
                    second.update(|_, cx| cx.remove_global::<ActiveSettingsProfileName>());
                }
                Dismissal::ConfirmSecondWithoutPreview => {
                    second.dispatch_action(picker::TogglePreview);
                    assert_profile(second, None, "Work");
                    // The committed theme stays the same, but the first preview must go.
                    second.dispatch_action(Confirm);
                    assert_profile(first, None, "Base");
                    first.dispatch_action(Cancel);
                }
                Dismissal::SharePreview => {
                    second.dispatch_action(SelectNext);
                    assert_profile(second, None, "Home");
                    first.update(|window, _| window.activate_window());
                    first.run_until_parked();
                    first.dispatch_action(menu::SelectPrevious);
                    second.dispatch_action(Cancel);
                    assert_profile(first, None, "Home");
                    first.dispatch_action(Cancel);
                }
            }
            assert_profile(first, None, "Base");
        }
    }

    #[gpui::test]
    async fn test_preview_profile_removed_from_settings(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let mut settings = themed_profiles(&["Home", "Work", "Talk"]);
        let (_, first) = init_test(settings.clone(), cx).await;
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(Confirm);
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, Some("Home"), "Work");

        let (_, second) = add_test_window(&mut other_app).await;
        second.run_until_parked();
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(menu::SelectLast);
        second.dispatch_action(picker::TogglePreview);
        assert_profile(second, Some("Home"), "Talk");

        let mut remove_profile = |name: &str, cx: &mut VisualTestContext| {
            settings["profiles"].as_object_mut().unwrap().remove(name);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(&settings.to_string(), cx).unwrap();
            });
        };
        remove_profile("Work", second);
        assert_profile(second, Some("Home"), "Talk");
        second.dispatch_action(Cancel);
        assert_profile(second, Some("Home"), "Home");

        first.update(|window, _| window.activate_window());
        first.run_until_parked();
        first.dispatch_action(menu::SelectLast);
        assert_profile(first, Some("Home"), "Talk");
        remove_profile("Talk", first);
        assert_profile(first, Some("Home"), "Home");
        first.dispatch_action(Confirm);
        assert_profile(first, Some("Home"), "Home");
    }

    #[gpui::test]
    async fn test_dismissing_picker_ignores_query_changes(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(themed_profiles(&["Work"]), cx).await;
        cx.dispatch_action(settings_profile_selector::Toggle);
        cx.dispatch_action(SelectNext);
        cx.dispatch_action(picker::TogglePreview);
        assert_profile(cx, None, "Work");
        let picker = active_settings_profile_picker(&workspace, cx);
        picker.update_in(cx, |picker, window, cx| {
            picker.cancel(&Cancel, window, cx);
            picker.update_matches("Disabled".into(), window, cx);
            assert_eq!(cx.theme().name, "Work");
        });
        cx.run_until_parked();
        assert_profile(cx, None, "Base");
    }

    #[gpui::test]
    async fn test_profile_early_workspace_removal(cx: &mut TestAppContext) {
        let mut other = cx.clone();
        let (_, spare) = init_test(themed_profiles(&["Work"]), cx).await;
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
        assert_profile(first, None, "Work");
        let removal = first.update(|window, cx| {
            let key = workspace.read(cx).project_group_key(cx);
            mw.update(cx, |mw, cx| mw.remove_project_group(&key, window, cx))
        });
        spare.update(|window, _| window.activate_window());
        assert!(removal.await.unwrap());
        spare.run_until_parked();
        spare.read(|cx| assert_eq!(cx.windows().len(), 2));
        assert_profile(spare, None, "Base");
    }

    #[gpui::test]
    async fn test_dismissed_picker_ignores_pending_actions(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (_, first) = init_test(themed_profiles(&["Work"]), cx).await;
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, None, "Work");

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
        assert_profile(first, None, "Work");

        second.dispatch_action(Cancel);
        second.dispatch_action(workspace::ReopenLastPicker);
        second.dispatch_action(settings::ActionSequence(vec![
            Cancel.boxed_clone(),
            Confirm.boxed_clone(),
        ]));
        assert_profile(first, None, "Work");

        second.dispatch_action(workspace::ReopenLastPicker);
        second.update(|window, cx| {
            window.dispatch_action(picker::TogglePreview.boxed_clone(), cx);
            assert!(workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx)));
        });
        second.run_until_parked();
        first.dispatch_action(Cancel);
        assert_profile(first, None, "Base");
    }

    #[gpui::test]
    async fn test_preview_does_not_notify_settings_observers(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, first) = init_test(themed_profiles(&["Home", "Work"]), cx).await;
        let (_, second) = add_test_window(&mut other_app).await;
        let notifications = first.new(|_| 0);
        let _subscription = first.update(|_, cx| {
            let notifications = notifications.clone();
            cx.observe_global::<SettingsStore>(move |cx| {
                notifications.update(cx, |count, _| *count += 1);
            })
        });

        first.update(|window, _| window.activate_window());
        first.run_until_parked();
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(picker::TogglePreview);
        let picker = active_settings_profile_picker(&workspace, first);
        for (query, theme) in [("w", "Work"), ("wx", "Base"), ("h", "Home"), ("wo", "Work")] {
            picker.update_in(first, |picker, window, cx| {
                picker.set_query(query, window, cx);
            });
            first.run_until_parked();
            assert_profile(first, None, theme);
        }

        second.update(|window, _| window.activate_window());
        second.run_until_parked();
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(SelectNext);
        second.dispatch_action(picker::TogglePreview);
        assert_profile(second, None, "Home");
        second.dispatch_action(Cancel);
        assert_profile(second, None, "Work");
        first.dispatch_action(Cancel);
        assert_profile(first, None, "Base");
        notifications.read_with(first, |count, _| assert_eq!(*count, 0));

        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(SelectNext);
        second.dispatch_action(picker::TogglePreview);
        second.dispatch_action(Confirm);
        assert_profile(second, Some("Home"), "Home");
        notifications.read_with(second, |count, _| assert_eq!(*count, 1));
    }

    #[gpui::test]
    async fn test_preview_dismissed_on_open_paths_workspace_switch(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, cx) = init_test(themed_profiles(&["Work"]), cx).await;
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
            assert_profile(cx, None, "Work");

            if inactive {
                let project = Project::test(
                    FakeFs::new(other_app.executor()),
                    ["/unrelated".as_ref()],
                    &mut other_app,
                )
                .await;
                other_app.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
                cx.run_until_parked();
                assert_profile(cx, None, "Work");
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
            assert_profile(cx, None, "Base");
        }
    }

    #[gpui::test]
    async fn test_preview_workspace_removal(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        let (workspace, first) = init_test(themed_profiles(&["Work"]), cx).await;
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, None, "Work");

        let (_, second) = add_test_window(&mut other_app).await;
        second.update(|window, _| window.activate_window());
        second.run_until_parked();
        second.dispatch_action(settings_profile_selector::Toggle);
        second.dispatch_action(menu::SelectFirst);
        second.dispatch_action(picker::TogglePreview);
        assert_profile(second, None, "Base");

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
        assert_profile(second, None, "Base");
        second.dispatch_action(Cancel);
        assert_profile(second, None, "Base");
    }

    #[gpui::test]
    async fn test_preview_window_close(cx: &mut TestAppContext) {
        let mut other_app = cx.clone();
        // The workspace may outlive its window while another operation holds a handle.
        let (_workspace, first) = init_test(themed_profiles(&["Work"]), cx).await;
        first.dispatch_action(settings_profile_selector::Toggle);
        first.dispatch_action(SelectNext);
        first.dispatch_action(picker::TogglePreview);
        assert_profile(first, None, "Work");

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
        assert_profile(second, None, "Base");
    }

    #[gpui::test]
    async fn test_preview_keybindings(cx: &mut TestAppContext) {
        let (_, cx) = init_test(themed_profiles(&["Work"]), cx).await;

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
            assert_profile(cx, None, "Work");
            cx.simulate_keystrokes(keystroke);
            assert_profile(cx, None, "Base");
            cx.dispatch_action(Cancel);
        }
    }

    #[gpui::test]
    async fn test_preview_rollback_on_dismiss(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(themed_profiles(&["Work", "Home"]), cx).await;

        enum Dismissal {
            Toggle,
            CancelAfterExternalChange,
            Confirm,
        }

        for (dismissal, expected) in [
            (Dismissal::Toggle, None),
            (Dismissal::CancelAfterExternalChange, Some("Home")),
            (Dismissal::Confirm, Some("Work")),
        ] {
            cx.update(|_, cx| {
                if cx.has_global::<ActiveSettingsProfileName>() {
                    cx.remove_global::<ActiveSettingsProfileName>();
                }
            });
            cx.dispatch_action(settings_profile_selector::Toggle);
            cx.dispatch_action(picker::TogglePreview);
            cx.dispatch_action(SelectNext);
            assert_profile(cx, None, "Work");

            match dismissal {
                Dismissal::Toggle => cx.dispatch_action(settings_profile_selector::Toggle),
                Dismissal::CancelAfterExternalChange => {
                    cx.update(|_, cx| {
                        cx.set_global(ActiveSettingsProfileName("Home".into()));
                    });
                    assert_profile(cx, Some("Home"), "Home");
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
            });
            assert_profile(cx, expected, expected.unwrap_or("Base"));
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
