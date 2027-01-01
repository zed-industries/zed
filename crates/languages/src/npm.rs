use anyhow::Result;
use gpui::AsyncApp;
use language::LspAdapter;
use managed_resources::{
    ExecutionBillRoot, ManagedResourceStore, ResourceAccessError, ResourceExecutionBill,
};
use node_runtime::{
    InstallNpmPackages, LatestNpmPackageVersion, NodeBinaryPath, Npm, RunNpmSubcommand,
    VersionStrategy,
};
use semver::{Version, VersionReq};
use std::{
    path::{Path, PathBuf},
    process::Output,
};
use util::ResultExt;

pub(crate) struct NpmInstaller {
    node: gpui::Entity<ManagedResourceStore>,
    bill: ResourceExecutionBill,
    cx: AsyncApp,
}

impl NpmInstaller {
    pub fn new(
        node: &gpui::Entity<ManagedResourceStore>,
        adapter: &impl LspAdapter,
        source: gpui::EntityId,
        cx: AsyncApp,
    ) -> Self {
        Self {
            node: node.clone(),
            bill: ResourceExecutionBill {
                root: ExecutionBillRoot::LanguageServer {
                    name: adapter.name().0,
                },
                reasoning: vec!["Set up the language server".into()],
                source: Some(source),
            },
            cx,
        }
    }

    pub async fn binary_path(&self) -> Result<PathBuf> {
        ManagedResourceStore::execute::<Npm, _>(
            &self.node,
            "node".into(),
            NodeBinaryPath,
            self.bill.clone(),
            &mut self.cx.clone(),
        )
        .await
        .map_err(|error| command_error(error, || "access to the Node.js executable path".into()))?
    }

    pub async fn npm_package_latest_version(&self, package: &str) -> Result<Version> {
        self.npm_package_latest_version_with_requirement(package, None)
            .await
    }

    pub async fn npm_package_latest_version_with_requirement(
        &self,
        package: &str,
        requirement: Option<&VersionReq>,
    ) -> Result<Version> {
        ManagedResourceStore::execute::<Npm, _>(
            &self.node,
            "node".into(),
            LatestNpmPackageVersion {
                package: package.into(),
                requirement: requirement.cloned(),
            },
            self.bill.clone(),
            &mut self.cx.clone(),
        )
        .await
        .map_err(|error| {
            command_error(error, || match requirement {
                Some(requirement) => {
                    format!("npm info {package} (version requirement {requirement})")
                }
                None => format!("npm info {package}"),
            })
        })?
    }

    pub async fn npm_install_latest_packages(
        &self,
        directory: &Path,
        packages: &[&str],
    ) -> Result<()> {
        let packages = packages
            .iter()
            .map(|package| (*package, "latest"))
            .collect::<Vec<_>>();
        self.npm_install_packages(directory, &packages).await
    }

