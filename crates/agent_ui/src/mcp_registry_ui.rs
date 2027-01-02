use std::time::Duration;

use context_server::ContextServerId;
use editor::EditorEvent;
use feature_flags::{FeatureFlag as _, FeatureFlagStore, McpRegistryFeatureFlag};
use fs::Fs;
use gpui::{Entity, EventEmitter, Focusable, PromptLevel, Task};
use project::{
    context_server_store::ContextServerStore,
    mcp_registry_store::{McpRegistryStore, McpServerInstallation, RegistryMcpServer},
    project_settings::{ContextServerSettings, ProjectSettings},
};
use settings::{
    ContextServerSettingsContent, Settings as _, SettingsContent,
    update_settings_file_with_completion,
};
use ui::{Chip, Tooltip, prelude::*};
use workspace::{
    Workspace,
    item::{Item, ItemEvent},
    notifications::DetachAndPromptErr as _,
};

use crate::ui::registry::{self, RegistryAction, RegistryCard, RegistryPage};

const TITLE: &str = "MCP Registry";
const SEARCH_DELAY: Duration = Duration::from_millis(250);

pub(crate) struct McpRegistryPage {
    store: Entity<McpRegistryStore>,
    context_servers: Entity<ContextServerStore>,
    page: RegistryPage,
    pending_search: Option<Task<()>>,
}

impl McpRegistryPage {
    pub(crate) fn register(
        workspace: &mut Workspace,
        _window: Option<&mut Window>,
        cx: &mut Context<Workspace>,
    ) {
        McpRegistryFeatureFlag::watch(cx);
        workspace.register_action_renderer(|div, _, _, cx| {
            div.when(McpRegistryStore::is_enabled(cx), |div| {
                div.on_action(cx.listener(Self::open))
            })
        });
    }

    fn open(
        workspace: &mut Workspace,
        _: &zed_actions::McpRegistry,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if let Some(page) = workspace.item_of_type::<Self>(cx) {
            workspace.activate_item(&page, true, true, window, cx);
        } else {
            let context_servers = workspace.project().read(cx).context_server_store();
            let page = cx.new(|cx| Self::new(context_servers, window, cx));
            workspace.add_item_to_active_pane(Box::new(page), None, true, window, cx);
        }
    }

