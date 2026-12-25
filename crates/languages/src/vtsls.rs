use anyhow::Result;
use async_trait::async_trait;
use collections::HashMap;
use gpui::AsyncApp;
use language::{
    LanguageName, LspAdapter, LspAdapterDelegate, LspInstaller, PromptResponseContext, Toolchain,
    language_settings::AllLanguageSettings,
};
use lsp::{CodeActionKind, LanguageServerBinary, LanguageServerName, Uri};
use managed_resources::ManagedResourceStore;
use node_runtime::VersionStrategy;
use project::{Fs, lsp_store::language_server_settings};
use regex::{Captures, Regex};
use semver::Version;
use serde_json::Value;
use serde_json::json;
use settings::{Settings, SettingsLocation, update_settings_file};
use std::{
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use util::{ResultExt, maybe, merge_json_value_into, rel_path::RelPath};

const ACTION_ALWAYS: &str = "Always";
const ACTION_NEVER: &str = "Never";
const UPDATE_IMPORTS_MESSAGE_PATTERN: &str = "Update imports for";
const VTSLS_SERVER_NAME: &str = "vtsls";

fn typescript_server_binary_arguments(server_path: &Path) -> Vec<OsString> {
    vec![server_path.into(), "--stdio".into()]
}

pub struct VtslsLspAdapter {
    node: gpui::Entity<ManagedResourceStore>,
    fs: Arc<dyn Fs>,
}

impl VtslsLspAdapter {
    const PACKAGE_NAME: &'static str = "@vtsls/language-server";
    const SERVER_PATH: &'static str = "node_modules/@vtsls/language-server/bin/vtsls.js";

    const TYPESCRIPT_TSDK_PATH: &'static str = "node_modules/typescript/lib";
    const TYPESCRIPT_YARN_TSDK_PATH: &'static str = ".yarn/sdks/typescript/lib";

    pub fn new(node: gpui::Entity<ManagedResourceStore>, fs: Arc<dyn Fs>) -> Self {
        VtslsLspAdapter { node, fs }
    }

    async fn tsdk_path(&self, adapter: &Arc<dyn LspAdapterDelegate>) -> Option<&'static str> {
        let yarn_sdk = adapter
            .worktree_root_path()
            .join(Self::TYPESCRIPT_YARN_TSDK_PATH);

        let tsdk_path = if self.fs.is_dir(&yarn_sdk).await {
            Self::TYPESCRIPT_YARN_TSDK_PATH
        } else {
            Self::TYPESCRIPT_TSDK_PATH
        };

        // vtsls doesn't support TypeScript 7+, which no longer ships `tsserver.js`.
        if self
            .fs
            .is_file(
                &adapter
                    .worktree_root_path()
                    .join(tsdk_path)
                    .join("tsserver.js"),
            )
            .await
        {
            Some(tsdk_path)
        } else {
            None
        }
    }

    pub fn enhance_diagnostic_message(message: &str) -> Option<String> {
        static QUOTED_REGEX: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(^|[^[:alnum:]_'])'([^']*)'([^[:alnum:]_']|$)")
                .expect("Failed to create REGEX")
        });

        let result = QUOTED_REGEX
            .replace_all(message, |caps: &Captures| {
                format!("{}`{}`{}", &caps[1], &caps[2], &caps[3])
            })
            .to_string();

        Some(result)
    }
}

const SERVER_NAME: LanguageServerName = LanguageServerName::new_static("vtsls");

impl LspInstaller for VtslsLspAdapter {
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
        let env = delegate.shell_env().await;
        let path = delegate.which(SERVER_NAME.as_ref()).await?;
        Some(LanguageServerBinary {
            path: path.clone(),
            arguments: typescript_server_binary_arguments(&path),
            env: Some(env),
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
            let server_path = container_dir.join(Self::SERVER_PATH);

            node.npm_install_latest_packages(&container_dir, &[Self::PACKAGE_NAME])
                .await?;

            Ok(LanguageServerBinary {
                path: node.binary_path().await?,
                env: None,
                arguments: typescript_server_binary_arguments(&server_path),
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
        let server_version = version.clone();
        let container_dir = container_dir.clone();

        async move {
            let server_path = container_dir.join(Self::SERVER_PATH);

            if node
                .should_install_npm_package(
                    Self::PACKAGE_NAME,
                    &server_path,
                    &container_dir,
                    VersionStrategy::Latest(&server_version),
                )
                .await?
            {
                return Ok(None);
            }

            Ok(Some(LanguageServerBinary {
                path: node.binary_path().await?,
                env: None,
                arguments: typescript_server_binary_arguments(&server_path),
            }))
        }
    }

    async fn cached_server_binary(
        &self,
        container_dir: PathBuf,
        delegate: &dyn LspAdapterDelegate,
        cx: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        get_cached_ts_server_binary(
            container_dir,
            &crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx),
        )
        .await
    }
}

#[async_trait(?Send)]
impl LspAdapter for VtslsLspAdapter {
    fn name(&self) -> LanguageServerName {
        SERVER_NAME
    }

    fn code_action_kinds(&self) -> Option<Vec<CodeActionKind>> {
        Some(vec![
            CodeActionKind::QUICKFIX,
            CodeActionKind::REFACTOR,
            CodeActionKind::REFACTOR_EXTRACT,
            CodeActionKind::SOURCE,
        ])
    }

    async fn label_for_completion(
        &self,
        item: &lsp::CompletionItem,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        use lsp::CompletionItemKind as Kind;
        let label_len = item.label.len();
        let grammar = language.grammar()?;
        let highlight_id = match item.kind? {
            Kind::CLASS | Kind::INTERFACE | Kind::ENUM => grammar.highlight_id_for_name("type"),
            Kind::CONSTRUCTOR => grammar.highlight_id_for_name("type"),
            Kind::CONSTANT => grammar.highlight_id_for_name("constant"),
            Kind::FUNCTION | Kind::METHOD => grammar.highlight_id_for_name("function"),
            Kind::PROPERTY | Kind::FIELD => grammar.highlight_id_for_name("property"),
            Kind::VARIABLE => grammar.highlight_id_for_name("variable"),
            _ => None,
        }?;

        let text = if let Some(description) = item
            .label_details
            .as_ref()
            .and_then(|label_details| label_details.description.as_ref())
        {
            format!("{} {}", item.label, description)
        } else if let Some(detail) = &item.detail {
            format!("{} {}", item.label, detail)
        } else {
            item.label.clone()
        };
        Some(language::CodeLabel::filtered(
            text,
            label_len,
            item.filter_text.as_deref(),
            vec![(0..label_len, highlight_id)],
        ))
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let tsdk_path = self.tsdk_path(delegate).await;
        let config = serde_json::json!({
            "tsdk": tsdk_path,
            "suggest": {
                "completeFunctionCalls": true
            },
            "inlayHints": {
                "parameterNames": {
                    "enabled": "all",
                    "suppressWhenArgumentMatchesName": false
                },
                "parameterTypes": {
                    "enabled": true
                },
                "variableTypes": {
                    "enabled": true,
                    "suppressWhenTypeMatchesName": false
                },
                "propertyDeclarationTypes": {
                    "enabled": true
                },
                "functionLikeReturnTypes": {
                    "enabled": true
                },
                "enumMemberValues": {
                    "enabled": true
                }
            },
            "implementationsCodeLens": {
                "enabled": true,
                "showOnAllClassMethods": true,
                "showOnInterfaceMethods": true
            },
            "referencesCodeLens": {
                "enabled": true,
                "showOnAllFunctions": true
            },
            "tsserver": {
                "maxTsServerMemory": 8192
            },
        });

        // `.editorconfig` sections match file paths, so none of them apply to the worktree root.
        // vtsls keeps one value per language, so rules scoped to a subdirectory can't reach it.
        let typescript_path = RelPath::from_unix_str("file.ts")?;
        let javascript_path = RelPath::from_unix_str("file.js")?;
        let (typescript_format, javascript_format) = cx.update(|cx| {
            let format_settings = |language_name: &'static str, path: &RelPath| {
                let location = Some(SettingsLocation {
                    worktree_id: delegate.worktree_id(),
                    path,
                });
                let language_settings = AllLanguageSettings::get(location, cx).language(
                    location,
                    Some(&LanguageName::new_static(language_name)),
                    cx,
                );
                json!({
                    "indentSize": language_settings.tab_size,
                    "tabSize": language_settings.tab_size,
                    "convertTabsToSpaces": !language_settings.hard_tabs,
                })
            };
            (
                format_settings("TypeScript", typescript_path),
                format_settings("JavaScript", javascript_path),
            )
        });

        let mut default_workspace_configuration = serde_json::json!({
            "typescript": config,
            "javascript": config,
            "vtsls": {
                "typescript": { "format": typescript_format },
                "javascript": { "format": javascript_format },
                "experimental": {
                    "completion": {
                        "enableServerSideFuzzyMatch": true,
                        "entriesLimit": 5000,
                    }
                },
               "autoUseWorkspaceTsdk": true
            }
        });

        let override_options = cx.update(|cx| {
            language_server_settings(delegate.as_ref(), &SERVER_NAME, cx)
                .and_then(|s| s.settings.clone())
        });

        if let Some(override_options) = override_options {
            merge_json_value_into(override_options, &mut default_workspace_configuration)
        }

        Ok(default_workspace_configuration)
    }

    fn diagnostic_message_to_markdown(&self, message: &str) -> Option<String> {
        VtslsLspAdapter::enhance_diagnostic_message(message)
    }

    fn language_ids(&self) -> HashMap<LanguageName, String> {
        HashMap::from_iter([
            (LanguageName::new_static("TypeScript"), "typescript".into()),
            (LanguageName::new_static("JavaScript"), "javascript".into()),
            (LanguageName::new_static("TSX"), "typescriptreact".into()),
        ])
    }

    fn process_prompt_response(&self, context: &PromptResponseContext, cx: &mut AsyncApp) {
        let selected_title = context.selected_action.title.as_str();
        let is_preference_response =
            selected_title == ACTION_ALWAYS || selected_title == ACTION_NEVER;
        if !is_preference_response {
            return;
        }

        if context.message.contains(UPDATE_IMPORTS_MESSAGE_PATTERN) {
            let setting_value = match selected_title {
                ACTION_ALWAYS => "always",
                ACTION_NEVER => "never",
                _ => return,
            };

            let settings = json!({
                "typescript": {
                    "updateImportsOnFileMove": {
                        "enabled": setting_value
                    }
                },
                "javascript": {
                    "updateImportsOnFileMove": {
                        "enabled": setting_value
                    }
                }
            });

            cx.update(|cx| {
                update_settings_file(self.fs.clone(), cx, move |content, _| {
                    let lsp_settings = content
                        .project
                        .lsp
                        .0
                        .entry(VTSLS_SERVER_NAME.into())
                        .or_default();

                    if let Some(existing) = &mut lsp_settings.settings {
                        merge_json_value_into(settings, existing);
                    } else {
                        lsp_settings.settings = Some(settings);
                    }
                });
            });
        }
    }
}

async fn get_cached_ts_server_binary(
    container_dir: PathBuf,
    node: &crate::npm::NpmInstaller,
) -> Option<LanguageServerBinary> {
    maybe!(async {
        let server_path = container_dir.join(VtslsLspAdapter::SERVER_PATH);
        anyhow::ensure!(
            server_path.exists(),
            "missing executable in directory {container_dir:?}"
        );
        Ok(LanguageServerBinary {
            path: node.binary_path().await?,
            env: None,
            arguments: typescript_server_binary_arguments(&server_path),
        })
    })
    .await
    .log_err()
}

#[cfg(test)]
mod tests {
    use super::VtslsLspAdapter;
    use fs::FakeFs;
    use gpui::{AppContext as _, TestAppContext, UpdateGlobal};
    use language::{LspAdapter, LspAdapterDelegate};
    use managed_resources::ManagedResourceStore;
    use project::{Project, lsp_store::LocalLspAdapterDelegate};
    use serde_json::json;
    use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
    use std::{path::Path, sync::Arc};
    use util::{path, rel_path::RelPath};

    #[cfg(unix)]
    #[gpui::test]
    async fn cached_vtsls_starts_when_update_lookup_is_denied(cx: &mut TestAppContext) {
        use language::{DynLspInstaller, LanguageRegistry};
        use managed_resources::{
            NpmCommandKind, ResourceAccessError, ResourcePermission, ResourcePermissionRequest,
        };
        use std::{
            cell::{Cell, RefCell},
            fs,
            os::unix::fs::PermissionsExt,
            rc::Rc,
        };

        // Node discovery uses a process-global data directory.
        cx.executor().allow_parking();
        if std::env::var_os("ZED_VTSLS_TEST_CHILD").is_none() {
            let output =
                smol::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args([
                        "--exact",
                        "vtsls::tests::cached_vtsls_starts_when_update_lookup_is_denied",
                        "--nocapture",
                    ])
                    .env("ZED_VTSLS_TEST_CHILD", "1")
                    .env("ITERATIONS", "1")
                    .output()
                    .await
                    .expect("isolated test");
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let directory = tempfile::tempdir().expect("runtime directory");
        paths::set_custom_data_dir(&directory.path().join("data").to_string_lossy());
        let node = directory.path().join("node");
        let npm = directory.path().join("npm");
        fs::write(&node, "#!/bin/sh\necho v22.0.0\n").expect("node fixture");
        fs::write(
            &npm,
            r#"#!/bin/sh
printf '%s\n' "$@" >> "$0.args"
case " $* " in
  *" info "*) echo '{"dist-tags":{"latest":"1.2.3"},"versions":["1.2.3"]}' ;;
  *) echo null ;;
esac
"#,
        )
        .expect("npm fixture");
        for binary in [&node, &npm] {
            fs::set_permissions(binary, fs::Permissions::from_mode(0o755)).expect("executable");
        }
        let downloads = directory.path().join("downloads");
        let script = downloads.join("vtsls").join(VtslsLspAdapter::SERVER_PATH);
        fs::create_dir_all(script.parent().expect("server directory")).expect("create directory");
        fs::write(&script, "cached server").expect("cached server script");

        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_http_client(Arc::new(http_client::BlockedHttpClient));
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/project"));
        fs.insert_tree(root, json!({"main.ts": ""})).await;
        let project = Project::test(fs.clone(), [root], cx).await;
        let mut languages = LanguageRegistry::test(cx.executor());
        languages.set_language_server_download_dir(downloads);
        let delegate: Arc<dyn LspAdapterDelegate> = project.update(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().expect("test worktree");
            LocalLspAdapterDelegate::new(
                Arc::new(languages),
                project.environment(),
                project.lsp_store().downgrade(),
                &worktree,
                Arc::new(http_client::BlockedHttpClient),
                fs.clone(),
                cx,
            )
        });
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.node = Some(settings::NodeBinarySettings {
                        path: Some(node.to_string_lossy().into_owned()),
                        npm_path: Some(npm.to_string_lossy().into_owned()),
                        ..Default::default()
                    });
                });
            });
        });
        let requested = Rc::new(RefCell::new(Vec::new()));
        let denied = Rc::new(Cell::new(NpmCommandKind::LatestVersion));
        let store = cx.new(|_| {
            let requested = requested.clone();
            let denied = denied.clone();
            ManagedResourceStore::new(Default::default(), move |request, _| {
                let ResourcePermissionRequest::ExecuteCommand { command, .. } = request else {
                    panic!("configured Node must not need management");
                };
                let payload = command.kind();
                requested.borrow_mut().push(payload);
                gpui::Task::ready(if payload == denied.get() {
                    ResourcePermission::Denied
                } else {
                    ResourcePermission::Allowed
                })
            })
        });
        let adapter = Arc::new(VtslsLspAdapter::new(store, fs));
        let cache = Arc::new(futures::lock::Mutex::new(None));
        let (cached, update) = adapter
            .clone()
            .get_language_server_command(
                delegate.clone(),
                None,
                lsp::LanguageServerBinaryOptions {
                    allow_path_lookup: false,
                    allow_binary_download: true,
                    pre_release: false,
                },
                cache.lock_owned().await,
                cx.to_async(),
            )
            .await;
        assert_eq!(cached.expect("initial cached binary").path, node);
        let command = update
            .expect("update path must run")
            .await
            .expect("cached fallback");
        assert_eq!(command.path, node);
        assert_eq!(
            command.arguments,
            vec![script.clone().into_os_string(), "--stdio".into()]
        );
        assert!(requested.borrow().contains(&NpmCommandKind::LatestVersion));
        assert!(!requested.borrow().contains(&NpmCommandKind::Install));
        assert!(!npm.with_extension("args").exists(), "npm must not run");

        fs::remove_file(&script).expect("cold start without a cached server");
        denied.set(NpmCommandKind::Install);
        requested.borrow_mut().clear();
        let cache = Arc::new(futures::lock::Mutex::new(None));
        let (cached, update) = adapter
            .get_language_server_command(
                delegate,
                None,
                lsp::LanguageServerBinaryOptions {
                    allow_path_lookup: false,
                    allow_binary_download: true,
                    pre_release: false,
                },
                cache.lock_owned().await,
                cx.to_async(),
            )
            .await;
        assert!(cached.is_err());
        let error = update
            .expect("cold-start download")
            .await
            .expect_err("install denied");
        assert!(format!("{error:#}").contains("npm install @vtsls/language-server@latest"));
        assert!(matches!(
            error.downcast_ref::<ResourceAccessError>(),
            Some(ResourceAccessError::CommandDenied(_))
        ));
        assert_eq!(
            *requested.borrow(),
            vec![NpmCommandKind::LatestVersion, NpmCommandKind::Install]
        );
        let arguments =
            fs::read_to_string(npm.with_extension("args")).expect("registry lookup ran");
        assert!(arguments.lines().any(|argument| argument == "info"));
        assert!(!arguments.lines().any(|argument| argument == "install"));
    }

    #[gpui::test]
    async fn test_workspace_indentation_for_vtsls(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
        });

        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/project"));
        fs.insert_tree(root, json!({"main.ts": ""})).await;
        let project = Project::test(fs.clone(), [root], cx).await;
        let delegate: Arc<dyn LspAdapterDelegate> = project.update(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().expect("test worktree");
            let worktree_id = worktree.read(cx).id();
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_local_settings(
                        worktree_id,
                        LocalSettingsPath::InWorktree(RelPath::empty().into()),
                        LocalSettingsKind::Settings,
                        Some(r#"{
                            "tab_size": 2,
                            "hard_tabs": false,
                            "languages": {"JavaScript": {"tab_size": 4, "hard_tabs": true}},
                            "lsp": {"vtsls": {"settings": {"vtsls": {"javascript": {"format": {"indentSize": 8}}}}}}
                        }"#),
                        cx,
                    )
                    .expect("valid local settings");
            });
            project.lsp_store().update(cx, |store, cx| {
                LocalLspAdapterDelegate::from_local_lsp(
                    store.as_local().expect("local test project"),
                    &worktree,
                    cx,
                )
            })
        });

        let adapter = Arc::new(VtslsLspAdapter::new(
            cx.new(|_| ManagedResourceStore::default()),
            fs,
        ));
        let config = adapter
            .workspace_configuration(&delegate, None, None, &mut cx.to_async())
            .await
            .expect("vtsls workspace configuration");
        let typescript = &config["vtsls"]["typescript"]["format"];
        assert_eq!(typescript["indentSize"], 2);
        assert_eq!(typescript["tabSize"], 2);
        assert_eq!(typescript["convertTabsToSpaces"], true);
        let javascript = &config["vtsls"]["javascript"]["format"];
        assert_eq!(javascript["indentSize"], 8);
        assert_eq!(javascript["tabSize"], 4);
        assert_eq!(javascript["convertTabsToSpaces"], false);
    }

    #[gpui::test]
    async fn test_editorconfig_indentation_for_vtsls(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
        });

        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/project"));
        fs.insert_tree(
            root,
            json!({
                "main.ts": "",
                ".editorconfig": "root = true\n[*.ts]\nindent_style = space\nindent_size = 2\n[*.js]\nindent_style = tab\n",
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [root], cx).await;
        cx.run_until_parked();
        let delegate: Arc<dyn LspAdapterDelegate> = project.update(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().expect("test worktree");
            project.lsp_store().update(cx, |store, cx| {
                LocalLspAdapterDelegate::from_local_lsp(
                    store.as_local().expect("local test project"),
                    &worktree,
                    cx,
                )
            })
        });

        let adapter = Arc::new(VtslsLspAdapter::new(
            cx.new(|_| ManagedResourceStore::default()),
            fs,
        ));
        let config = adapter
            .workspace_configuration(&delegate, None, None, &mut cx.to_async())
            .await
            .expect("vtsls workspace configuration");
        assert_eq!(
            config["vtsls"]["typescript"]["format"],
            json!({"indentSize": 2, "tabSize": 2, "convertTabsToSpaces": true})
        );
        assert_eq!(
            config["vtsls"]["javascript"]["format"],
            json!({"indentSize": 4, "tabSize": 4, "convertTabsToSpaces": false})
        );
    }

    #[test]
    fn test_diagnostic_message_to_markdown() {
        // Leaves simple messages unchanged
        let message = "The expected type comes from the return type of this signature.";

        let expected = "The expected type comes from the return type of this signature.";

        assert_eq!(
            VtslsLspAdapter::enhance_diagnostic_message(message).expect("Should be some"),
            expected
        );

        // Parses both multi-word and single-word correctly
        let message = "Property 'baz' is missing in type '{ foo: string; bar: string; }' but required in type 'User'.";

        let expected = "Property `baz` is missing in type `{ foo: string; bar: string; }` but required in type `User`.";

        assert_eq!(
            VtslsLspAdapter::enhance_diagnostic_message(message).expect("Should be some"),
            expected
        );

        // Parses multi-and-single word in any order, and ignores existing newlines
        let message = "Type '() => { foo: string; bar: string; }' is not assignable to type 'GetUserFunction'.\n  Property 'baz' is missing in type '{ foo: string; bar: string; }' but required in type 'User'.";

        let expected = "Type `() => { foo: string; bar: string; }` is not assignable to type `GetUserFunction`.\n  Property `baz` is missing in type `{ foo: string; bar: string; }` but required in type `User`.";

        assert_eq!(
            VtslsLspAdapter::enhance_diagnostic_message(message).expect("Should be some"),
            expected
        );

        // Check if ' used in normal English language (isn't, possessive 's, etc) are not converted into `
        let message = "Element implicitly has an 'any' type because expression of type '\"a\" | \"c\"' can't be used to index type '{ a: number; b: string; }'. Property 'c' does not exist on type '{ a: number; b: string; }'.";

        let expected = "Element implicitly has an `any` type because expression of type `\"a\" | \"c\"` can't be used to index type `{ a: number; b: string; }`. Property `c` does not exist on type `{ a: number; b: string; }`.";

        assert_eq!(
            VtslsLspAdapter::enhance_diagnostic_message(message)
                .expect("Should return enhanced message"),
            expected
        );
    }
}
