use std::path::PathBuf;
use std::sync::Arc;

use client::{Client, ProxySettings, RefreshLlmTokenListener, UserStore};
use db::AppDatabase;
use extension::ExtensionHostProxy;
use fs::RealFs;
use gpui::http_client::read_proxy_from_env;
use gpui::{App, AppContext as _, Entity};
use gpui_tokio::Tokio;
use language::LanguageRegistry;
use language_extension::LspAccess;
use managed_resources::ManagedResourceStore;
use node_runtime::{NodeBinaryOptions, Npm};
use project::project_settings::ProjectSettings;
use prompt_store::PromptBuilder;
use release_channel::{AppCommitSha, AppVersion};
use reqwest_client::ReqwestClient;
use settings::{Settings, SettingsStore};
use util::ResultExt as _;

pub struct AgentCliAppState {
    pub languages: Arc<LanguageRegistry>,
    pub client: Arc<Client>,
    pub user_store: Entity<UserStore>,
    pub fs: Arc<dyn fs::Fs>,
    pub managed_resources: Entity<ManagedResourceStore>,
}

pub fn init(cx: &mut App) -> Arc<AgentCliAppState> {
    let app_commit_sha = option_env!("ZED_COMMIT_SHA").map(|s| AppCommitSha::new(s.to_owned()));

    let app_version = AppVersion::load(
        env!("ZED_PKG_VERSION"),
        option_env!("ZED_BUILD_ID"),
        app_commit_sha,
    );

    release_channel::init(app_version.clone(), cx);
    gpui_tokio::init(cx);

    let settings_store = SettingsStore::new(cx, &settings::default_settings());
    cx.set_global(settings_store);
    theme_settings::init(theme::LoadThemes::JustBase, cx);

    let user_agent = format!(
        "Zed Agent CLI/{} ({}; {})",
        app_version,
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let proxy_str = ProxySettings::get_global(cx).proxy.to_owned();
    let proxy_url = proxy_str
        .as_ref()
        .and_then(|input| input.parse().ok())
        .or_else(read_proxy_from_env);
    let http = {
        let _guard = Tokio::handle(cx).enter();
        ReqwestClient::proxy_and_user_agent(proxy_url, &user_agent)
            .expect("could not start HTTP client")
    };
    cx.set_http_client(Arc::new(http));

    let client = Client::production(cx);
    cx.set_http_client(client.http_client());

    let app_db = AppDatabase::new();
    cx.set_global(app_db);

    let git_binary_path = None;
    let fs = RealFs::new(git_binary_path, cx.background_executor().clone());
    <dyn fs::Fs>::set_global(fs.clone(), cx);

    let mut languages = LanguageRegistry::new(cx.background_executor().clone());
    languages.set_language_server_download_dir(paths::languages_dir().clone());
    let languages = Arc::new(languages);

    let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));

    extension::init(cx);

    let (mut node_options_tx, node_options_rx) = watch::channel(None);
    cx.observe_global::<SettingsStore>(move |cx| {
        let settings = &ProjectSettings::get_global(cx).node;
        let options = NodeBinaryOptions {
            allow_path_lookup: !settings.ignore_system_version,
            allow_binary_download: true,
            use_paths: settings.path.as_ref().map(|node_path| {
                let node_path = PathBuf::from(shellexpand::tilde(node_path).as_ref());
                let npm_path = settings
                    .npm_path
                    .as_ref()
                    .map(|path| PathBuf::from(shellexpand::tilde(&path).as_ref()));
                (
                    node_path.clone(),
                    npm_path.unwrap_or_else(|| {
                        let base_path = PathBuf::new();
                        node_path.parent().unwrap_or(&base_path).join("npm")
                    }),
                )
            }),
        };
        node_options_tx.send(Some(options)).log_err();
    })
    .detach();
    let managed_resources = cx.new(|cx| {
        ManagedResourceStore::new(
            cx.global::<SettingsStore>()
                .raw_default_settings()
                .experimental_permissions
                .clone()
                .unwrap_or_default()
                .into(),
            |_, _| gpui::Task::ready(managed_resources::ResourcePermission::Denied),
        )
    });
    managed_resources.update(cx, |store, _| {
        Npm::register(store, client.http_client(), None, node_options_rx)
    });

    let extension_host_proxy = ExtensionHostProxy::global(cx);
    debug_adapter_extension::init(extension_host_proxy.clone(), cx);
    language_extension::init(LspAccess::Noop, extension_host_proxy, languages.clone());
    language_model::init(cx);
    RefreshLlmTokenListener::register(client.clone(), user_store.clone(), cx);
    language_models::init(user_store.clone(), client.clone(), cx);
    languages::init(languages.clone(), fs.clone(), managed_resources.clone(), cx);
    prompt_store::init(cx);
    terminal_view::init(cx);

    // The eval CLI runs headless with no controlling TTY, so PTY allocation and
    // acquiring a controlling terminal fail with `ENOTTY`. Tell the agent to run
    // its terminal commands without a PTY (and non-interactively) instead.
    cx.set_global(acp_thread::HeadlessTerminal(true));

    let stdout_is_a_pty = false;
    let prompt_builder = PromptBuilder::load(fs.clone(), stdout_is_a_pty, cx);
    agent_ui::init(
        fs.clone(),
        prompt_builder,
        languages.clone(),
        true,
        true,
        cx,
    );

    Arc::new(AgentCliAppState {
        languages,
        client,
        user_store,
        fs,
        managed_resources,
    })
}