    fn new(
        context_servers: Entity<ContextServerStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let page = RegistryPage::new(
            TITLE,
            "Search the public MCP registry by name...",
            |_| "https://modelcontextprotocol.io/registry/about".into(),
            window,
            cx,
        );
        let store = cx.new(|_| McpRegistryStore::default());
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        cx.observe(&context_servers, |_, _, cx| cx.notify())
            .detach();
        cx.subscribe(&page.query_editor, |this, _, event, cx| {
            if matches!(event, EditorEvent::Edited { .. }) {
                this.pending_search = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(SEARCH_DELAY).await;
                    this.update(cx, Self::search).ok();
                }));
                cx.notify();
            }
        })
        .detach();
        cx.observe_global::<FeatureFlagStore>(|_, cx| {
            if !McpRegistryStore::is_enabled(cx) {
                cx.emit(ItemEvent::CloseItem);
            }
        })
        .detach();

        store.update(cx, |store, cx| store.search("", cx));
        Self {
            store,
            context_servers,
            page,
            pending_search: None,
        }
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        self.pending_search = None;
        self.page.reset_scroll();
        let query = self.page.query_editor.read(cx).text(cx);
        self.store.update(cx, |store, cx| store.search(&query, cx));
    }

    fn registry_card(&self, index: usize, cx: &App) -> Option<RegistryCard> {
        let server = self.store.read(cx).servers().get(index)?;
        let (method, source) = match &server.installation {
            McpServerInstallation::StreamableHttp { url } => ("Streamable HTTP", url.clone()),
            McpServerInstallation::Npm { package, version } => {
                ("npm (stdio)", format!("{package}@{version}").into())
            }
        };
        Some(RegistryCard {
            id: server.id.clone(),
            name: server.display_name().clone(),
            version: server.version.clone(),
            description: server.description.clone(),
            icon: Icon::new(IconName::Server),
            warning: None,
            method: Some(Chip::new(method).tooltip(Tooltip::text(source.clone()))),
            action: self
                .install_button(server, cx)
                .aria_description(format!("{method}: {source}")),
            repository: server.repository.clone(),
            website: server.website.clone(),
            license_url: None,
        })
    }

    fn install_button(&self, server: &RegistryMcpServer, cx: &App) -> Button {
        let id = ContextServerId(server.id.clone().into());
        let button_id = "install-mcp-server";
        let configured = ProjectSettings::get_global(cx).context_servers.get(&id.0);
        if let Some(ContextServerSettings::Http {
            registry_version: Some(_),
            url,
            ..
        }) = configured
        {
            let url = url.clone();
            return RegistryAction::Remove
                .button(button_id)
                .on_click(move |_, window, cx| {
                    Self::remove_http_server(id.clone(), url.clone(), window, cx);
                });
        }
        if configured.is_some() || self.context_servers.read(cx).server_ids().contains(&id) {
            return RegistryAction::Installed
                .button(button_id)
                .tooltip(Tooltip::text("This server ID is already in use."));
        }
        let McpServerInstallation::StreamableHttp { url } = &server.installation else {
            return RegistryAction::Unavailable
                .button(button_id)
                .tooltip(Tooltip::text("npm installation is not available yet."));
        };
        let url = url.clone();
        let version = server.version.clone();
        let context_servers = self.context_servers.clone();
        RegistryAction::Install
            .button(button_id)
            .on_click(move |_, window, cx| {
                Self::install_http_server(
                    id.clone(),
                    url.clone(),
                    version.clone(),
                    context_servers.clone(),
                    window,
                    cx,
                );
            })
    }

    fn install_http_server(
        id: ContextServerId,
        url: SharedString,
        version: SharedString,
        context_servers: Entity<ContextServerStore>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Install MCP server “{id}”?"),
            Some(&format!(
                "Zed will connect to {url} and make this server’s tools available to agents across projects. Only install servers you trust."
            )),
            &["Install", "Cancel"],
            cx,
        );
        let install = move |settings: &mut SettingsContent, cx: &App| {
            // A server or extension may have been added while the prompt was open.
            if !McpRegistryStore::is_enabled(cx)
                || context_servers.read(cx).server_ids().contains(&id)
            {
                return;
            }
            let servers = &mut settings.project.context_servers;
            servers
                .entry(id.0)
                .or_insert_with(|| ContextServerSettingsContent::Http {
                    enabled: true,
                    url: url.into(),
                    registry_version: Some(version.into()),
                    headers: Default::default(),
                    timeout: None,
                    oauth: None,
                });
        };
        window
            .spawn(cx, async move |cx| {
                if answer.await != Ok(0) {
                    return Ok(());
                }
                cx.update(|_, cx| {
                    update_settings_file_with_completion(<dyn Fs>::global(cx), cx, install)
                })?
                .await?
            })
            .detach_and_prompt_err("Failed to install MCP server", window, cx, |_, _, _| None);
    }

    fn remove_http_server(id: ContextServerId, url: String, window: &mut Window, cx: &mut App) {
        let remove = move |settings: &mut SettingsContent, _: &App| {
            let servers = &mut settings.project.context_servers;
            if let Some(ContextServerSettingsContent::Http {
                registry_version: Some(_),
                url: current_url,
                ..
            }) = servers.get(&id.0)
                && *current_url == url
            {
                servers.remove(&id.0);
            }
        };
        let completion = update_settings_file_with_completion(<dyn Fs>::global(cx), cx, remove);
        cx.spawn(async move |_| completion.await?)
            .detach_and_prompt_err("Failed to remove MCP server", window, cx, |_, _, _| None);
    }
}

impl Render for McpRegistryPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let searching = self.pending_search.is_some();
        let count = if searching { 0 } else { store.servers().len() };
        let footer = if searching || store.is_fetching() {
            Some(registry::status("Loading servers..."))
        } else if let Some(error) = store.fetch_error() {
            Some(registry::error(
                "Failed to load the MCP registry.",
                error,
                cx.listener(|this, _, _, cx| {
                    if this.store.read(cx).has_more() {
                        this.store.update(cx, McpRegistryStore::load_more);
                    } else {
                        this.search(cx);
                    }
                }),
            ))
        } else if store.query_too_short() {
            Some(registry::status("Enter at least 3 characters to search."))
        } else if count == 0 {
            Some(registry::status("No supported MCP servers found."))
        } else if store.has_more() {
            let load_more = Button::new("load-more-mcp-servers", "Load More")
                .style(ButtonStyle::Outlined)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.store.update(cx, McpRegistryStore::load_more);
                }));
            Some(h_flex().justify_center().py_2().child(load_more))
        } else {
            None
        };
        self.page
            .render(count, None, footer, window, cx, Self::registry_card)
    }
}

impl EventEmitter<ItemEvent> for McpRegistryPage {}

impl Focusable for McpRegistryPage {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.page.query_editor.read(cx).focus_handle(cx)
    }
}

