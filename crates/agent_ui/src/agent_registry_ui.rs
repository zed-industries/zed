use std::ops::Range;

use client::zed_urls;
use editor::Editor;
use fs::Fs;
use gpui::{Entity, EventEmitter, Focusable, UniformListScrollHandle, point, uniform_list};
use project::agent_server_store::{AllAgentServersSettings, CustomAgentServerSettings};
use project::{AgentRegistryStore, RegistryAgent};
use settings::{Settings, SettingsStore, update_settings_file};
use ui::{ScrollableHandle, WithScrollbar, prelude::*};
use workspace::item::{Item, ItemEvent};

use crate::ui::registry::{self, RegistryAction, RegistryCard, RegistryFilter, RegistryPage};

const TITLE: &str = "ACP Registry";

pub struct AgentRegistryPage {
    registry_store: Entity<AgentRegistryStore>,
    list: UniformListScrollHandle,
    registry_agents: Vec<RegistryAgent>,
    filtered_registry_indices: Vec<usize>,
    query_editor: Entity<Editor>,
    filter: RegistryFilter,
    _subscriptions: Vec<gpui::Subscription>,
}

impl AgentRegistryPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let registry_store = AgentRegistryStore::global(cx);
        let query_editor = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_placeholder_text("Search agents...", window, cx);
            input
        });
        let subscriptions = vec![
            cx.subscribe(&query_editor, |this, _, event, cx| {
                if matches!(event, editor::EditorEvent::Edited { .. }) {
                    this.filters_changed(cx);
                }
            }),
            cx.observe(&registry_store, |this, _, cx| {
                this.reload_registry_agents(cx);
            }),
            cx.observe_global::<SettingsStore>(Self::filter_registry_agents),
        ];
        let mut this = Self {
            registry_store,
            list: UniformListScrollHandle::new(),
            registry_agents: Vec::new(),
            filtered_registry_indices: Vec::new(),
            query_editor,
            filter: RegistryFilter::All,
            _subscriptions: subscriptions,
        };
        this.reload_registry_agents(cx);
        this.registry_store
            .update(cx, |store, cx| store.refresh(cx));
        this
    }

    fn reload_registry_agents(&mut self, cx: &mut Context<Self>) {
        self.registry_agents = self.registry_store.read(cx).agents().to_vec();
        self.registry_agents.sort_by_cached_key(|agent| {
            (
                agent.name().to_lowercase(),
                agent.id().as_ref().to_lowercase(),
            )
        });
        self.filter_registry_agents(cx);
    }

    fn filters_changed(&mut self, cx: &mut Context<Self>) {
        self.list.set_offset(point(px(0.), px(0.)));
        self.filter_registry_agents(cx);
    }

    fn search_query(&self, cx: &App) -> Option<String> {
        let search = self.query_editor.read(cx).text(cx);
        (!search.trim().is_empty()).then_some(search)
    }

    fn filter_registry_agents(&mut self, cx: &mut Context<Self>) {
        let search = self.search_query(cx).map(|search| search.to_lowercase());
        let settings = AllAgentServersSettings::get_global(cx);
        self.filtered_registry_indices = self
            .registry_agents
            .iter()
            .enumerate()
            .filter(|(_, agent)| {
                self.filter
                    .matches(settings.contains_key(agent.id().as_ref()))
                    && search.as_deref().is_none_or(|query| {
                        agent.id().as_ref().to_lowercase().contains(query)
                            || agent.name().to_lowercase().contains(query)
                            || agent.description().to_lowercase().contains(query)
                    })
            })
            .map(|(index, _)| index)
            .collect();

        cx.notify();
    }

    fn render_empty_state(&self, cx: &Context<Self>) -> Div {
        let store = self.registry_store.read(cx);
        let error = store.fetch_error();
        let message = if store.is_fetching() {
            "Loading registry..."
        } else if error.is_some() {
            "Failed to load the agent registry. Please check your connection and try again."
        } else {
            match (self.filter, self.search_query(cx).is_some()) {
                (RegistryFilter::All, false) => "No agents available.",
                (RegistryFilter::All, true) => "No agents match your search.",
                (RegistryFilter::Installed, false) => "No installed agents.",
                (RegistryFilter::Installed, true) => "No installed agents match your search.",
                (RegistryFilter::NotInstalled, false) => "No uninstalled agents.",
                (RegistryFilter::NotInstalled, true) => "No uninstalled agents match your search.",
            }
        };

        registry::empty_state(
            message,
            error,
            cx.listener(|this, _, _, cx| {
                this.registry_store
                    .update(cx, |store, cx| store.refresh(cx))
            }),
        )
    }

    fn render_agents(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<RegistryCard> {
        range
            .filter_map(|index| self.filtered_registry_indices.get(index))
            .filter_map(|&index| self.registry_agents.get(index))
            .map(|agent| Self::registry_card(agent, cx))
            .collect()
    }

    fn registry_card(agent: &RegistryAgent, cx: &App) -> RegistryCard {
        let id = agent.id();
        let icon = match agent.icon_path() {
            Some(icon_path) => Icon::from_external_svg(icon_path.clone()),
            None => Icon::new(IconName::Sparkle),
        };
        let links = [
            (
                "repo",
                IconName::Github,
                "Visit Agent Repository",
                agent.repository(),
            ),
            (
                "website",
                IconName::Link,
                "Visit Agent Website",
                agent.website(),
            ),
            (
                "license",
                IconName::FileTextOutlined,
                "View Agent License or Terms of Service",
                agent.license_url(),
            ),
        ]
        .into_iter()
        .filter_map(|(kind, icon, tooltip, url)| {
            url.map(|url| registry::link_button(format!("agent-{kind}-{id}"), icon, tooltip, url))
        })
        .collect();
        RegistryCard {
            id: id.0.clone(),
            name: agent.name().clone(),
            version: agent.version().clone(),
            description: agent.description().clone(),
            icon,
            warning: (!agent.supports_current_platform())
                .then_some("Not supported on this platform"),
            action: Self::install_button(agent, cx),
            links,
        }
    }

    fn install_button(agent: &RegistryAgent, cx: &App) -> Button {
        let agent_id = agent.id().0.clone();
        let button_id = format!("install-agent-{agent_id}");
        if !agent.supports_current_platform() {
            return RegistryAction::Unavailable.button(button_id);
        }

        match AllAgentServersSettings::get_global(cx).get(agent_id.as_ref()) {
            None => RegistryAction::Install
                .button(button_id)
                .on_click(move |_, window, cx| {
                    update_settings_file(<dyn Fs>::global(cx), cx, {
                        let agent_id = agent_id.to_string();
                        move |settings, _| {
                            settings
                                .agent_servers
                                .get_or_insert_default()
                                .entry(agent_id)
                                .or_insert_with(agent_servers::default_registry_agent_settings);
                        }
                    });
                    window.dispatch_action(
                        Box::new(zed_actions::agent::SelectAgent {
                            agent: agent_id.to_string(),
                        }),
                        cx,
                    );
                }),
            Some(CustomAgentServerSettings::Registry { .. }) => RegistryAction::Remove
                .button(button_id)
                .on_click(move |_, _, cx| {
                    let agent_id = agent_id.clone();
                    update_settings_file(<dyn Fs>::global(cx), cx, move |settings, _| {
                        if let Some(agent_servers) = settings.agent_servers.as_mut()
                            && let Some(settings::CustomAgentServerSettings::Registry { .. }) =
                                agent_servers.get(agent_id.as_ref())
                        {
                            agent_servers.remove(agent_id.as_ref());
                        }
                    });
                }),
            Some(CustomAgentServerSettings::Custom { .. }) => {
                RegistryAction::Installed.button(button_id)
            }
        }
    }
}

