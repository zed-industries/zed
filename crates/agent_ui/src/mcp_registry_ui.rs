use std::time::Duration;

use context_server::ContextServerId;
use editor::EditorEvent;
use feature_flags::{FeatureFlag as _, FeatureFlagStore, McpRegistryFeatureFlag};
use fs::Fs;
use gpui::{Entity, EventEmitter, Focusable, PromptLevel, Task};
use project::{
    context_server_store::{ContextServerStatus, ContextServerStore},
    mcp_registry_store::{
        McpRegistryStore, McpRegistryUpdates, McpServerInstallation, McpbBundle,
        RegistryInputValues, RegistryMcpServer,
    },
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

mod inputs;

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
                    .on_action(cx.listener(Self::review_update))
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
            McpServerInstallation::Mcpb(package) => ("MCPB (stdio)", package.url.clone().into()),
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
        if let Some(installed) = configured.filter(|server| server.is_from_registry()) {
            let installed: ContextServerSettingsContent = installed.clone().into();
            return RegistryAction::Remove
                .button(button_id)
                .on_click(move |_, window, cx| {
                    Self::remove_server(id.clone(), installed.clone(), window, cx);
                });
        }
        let store = self.context_servers.read(cx);
        if configured.is_some() || store.server_ids().contains(&id) {
            return RegistryAction::Installed
                .button(button_id)
                .tooltip(Tooltip::text("This server ID is already in use."));
        }
        let button = RegistryAction::Install.button(button_id);
        if store.status_for_server(&id) == Some(ContextServerStatus::Starting) {
            return button.loading(true).disabled(true);
        }
        let server = server.clone();
        let context_servers = self.context_servers.clone();
        button.on_click(move |_, window, cx| {
            Self::install_server(server.clone(), None, context_servers.clone(), window, cx);
        })
    }

    fn review_update(
        workspace: &mut Workspace,
        action: &zed_actions::ReviewMcpServerUpdate,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let id = ContextServerId(action.id.clone());
        let store = workspace.project().read(cx).context_server_store();
        let Some(installed) = store.read(cx).settings_for_server(&id) else {
            return;
        };
        let Some((_, latest, _)) = McpRegistryUpdates::available_update(&id, installed, cx) else {
            return;
        };
        Self::install_server(latest.clone(), Some(installed.clone()), store, window, cx);
    }

    fn install_server(
        server: RegistryMcpServer,
        previous: Option<ContextServerSettings>,
        context_servers: Entity<ContextServerStore>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let detail = match &server.installation {
            McpServerInstallation::StreamableHttp { url } => format!("Zed will connect to {url}"),
            McpServerInstallation::Mcpb(package) => format!(
                "Zed will run the bundle from {} locally with your user permissions",
                package.url
            ),
            McpServerInstallation::Npm { package, version } => {
                format!(
                    "Zed will install and run {package}@{version} on this computer with your user permissions"
                )
            }
        };
        let (action, error_title, warning) = if let Some(old) = &previous {
            let (version, source) = match old {
                ContextServerSettings::Http {
                    registry_version: Some(version),
                    url,
                    ..
                } => (version, url),
                ContextServerSettings::Npm(server) => (&server.registry_version, &server.npm),
                ContextServerSettings::Mcpb(server) => (&server.registry_version, &server.mcpb.url),
                _ => return,
            };
            let inputs = if server.installation.preserves_inputs(old) {
                "Existing configuration and saved credentials will be reused unless changed."
            } else {
                "The destination has changed. Existing inputs and credentials will not be transferred."
            };
            let activation = if old.enabled() {
                "Zed will check the replacement before switching."
            } else {
                "This server will remain disabled."
            };
            let warning = format!(
                "Registry version: {version} → {}\nCurrently installed: {source}\n\n{detail}. {activation}\n\n{inputs}",
                server.version
            );
            ("Update", "Failed to update MCP server", warning)
        } else {
            let warning = format!(
                "{detail} and make this server’s tools available to agents across projects. Only install servers you trust."
            );
            ("Install", "Failed to install MCP server", warning)
        };
        let title = format!("{action} MCP server “{}”?", server.id);
        window
            .spawn(cx, async move |cx| {
                let mut warning = warning;
                let bundle = if let McpServerInstallation::Mcpb(package) = &server.installation {
                    let download = cx.update(|window, cx| {
                        window.prompt(
                            PromptLevel::Warning,
                            &format!("Download MCP bundle “{}” for review?", server.id),
                            Some(&format!("{}\n\nSHA-256: {}\n\nZed will verify the download and inspect the manifest before asking to run the server.", package.url, package.sha256)),
                            &["Download and Review", "Cancel"],
                            cx,
                        )
                    })?;
                    if download.await != Ok(0) || !cx.update(|_, cx| McpRegistryStore::is_enabled(cx))? {
                        return Ok(());
                    }
                    let bundle = McpbBundle::open(&server.id, &server.version, package, cx).await?;
                    warning = format!("{}\n\n{warning}", bundle.description());
                    Some(bundle)
                } else {
                    None
                };
                let mut values = match &previous {
                    Some(old) => server.saved_inputs(old, cx).await?,
                    None => RegistryInputValues::default(),
                };
                if server.inputs.is_empty() {
                    let answer = cx.update(|window, cx| {
                        window.prompt(
                            PromptLevel::Warning,
                            &title,
                            Some(&warning),
                            &[action, "Cancel"],
                            cx,
                        )
                    })?;
                    if answer.await != Ok(0) {
                        return Ok(());
                    }
                } else {
                    let mut fields = server.inputs.to_vec();
                    values.prefill(&mut fields);
                    let answer = cx.update(|window, cx| {
                        inputs::prompt(title, warning, action, fields, window, cx)
                    })?;
                    let Ok(submitted) = answer.await else {
                        return Ok(());
                    };
                    values.merge(submitted);
                }
                let result = server.install(values, previous, context_servers, cx).await;
                drop(bundle);
                result
            })
            .detach_and_prompt_err(error_title, window, cx, |_, _, _| None);
    }

    fn remove_server(
        id: ContextServerId,
        installed: ContextServerSettingsContent,
        window: &mut Window,
        cx: &mut App,
    ) {
        let remove = move |settings: &mut SettingsContent, _: &App| {
            let servers = &mut settings.project.context_servers;
            if servers.get(&id.0) == Some(&installed) {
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
    async fn review_update_requires_approval_before_changing_endpoints(cx: &mut TestAppContext) {
        crate::test_support::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn Fs>::set_global(fs.clone(), cx);
            cx.update_flags(false, vec![McpRegistryFeatureFlag::NAME.into()]);
            cx.set_http_client(FakeHttpClient::create(|request| async move {
                assert!(request.uri().path().ends_with("/versions/latest"));
                let entry = json!({"server": {
                    "name": "org.example/tools", "description": "Tools", "version": "2",
                    "remotes": [{"type": "streamable-http", "url": "https://new.test/mcp"}]
                }});
                Ok(Response::new(Json(entry).into()))
            }));
            project::context_server_store::init(cx);
            cx.observe_new(McpRegistryPage::register).detach();
            settings::update_settings_file(fs.clone(), cx, |settings, _| {
                settings.project.context_servers =
                    serde_json::from_value(json!({"org.example/tools": {
                        "url": "https://old.test/mcp", "registry_version": "1", "enabled": false,
                        "timeout": 90, "headers": {"X-Private": "only for the old server"}
                    }}))
                    .expect("installed server");
            });
        });
        let project = project::Project::test(fs.clone(), [], cx).await;
        let (_, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.run_until_parked();
        let review = zed_actions::ReviewMcpServerUpdate {
            id: "org.example/tools".into(),
        };
        let settings = fs.load(paths::settings_file()).await.expect("installed");
        cx.dispatch_action(review.clone());
        cx.run_until_parked();
        let (_, detail) = cx.pending_prompt().expect("update prompt");
        assert!(detail.contains("https://old.test/mcp"));
        assert!(detail.contains("https://new.test/mcp"));
        assert!(!detail.contains("only for the old server"));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(
            fs.load(paths::settings_file()).await.expect("untouched"),
            settings
        );

        cx.dispatch_action(review);
        cx.run_until_parked();
        cx.simulate_prompt_answer("Update");
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(matches!(ProjectSettings::get_global(cx).context_servers.get("org.example/tools"),
                Some(ContextServerSettings::Http {
                    url, enabled: false, timeout: Some(90), registry_version: Some(version), headers, ..
                }) if url == "https://new.test/mcp" && version == "2" && headers.is_empty()));
        });
    }

    #[gpui::test]
    async fn registry_install_checks_approval_inputs_and_ownership(cx: &mut TestAppContext) {
        const ID: &str = "org.example/tools";
        const URL: &str = "https://example.test/mcp";
        crate::test_support::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let project = project::Project::test(fs.clone(), [], cx).await;
        let servers = project.read_with(cx, |project, _| project.context_server_store());
        let id = ContextServerId(ID.into());
        let catalog = cx.update(|cx| {
            <dyn Fs>::set_global(fs.clone(), cx);
            cx.update_flags(false, vec![McpRegistryFeatureFlag::NAME.into()]);
            cx.set_http_client(FakeHttpClient::create(|request| async move {
                if request.uri().path() == "/v0.1/servers" {
                    let page = json!({"metadata": {}, "servers": [
                        {"server": {
                            "name": "org.example/bundle", "description": "Bundle", "version": "1",
                            "packages": [{"registryType": "mcpb", "identifier": "https://example.test/tools.mcpb",
                                "fileSha256": "a".repeat(64), "transport": {"type": "stdio"}}]
                        }},
                        {"server": {
                            "name": "org.example/local", "description": "Local", "version": "2",
                            "packages": [{"registryType": "npm", "identifier": "@scope/tools",
                                "version": "1.2.3", "transport": {"type": "stdio"}}]
                        }},
                        {"server": {
                            "name": ID, "description": "Tools", "version": "2",
                            "remotes": [{"type": "streamable-http", "url": URL, "headers": [
                                {"name": "X-Region", "isRequired": true},
                                {"name": "X-Mode", "default": "read"},
                                {"name": "Authorization", "isSecret": true}
                            ]}]
                        }}
                    ]});
                    return Ok(Response::new(Json(page).into()));
                }
                assert_eq!(request.uri(), URL);
                assert_eq!(request.headers().get("X-Region").expect("region"), "eu");
                assert_eq!(request.headers().get("X-Mode").expect("mode"), "read");
                assert!(!request.headers().contains_key("Authorization"));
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
            cx.new(|_| McpRegistryStore::default())
        });
        catalog.update(cx, |store, cx| store.search("", cx));
        let (_, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.run_until_parked();
        let entries = catalog.read_with(cx, |store, _| store.servers().to_vec());
        let [bundle, npm, http] = entries.as_slice() else {
            panic!("expected all registry entries");
        };
        let install = |cx: &mut gpui::VisualTestContext, server: &RegistryMcpServer| {
            cx.update(|window, cx| {
                McpRegistryPage::install_server(server.clone(), None, servers.clone(), window, cx);
            });
            cx.run_until_parked();
        };
        install(cx, bundle);
        let (_, detail) = cx.pending_prompt().expect("download prompt");
        assert!(detail.contains("https://example.test/tools.mcpb"));
        assert!(detail.contains(&"a".repeat(64)));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        install(cx, npm);
        let (message, detail) = cx.pending_prompt().expect("install prompt");
        assert!(message.contains("org.example/local"));
        assert!(detail.contains("@scope/tools@1.2.3"));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(!fs.is_file(paths::settings_file()).await);

        cx.simulate_accessibility_activation();
        install(cx, http);
        let form = cx.update(|window, _| window.debug_a11y_tree_json().expect("install form"));
        assert!(form.contains(URL), "{form}");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert!(!fs.is_file(paths::settings_file()).await);
        cx.simulate_input("eu");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        let installed: ContextServerSettingsContent = servers.read_with(cx, |servers, _| {
            assert!(servers.get_running_server(&id).is_some());
            let settings = servers.settings_for_server(&id).expect("installed server");
            assert!(matches!(settings, ContextServerSettings::Http {
                registry_version: Some(version), ..
            } if version == "2"));
            settings.clone().into()
        });
        let remove = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                McpRegistryPage::remove_server(id.clone(), installed.clone(), window, cx)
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
        install(cx, http);
        cx.simulate_input("eu");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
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