    pub async fn npm_install_packages(
        &self,
        directory: &Path,
        packages: &[(&str, &str)],
    ) -> Result<()> {
        ManagedResourceStore::execute::<Npm, _>(
            &self.node,
            "node".into(),
            InstallNpmPackages {
                directory: directory.into(),
                packages: packages
                    .iter()
                    .map(|(name, version)| ((*name).into(), (*version).into()))
                    .collect(),
            },
            self.bill.clone(),
            &mut self.cx.clone(),
        )
        .await
        .map_err(|error| {
            command_error(error, || {
                format!(
                    "npm install {}",
                    packages
                        .iter()
                        .map(|(name, version)| format!("{name}@{version}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            })
        })?
    }

    pub async fn run_npm_subcommand(
        &self,
        directory: Option<&Path>,
        subcommand: &str,
        args: &[&str],
    ) -> Result<Output> {
        ManagedResourceStore::execute::<Npm, _>(
            &self.node,
            "node".into(),
            RunNpmSubcommand {
                directory: directory.map(Path::to_path_buf),
                subcommand: subcommand.into(),
                args: args.iter().map(|argument| (*argument).into()).collect(),
            },
            self.bill.clone(),
            &mut self.cx.clone(),
        )
        .await
        .map_err(|error| {
            command_error(error, || {
                format!(
                    "npm {}",
                    std::iter::once(subcommand)
                        .chain(args.iter().copied())
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            })
        })?
    }

    pub async fn should_install_npm_package(
        &self,
        package: &str,
        executable: &Path,
        directory: &Path,
        strategy: VersionStrategy<'_>,
    ) -> Result<bool> {
        let npm = ManagedResourceStore::acquire::<Npm>(
            &self.node,
            "node".into(),
            self.bill.clone(),
            &mut self.cx.clone(),
        )
        .await?;
        let installed = npm.installed_package_version(directory, package).await;
        let Some(installed) = installed.log_err().flatten() else {
            return Ok(true);
        };
        if smol::fs::metadata(executable).await.is_err() {
            return Ok(true);
        }
        Ok(match strategy {
            VersionStrategy::Pin(version) => installed != *version,
            VersionStrategy::Latest(version) => installed < *version,
        })
    }
}

fn command_error(error: ResourceAccessError, operation: impl FnOnce() -> String) -> anyhow::Error {
    match &error {
        ResourceAccessError::CommandDenied(command) => {
            let operation = if matches!(command, managed_resources::ResourceCommand::NpmVersion(_))
            {
                "npm --version".into()
            } else {
                operation()
            };
            anyhow::Error::new(error).context(format!("Permission denied for {operation}"))
        }
        _ => error.into(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use gpui::{AppContext, TestAppContext, TestBackgroundExecutorExt as _, UpdateGlobal as _};
    use managed_resources::{ManagedResourceStore, ResourcePermission, ResourcePermissionRequest};
    use std::{cell::Cell, fs, os::unix::fs::PermissionsExt, rc::Rc, sync::Arc};

    #[test]
    fn npm_denials_name_the_probe_instead_of_the_requested_operation() {
        use managed_resources::{NpmVersion, ResourceCommand};

        let probe = ResourceCommand::NpmVersion(NpmVersion {
            node: "/bundled/node".into(),
            npm: "/bundled/npm".into(),
        });
        for (command, operation) in [
            (
                ResourceCommand::NodeBinaryPath(NodeBinaryPath),
                "access to the Node.js executable path",
            ),
            (
                ResourceCommand::LatestNpmPackageVersion(LatestNpmPackageVersion {
                    package: "typescript".into(),
                    requirement: None,
                }),
                "npm info typescript",
            ),
            (
                ResourceCommand::InstallNpmPackages(InstallNpmPackages {
                    directory: "/server".into(),
                    packages: vec![("typescript".into(), "5.0.0".into())],
                }),
                "npm install typescript@5.0.0",
            ),
        ] {
            let error = command_error(ResourceAccessError::CommandDenied(probe.clone()), || {
                operation.into()
            });
            assert_eq!(error.to_string(), "Permission denied for npm --version");
            assert!(
                matches!(error.downcast_ref::<ResourceAccessError>(), Some(ResourceAccessError::CommandDenied(denied)) if denied == &probe)
            );

            let error = command_error(ResourceAccessError::CommandDenied(command.clone()), || {
                operation.into()
            });
            assert_eq!(
                error.to_string(),
                format!("Permission denied for {operation}")
            );
            assert!(
                matches!(error.downcast_ref::<ResourceAccessError>(), Some(ResourceAccessError::CommandDenied(denied)) if denied == &command)
            );
        }
    }

    #[gpui::test]
    async fn npm_installer_preserves_permissions_and_version_rules(cx: &mut TestAppContext) {
        // Node discovery resets a cache beneath the global data directory.
        cx.executor().allow_parking();
        if std::env::var_os("ZED_LSP_NPM_TEST_CHILD").is_none() {
            let output =
                smol::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args([
                        "--exact",
                        "npm::tests::npm_installer_preserves_permissions_and_version_rules",
                        "--nocapture",
                    ])
                    .env("ZED_LSP_NPM_TEST_CHILD", "1")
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
        fs::write(&npm, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n").expect("npm fixture");
        for binary in [&node, &npm] {
            fs::set_permissions(binary, fs::Permissions::from_mode(0o755)).expect("executable");
        }
        let package = directory.path().join("node_modules/example");
        fs::create_dir_all(&package).expect("package directory");
        let executable = package.join("server.js");
        fs::write(&executable, "").expect("server");
        fs::write(package.join("package.json"), r#"{"version":"3.1.4"}"#).expect("metadata");
        let allow = Rc::new(Cell::new(false));
        let store = cx.new(|_| {
            let allow = allow.clone();
            ManagedResourceStore::new(Default::default(), move |request, _| {
                let ResourcePermissionRequest::ExecuteCommand { bill, .. } = request else {
                    panic!("configured Node should not need management");
                };
                assert_eq!(
                    bill.root,
                    ExecutionBillRoot::LanguageServer {
                        name: "vscode-css-language-server".into()
                    }
                );
                gpui::Task::ready(if allow.get() {
                    ResourcePermission::Allowed
                } else {
                    ResourcePermission::Denied
                })
            })
        });
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_http_client(Arc::new(http_client::BlockedHttpClient));
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.node = Some(settings::NodeBinarySettings {
                        path: Some(node.to_string_lossy().into_owned()),
                        npm_path: Some(npm.to_string_lossy().into_owned()),
                        ..Default::default()
                    });
                });
            });
        });
        let runtime = store;
        let adapter = crate::css::CssLspAdapter::new(runtime.clone());
        let installer = NpmInstaller::new(&runtime, &adapter, runtime.entity_id(), cx.to_async());
        let older = Version::new(3, 0, 0);
        assert!(
            !installer
                .should_install_npm_package(
                    "example",
                    &executable,
                    directory.path(),
                    VersionStrategy::Latest(&older)
                )
                .await
                .expect("metadata does not require command approval")
        );
        for (error, operation) in [
            (
                installer.binary_path().await.expect_err("binary denied"),
                "Node.js executable path",
            ),
            (
                installer
                    .npm_package_latest_version_with_requirement(
                        "typescript",
                        Some(&VersionReq::parse("<7").expect("requirement")),
                    )
                    .await
                    .expect_err("lookup denied"),
                "npm info typescript (version requirement <7)",
            ),
            (
                installer
                    .npm_install_packages(directory.path(), &[("example", "3.0.0")])
                    .await
                    .expect_err("install denied"),
                "npm install example@3.0.0",
            ),
            (
                installer
                    .run_npm_subcommand(None, "view", &["example", "version"])
                    .await
                    .expect_err("subcommand denied"),
                "npm view example version",
            ),
        ] {
            assert!(error.to_string().contains(operation), "{error:#}");
            assert!(matches!(
                error.downcast_ref::<ResourceAccessError>(),
                Some(ResourceAccessError::CommandDenied(_))
            ));
        }
        assert!(!directory.path().join("npm.args").exists());
        allow.set(true);
        assert_eq!(
            installer.binary_path().await.expect("configured binary"),
            node
        );
        assert!(
            !installer
                .should_install_npm_package(
                    "example",
                    &executable,
                    directory.path(),
                    VersionStrategy::Latest(&older)
                )
                .await
                .expect("newer installed")
        );
        assert!(
            installer
                .should_install_npm_package(
                    "example",
                    &executable,
                    directory.path(),
                    VersionStrategy::Pin(&older)
                )
                .await
                .expect("pin requires downgrade")
        );
        assert!(
            !installer
                .should_install_npm_package(
                    "example",
                    &executable,
                    directory.path(),
                    VersionStrategy::Pin(&Version::new(3, 1, 4))
                )
                .await
                .expect("matching pin")
        );
        installer
            .npm_install_packages(directory.path(), &[("example", "3.0.0")])
            .await
            .expect("install");
        let arguments =
            fs::read_to_string(directory.path().join("npm.args")).expect("npm arguments");
        assert!(
            arguments
                .lines()
                .any(|argument| argument == "example@3.0.0")
        );
        fs::write(
            &npm,
            r#"#!/bin/sh
case " $* " in
  *" info "*) echo '{"dist-tags":{"latest":"7.0.0"},"versions":["6.2.0","7.0.0"]}' ;;
  *) echo null ;;
esac
"#,
        )
        .expect("registry fixture");
        assert_eq!(
            installer
                .npm_package_latest_version("typescript")
                .await
                .expect("latest version"),
            Version::new(7, 0, 0)
        );
        assert_eq!(
            installer
                .npm_package_latest_version_with_requirement(
                    "typescript",
                    Some(&VersionReq::parse("<7").expect("requirement"))
                )
                .await
                .expect("compatible version"),
            Version::new(6, 2, 0)
        );
        fs::write(package.join("package.json"), "invalid").expect("broken metadata");
        assert!(
            installer
                .should_install_npm_package(
                    "example",
                    &executable,
                    directory.path(),
                    VersionStrategy::Latest(&older)
                )
                .await
                .expect("bad metadata needs reinstall")
        );
    }
}
