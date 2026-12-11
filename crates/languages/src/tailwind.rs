use anyhow::Result;
use async_trait::async_trait;
use collections::HashMap;
use gpui::AsyncApp;
use language::{LanguageName, LspAdapter, LspAdapterDelegate, LspInstaller, Toolchain};
use lsp::{LanguageServerBinary, LanguageServerName, Uri};
use managed_resources::ManagedResourceStore;
use node_runtime::VersionStrategy;
use project::lsp_store::language_server_settings;
use semver::Version;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};
use util::{ResultExt, maybe};

#[cfg(target_os = "windows")]
const SERVER_PATH: &str =
    "node_modules/@tailwindcss/language-server/bin/tailwindcss-language-server";
#[cfg(not(target_os = "windows"))]
const SERVER_PATH: &str = "node_modules/.bin/tailwindcss-language-server";

fn server_binary_arguments(server_path: &Path) -> Vec<OsString> {
    vec![server_path.into(), "--stdio".into()]
}

pub struct TailwindLspAdapter {
    node: gpui::Entity<ManagedResourceStore>,
}

impl TailwindLspAdapter {
    const SERVER_NAME: LanguageServerName =
        LanguageServerName::new_static("tailwindcss-language-server");
    const PACKAGE_NAME: &str = "@tailwindcss/language-server";

    pub fn new(node: gpui::Entity<ManagedResourceStore>) -> Self {
        TailwindLspAdapter { node }
    }
}

impl LspInstaller for TailwindLspAdapter {
    type BinaryVersion = Version;

    async fn fetch_latest_server_version(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        cx: &mut AsyncApp,
    ) -> Result<Self::BinaryVersion> {
        crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx.clone())
            .npm_package_latest_version(Self::PACKAGE_NAME)
            .await
    }

    async fn check_if_user_installed(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        let path = delegate.which(Self::SERVER_NAME.as_ref()).await?;
        let env = delegate.shell_env().await;

        Some(LanguageServerBinary {
            path,
            env: Some(env),
            arguments: vec!["--stdio".into()],
        })
    }

    fn fetch_server_binary(
        &self,
        _latest_version: Self::BinaryVersion,
        container_dir: PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let node = crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx);

        async move {
            let server_path = container_dir.join(SERVER_PATH);

            node.npm_install_latest_packages(&container_dir, &[Self::PACKAGE_NAME])
                .await?;

            Ok(LanguageServerBinary {
                path: node.binary_path().await?,
                env: None,
                arguments: server_binary_arguments(&server_path),
            })
        }
    }

    fn check_if_version_installed(
        &self,
        version: &Self::BinaryVersion,
        container_dir: &PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<Option<LanguageServerBinary>>> + use<> {
        let node = crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx);
        let version = version.clone();
        let container_dir = container_dir.clone();

        async move {
            let server_path = container_dir.join(SERVER_PATH);

            let should_install_language_server = node
                .should_install_npm_package(
                    Self::PACKAGE_NAME,
                    &server_path,
                    &container_dir,
                    VersionStrategy::Latest(&version),
                )
                .await?;

            if should_install_language_server {
                Ok(None)
            } else {
                Ok(Some(LanguageServerBinary {
                    path: node.binary_path().await?,
                    env: None,
                    arguments: server_binary_arguments(&server_path),
                }))
            }
        }
    }

    async fn cached_server_binary(
        &self,
        container_dir: PathBuf,
        delegate: &dyn LspAdapterDelegate,
        cx: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        get_cached_server_binary(
            container_dir,
            &crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx),
        )
        .await
    }
}

#[async_trait(?Send)]
impl LspAdapter for TailwindLspAdapter {
    fn name(&self) -> LanguageServerName {
        Self::SERVER_NAME
    }