impl Item for McpRegistryPage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        TITLE.into()
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use feature_flags::FeatureFlagAppExt as _;
    use gpui::TestAppContext;
    use http_client::{FakeHttpClient, Json, Response};
    use serde_json::json;
    use workspace::MultiWorkspace;
    use zed_actions::McpRegistry;

    #[gpui::test]
    async fn remote_install_requires_approval_and_uses_the_saved_endpoint(cx: &mut TestAppContext) {
        const ID: &str = "org.example/tools";
        const URL: &str = "https://example.test/mcp";
        crate::test_support::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let project = project::Project::test(fs.clone(), [], cx).await;
        let servers = project.read_with(cx, |project, _| project.context_server_store());
        cx.update(|cx| {
            <dyn Fs>::set_global(fs.clone(), cx);
            cx.update_flags(false, vec![McpRegistryFeatureFlag::NAME.into()]);
            cx.set_http_client(FakeHttpClient::create(|request| async move {
                assert_eq!(request.uri(), URL);
                let body = json!({
                    "jsonrpc": "2.0", "id": 0,
                    "result": {
                        "protocolVersion": "2024-11-05", "capabilities": {},
                        "serverInfo": {"name": "tools", "version": "2"}
                    }
                });
                Ok(Response::builder()
                    .header("Content-Type", "application/json")
                    .body(Json(body).into())?)
            }));
        });
        let cx = cx.add_empty_window();
        let id = ContextServerId(ID.into());
        let install = |cx: &mut gpui::VisualTestContext, answer| {
            cx.update(|window, cx| {
                McpRegistryPage::install_http_server(
                    id.clone(),
                    URL.into(),
                    "2".into(),
                    servers.clone(),
                    window,
                    cx,
                );
            });
            let (message, detail) = cx.pending_prompt().expect("install prompt");
            assert!(message.contains(ID));
            assert!(detail.contains(URL));
            cx.simulate_prompt_answer(answer);
            cx.run_until_parked();
        };
        install(cx, "Cancel");
        assert!(!fs.is_file(paths::settings_file()).await);
        install(cx, "Install");
        servers.read_with(cx, |servers, _| {
            assert!(servers.get_running_server(&id).is_some());
            assert!(matches!(
                servers.settings_for_server(&id),
                Some(ContextServerSettings::Http { registry_version: Some(version), .. })
                    if version == "2"
            ));
        });
        let remove = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                McpRegistryPage::remove_http_server(id.clone(), URL.into(), window, cx)
            });
            cx.run_until_parked();
        };
        remove(cx);
        servers.read_with(cx, |servers, _| {
            assert!(servers.settings_for_server(&id).is_none());
            assert!(servers.get_server(&id).is_none());
        });

        // A manual entry written after the card rendered must survive either stale action.
        let custom = json!({"context_servers": {ID: {"url": URL, "enabled": false}}});
        fs.insert_file(paths::settings_file(), custom.to_string().into_bytes())
            .await;
        install(cx, "Install");
        remove(cx);
        assert_eq!(
            fs.load(paths::settings_file()).await.expect("settings"),
            custom.to_string()
        );
    }

    #[gpui::test]
    async fn registry_action_tracks_availability_and_reuses_the_tab(cx: &mut TestAppContext) {
        crate::test_support::init_test(cx);
        let project = project::Project::test(project::FakeFs::new(cx.executor()), [], cx).await;
        cx.update(|cx| {
            FeatureFlagStore::init(cx);
            cx.observe_new(McpRegistryPage::register).detach();
            cx.set_http_client(FakeHttpClient::with_404_response());
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.is_action_available(&McpRegistry, cx)));
        cx.update(|_, cx| cx.update_flags(false, vec![McpRegistryFeatureFlag::NAME.into()]));
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.is_action_available(&McpRegistry, cx)));
        cx.dispatch_action(McpRegistry);
        cx.dispatch_action(McpRegistry);
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<McpRegistryPage>(cx).count(), 1);
        });

        cx.update(|_, cx| {
            use settings::Settings as _;
            project::DisableAiSettings::override_global(
                project::DisableAiSettings { disable_ai: true },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.is_action_available(&McpRegistry, cx)));
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<McpRegistryPage>(cx).count(), 0);
        });
    }

    #[gpui::test]
    async fn registry_search_waits_for_the_last_edit(cx: &mut TestAppContext) {
        crate::test_support::init_test(cx);
        let project = project::Project::test(project::FakeFs::new(cx.executor()), [], cx).await;
        let context_servers = project.read_with(cx, |project, _| project.context_server_store());
        cx.update(|cx| {
            cx.update_flags(false, vec![McpRegistryFeatureFlag::NAME.into()]);
            cx.set_http_client(FakeHttpClient::create(|request| async move {
                let page = match request.uri().query() {
                    Some("version=latest") => json!({"servers": [], "metadata": {}}),
                    Some("version=latest&search=tools") => json!({
                        "servers": [{"server": {
                            "name": "org.example/tools", "description": "Local", "version": "2",
                            "packages": [{"registryType": "npm", "identifier": "tools",
                                "version": "1.0.0", "transport": {"type": "stdio"}}]
                        }}],
                        "metadata": {}
                    }),
                    other => panic!("unexpected query: {other:?}"),
                };
                Ok(Response::new(Json(page).into()))
            }));
        });
        let (page, cx) =
            cx.add_window_view(|window, cx| McpRegistryPage::new(context_servers, window, cx));
        cx.simulate_accessibility_activation();
        cx.focus(&page);
        cx.simulate_input("too");
        cx.simulate_input("ls");
        cx.executor().advance_clock(SEARCH_DELAY);
        cx.run_until_parked();
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("registry"));
        assert!(tree.contains("org.example/tools"), "{tree}");
        assert!(tree.contains("npm (stdio): tools@1.0.0"), "{tree}");
    }
}
