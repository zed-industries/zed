mod acp;
mod custom;

#[cfg(any(test, feature = "test-support"))]
pub mod e2e_tests;

use client::ProxySettings;
use collections::{HashMap, HashSet};
pub use custom::*;
use fs::Fs;
use http_client::read_no_proxy_from_env;
use project::{AgentId, Project, agent_server_store::AgentServerStore};

use acp_thread::AgentConnection;
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, AppContext, Entity, Task};
use settings::{AgentConfigOptionValue, SettingsStore};
use std::{any::Any, rc::Rc, sync::Arc};

#[cfg(any(test, feature = "test-support"))]
pub use acp::test_support::{
    FakeAcpAgentServer, FakeAcpConnectionHarness, connect_fake_acp_connection,
};
pub use acp::{
    AcpConnection, AcpDebugMessage, AcpDebugMessageContent, AcpDebugMessageDirection,
    AcpV2Connection, DecodedTerminalNotification, DecodedTerminalUpdate,
    GEMINI_TERMINAL_AUTH_METHOD_ID, v2_terminal_client_builder,
};

pub struct AgentServerDelegate {
    store: Entity<AgentServerStore>,
    new_version_available: Option<watch::Sender<Option<String>>>,
    loading_status: Option<watch::Sender<Option<String>>>,
}

impl AgentServerDelegate {
    pub fn new(
        store: Entity<AgentServerStore>,
        new_version_tx: Option<watch::Sender<Option<String>>>,
        loading_status_tx: Option<watch::Sender<Option<String>>>,
    ) -> Self {
        Self {
            store,
            new_version_available: new_version_tx,
            loading_status: loading_status_tx,
        }
    }
}

pub trait AgentServer: Send {
    fn logo(&self) -> ui::IconName;
    fn agent_id(&self) -> AgentId;
    fn connect(
        &self,
        delegate: AgentServerDelegate,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<Result<Rc<dyn AgentConnection>>>;

    fn into_any(self: Rc<Self>) -> Rc<dyn Any>;

    fn default_mode(&self, _cx: &App) -> Option<acp_v2::SessionConfigValueId> {
        None
    }

    fn set_default_mode(
        &self,
        _mode_id: Option<acp_v2::SessionConfigValueId>,
        _fs: Arc<dyn Fs>,
        _cx: &mut App,
    ) {
    }

    fn default_config_option(&self, _config_id: &str, _cx: &App) -> Option<AgentConfigOptionValue> {
        None
    }

    fn set_default_config_option(
        &self,
        _config_id: &str,
        _value: Option<AgentConfigOptionValue>,
        _fs: Arc<dyn Fs>,
        _cx: &mut App,
    ) {
    }

    fn favorite_config_option_value_ids(
        &self,
        _config_id: &acp_v2::SessionConfigId,
        _cx: &mut App,
    ) -> HashSet<acp_v2::SessionConfigValueId> {
        HashSet::default()
    }

    fn toggle_favorite_config_option_value(
        &self,
        _config_id: acp_v2::SessionConfigId,
        _value_id: acp_v2::SessionConfigValueId,
        _should_be_favorite: bool,
        _fs: Arc<dyn Fs>,
        _cx: &App,
    ) {
    }
}

impl dyn AgentServer {
    pub fn downcast<T: 'static + AgentServer + Sized>(self: Rc<Self>) -> Option<Rc<T>> {
        self.into_any().downcast().ok()
    }
}

/// Load the default proxy environment variables to pass through to the agent
pub fn load_proxy_env(cx: &mut App) -> HashMap<String, String> {
    let proxy_url = cx
        .read_global(|settings: &SettingsStore, _| settings.get::<ProxySettings>(None).proxy_url());
    let no_proxy = read_no_proxy_from_env();
    proxy_environment(
        proxy_url.as_ref().map(|url| url.as_str()),
        no_proxy.as_deref(),
    )
}

fn proxy_environment(proxy_url: Option<&str>, no_proxy: Option<&str>) -> HashMap<String, String> {
    let mut env = HashMap::default();

    if let Some(proxy_url) = proxy_url {
        for env_var in [
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
        ] {
            env.insert(env_var.to_owned(), proxy_url.to_owned());
        }
    }

    if let Some(no_proxy) = no_proxy {
        for env_var in ["NO_PROXY", "no_proxy"] {
            env.insert(env_var.to_owned(), no_proxy.to_owned());
        }
    } else if proxy_url.is_some() {
        // We sometimes need local MCP servers that we don't want to proxy
        for env_var in ["NO_PROXY", "no_proxy"] {
            env.insert(env_var.to_owned(), "localhost,127.0.0.1".to_owned());
        }
    }

    env
}

#[cfg(test)]
mod tests {
    use super::proxy_environment;

    #[test]
    fn proxy_environment_sets_all_proxy_aliases() {
        let environment = proxy_environment(Some("http://127.0.0.1:8080"), None);

        for variable in [
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
        ] {
            assert_eq!(
                environment.get(variable).map(String::as_str),
                Some("http://127.0.0.1:8080")
            );
        }
        assert_eq!(
            environment.get("NO_PROXY").map(String::as_str),
            Some("localhost,127.0.0.1")
        );
        assert_eq!(
            environment.get("no_proxy").map(String::as_str),
            Some("localhost,127.0.0.1")
        );
    }

    #[test]
    fn proxy_environment_preserves_no_proxy_aliases() {
        let environment = proxy_environment(Some("socks5h://127.0.0.1:1080"), Some("example.com"));

        assert_eq!(
            environment.get("NO_PROXY").map(String::as_str),
            Some("example.com")
        );
        assert_eq!(
            environment.get("no_proxy").map(String::as_str),
            Some("example.com")
        );
    }
}