    async fn initialization_options(
        self: Arc<Self>,
        _: &Arc<dyn LspAdapterDelegate>,
        _: &mut AsyncApp,
    ) -> Result<Option<serde_json::Value>> {
        Ok(Some(json!({
            "provideFormatter": true,
        })))
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let mut tailwind_user_settings = cx.update(|cx| {
            language_server_settings(delegate.as_ref(), &Self::SERVER_NAME, cx)
                .and_then(|s| s.settings.clone())
                .unwrap_or_default()
        });

        if !tailwind_user_settings.is_object() {
            tailwind_user_settings = json!({});
        }

        if tailwind_user_settings.get("emmetCompletions").is_none() {
            tailwind_user_settings["emmetCompletions"] = Value::Bool(true);
        }

        if tailwind_user_settings.get("includeLanguages").is_none() {
            tailwind_user_settings["includeLanguages"] = json!({
                "html": "html",
                "css": "css",
                "javascript": "javascript",
                "typescript": "typescript",
                "typescriptreact": "typescriptreact",
            });
        }

        Ok(json!({
            "tailwindCSS": tailwind_user_settings
        }))
    }

    fn language_ids(&self) -> HashMap<LanguageName, String> {
        HashMap::from_iter([
            (LanguageName::new_static("Angular"), "html".to_string()),
            (LanguageName::new_static("Astro"), "astro".to_string()),
            (LanguageName::new_static("HTML"), "html".to_string()),
            (LanguageName::new_static("Gleam"), "html".to_string()),
            (LanguageName::new_static("CSS"), "css".to_string()),
            (
                LanguageName::new_static("JavaScript"),
                "javascript".to_string(),
            ),
            (
                LanguageName::new_static("TypeScript"),
                "typescript".to_string(),
            ),
            (
                LanguageName::new_static("TSX"),
                "typescriptreact".to_string(),
            ),
            (LanguageName::new_static("Svelte"), "svelte".to_string()),
            (LanguageName::new_static("Elixir"), "elixir".to_string()),
            (LanguageName::new_static("HEEx"), "heex".to_string()),
            (LanguageName::new_static("ERB"), "erb".to_string()),
            (LanguageName::new_static("HTML+ERB"), "erb".to_string()),
            (LanguageName::new_static("PHP"), "php".to_string()),
            (LanguageName::new_static("Vue.js"), "vue".to_string()),
        ])
    }
}

async fn get_cached_server_binary(
    container_dir: PathBuf,
    node: &crate::npm::NpmInstaller,
) -> Option<LanguageServerBinary> {
    maybe!(async {
        let server_path = container_dir.join(SERVER_PATH);
        anyhow::ensure!(
            server_path.exists(),
            "missing executable in directory {server_path:?}"
        );
        Ok(LanguageServerBinary {
            path: node.binary_path().await?,
            env: None,
            arguments: server_binary_arguments(&server_path),
        })
    })
    .await
    .log_err()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{AppContext as _, TestAppContext, UpdateGlobal};
    use project::{Project, lsp_store::LocalLspAdapterDelegate};
    use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
    use std::path::Path;
    use util::{path, rel_path::RelPath};

    #[gpui::test]
    async fn test_workspace_configuration_defaults(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
        });

        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/project"));
        fs.insert_tree(root, json!({"index.html": ""})).await;
        let project = Project::test(fs, [root], cx).await;
        let (worktree_id, delegate) = project.update(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().expect("test worktree");
            let worktree_id = worktree.read(cx).id();
            let delegate: Arc<dyn LspAdapterDelegate> =
                project.lsp_store().update(cx, |store, cx| {
                    LocalLspAdapterDelegate::from_local_lsp(
                        store.as_local().expect("local test project"),
                        &worktree,
                        cx,
                    )
                });
            (worktree_id, delegate)
        });
        let adapter = Arc::new(TailwindLspAdapter::new(
            cx.new(|_| ManagedResourceStore::default()),
        ));

        for (settings, expected_emmet) in [
            (json!(false), true),
            (json!([]), true),
            (json!({"emmetCompletions": false}), false),
        ] {
            let contents =
                json!({"lsp": {"tailwindcss-language-server": {"settings": settings}}}).to_string();
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store
                        .set_local_settings(
                            worktree_id,
                            LocalSettingsPath::InWorktree(RelPath::empty().into()),
                            LocalSettingsKind::Settings,
                            Some(&contents),
                            cx,
                        )
                        .expect("valid local settings");
                });
            });

            let config = adapter
                .clone()
                .workspace_configuration(&delegate, None, None, &mut cx.to_async())
                .await
                .expect("Tailwind workspace configuration");
            assert_eq!(config["tailwindCSS"]["emmetCompletions"], expected_emmet);
            assert_eq!(config["tailwindCSS"]["includeLanguages"]["html"], "html");
        }
    }
}