impl Render for AgentRegistryPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = v_flex().px_4().size_full().overflow_y_hidden();
        let count = self.filtered_registry_indices.len();
        let content = if count == 0 {
            body.child(self.render_empty_state(cx)).into_any_element()
        } else {
            body.child(
                uniform_list("registry-entries", count, cx.processor(Self::render_agents))
                    .flex_grow_1()
                    .pb_4()
                    .track_scroll(&self.list),
            )
            .vertical_scrollbar_for(&self.list, window, cx)
            .into_any_element()
        };
        RegistryPage {
            title: TITLE,
            learn_more_url: zed_urls::acp_registry_blog,
            query_editor: self.query_editor.clone(),
            filters: self.filter.buttons(cx, |this, filter, cx| {
                this.filter = filter;
                this.filters_changed(cx);
            }),
            content,
        }
    }
}

impl EventEmitter<ItemEvent> for AgentRegistryPage {}

impl Focusable for AgentRegistryPage {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.query_editor.read(cx).focus_handle(cx)
    }
}

impl Item for AgentRegistryPage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        TITLE.into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("ACP Registry Page Opened")
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(workspace::item::ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::UpdateGlobal as _;
    use project::agent_registry_store::{RegistryAgentMetadata, RegistryBinaryAgent};

    #[gpui::test]
    fn registry_actions_follow_search_and_settings(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        cx.update(|cx| {
            let agents = ["available", "managed", "manual", "unsupported"].map(|name| {
                RegistryAgent::Binary(RegistryBinaryAgent {
                    metadata: RegistryAgentMetadata {
                        id: name.into(),
                        name: name.into(),
                        description: format!("Description of {name}").into(),
                        version: "1.0".into(),
                        repository: None,
                        website: Some(format!("https://example.test/{name}").into()),
                        license_url: None,
                        icon_path: None,
                    },
                    targets: Default::default(),
                    supports_current_platform: name != "unsupported",
                })
            });
            AgentRegistryStore::init_test_global(cx, agents.into());
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{"agent_servers": {
                            "managed": {"type": "registry"},
                            "manual": {"type": "custom", "command": "custom"}
                        }}"#,
                        cx,
                    )
                    .expect("agent settings");
            });
        });
        let (page, mut cx) = cx.add_window_view(AgentRegistryPage::new);
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        for (query, expected) in [
            ("available", "Install"),
            ("MANAGED", "Remove"),
            ("unsupported", "Unavailable"),
            ("manual", "Installed"),
        ] {
            page.update_in(cx, |page, window, cx| {
                page.query_editor
                    .update(cx, |editor, cx| editor.set_text(query, window, cx));
            });
            cx.run_until_parked_with_frame();
            let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("registry"));
            assert_eq!(tree.matches("install-agent-").count(), 1, "{query}");
            assert!(tree.contains(&format!("\"{expected}\"")), "{query}: {tree}");
        }
        let website = cx.debug_bounds("ICON-Link").expect("agent website");
        cx.simulate_click(website.center(), gpui::Modifiers::default());
        assert_eq!(
            cx.platform().opened_url().as_deref(),
            Some("https://example.test/manual")
        );
    }
}
