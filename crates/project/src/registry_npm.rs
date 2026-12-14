use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use fs::{Fs, RemoveOptions};
use futures::TryStreamExt;
use gpui::{AsyncApp, Entity};
use managed_resources::{ManagedResourceCommand, ManagedResourceStore, ResourceExecutionBill};
use semver::VersionReq;

pub(crate) struct NpmPackageSpec<'a> {
    pub name: &'a str,
    pub install_argument: String,
    /// `None` means only npm can resolve the spec, so a healthy cache still needs an install.
    pub cache_requirement: Option<VersionReq>,
}

pub(crate) struct InstalledNpmPackage {
    pub node_binary: PathBuf,
    pub executable: PathBuf,
}

impl NpmPackageSpec<'_> {
    pub async fn ensure_installed(
        self,
        install_dir: PathBuf,
        fs: Arc<dyn Fs>,
        managed_resources: &Entity<ManagedResourceStore>,
        bill: ResourceExecutionBill,
        cx: &mut AsyncApp,
    ) -> Result<InstalledNpmPackage> {
        // Every project and connection calls this, and concurrent `npm install`s in the same
        // directory can leave packages half-extracted (e.g. without a package.json).
        let install_lock = INSTALL_LOCKS
            .lock()
            .entry(install_dir.clone())
            .or_default()
            .clone();
        let _install_guard = install_lock.lock().await;

        fs.create_dir(&install_dir).await?;
        let node_modules_dir = install_dir.join("node_modules");
        let cached = self.cached_executable(fs.as_ref(), &node_modules_dir).await;
        let executable = if let Ok(Some(executable)) = cached {
            executable
        } else {
            let repair = cached.err().map(|error| {
                log::warn!("Unusable cached npm package {}: {error:#}", self.name);
                (fs.clone(), node_modules_dir.clone())
            });
            ManagedResourceStore::execute::<node_runtime::Npm, _>(
                managed_resources,
                "node".into(),
                InstallNpmPackage {
                    command: node_runtime::RunNpmSubcommand {
                        directory: Some(install_dir),
                        subcommand: "install".into(),
                        args: vec![self.install_argument, "--save-exact".into()],
                    },
                    repair,
                },
                bill.clone(),
                cx,
            )
            .await??;
            package_executable(fs.as_ref(), &node_modules_dir, self.name).await?
        };

        let node_binary = ManagedResourceStore::execute::<node_runtime::Npm, _>(
            managed_resources,
            "node".into(),
            node_runtime::NodeBinaryPath,
            bill,
            cx,
        )
        .await??;
        Ok(InstalledNpmPackage {
            node_binary,
            executable,
        })
    }

    async fn cached_executable(
        &self,
        fs: &dyn Fs,
        node_modules_dir: &Path,
    ) -> Result<Option<PathBuf>> {
        let installed =
            node_runtime::read_package_installed_version(node_modules_dir.to_path_buf(), self.name)
                .await?
                .context("npm package is not installed")?;
        let executable = package_executable(fs, node_modules_dir, self.name).await?;
        Ok(self
            .cache_requirement
            .as_ref()
            .is_some_and(|requirement| requirement.matches(&installed))
            .then_some(executable))
    }
}

static INSTALL_LOCKS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Arc<async_lock::Mutex<()>>>>> =
    LazyLock::new(Default::default);

struct InstallNpmPackage {
    command: node_runtime::RunNpmSubcommand,
    repair: Option<(Arc<dyn Fs>, PathBuf)>,
}

impl ManagedResourceCommand<node_runtime::Npm> for InstallNpmPackage {
    type Output = Result<()>;

    fn command_kind(&self) -> node_runtime::NpmCommandKind {
        self.command.command_kind()
    }

    fn permission_command(&self) -> managed_resources::ResourceCommand {
        self.command.permission_command()
    }

    async fn run(
        self,
        resource: &node_runtime::Npm,
        executor: &gpui::BackgroundExecutor,
    ) -> Self::Output {
        // npm may trust its hidden lockfile instead of repairing missing files. Clear the
        // unusable installation only after Install is approved, not while checking the cache.
        if let Some((fs, node_modules_dir)) = self.repair {
            fs.remove_dir(
                &node_modules_dir,
                RemoveOptions {
                    recursive: true,
                    ignore_if_not_exists: true,
                },
            )
            .await
            .with_context(|| format!("removing {node_modules_dir:?}"))?;
        }
        self.command.run(resource, executor).await?;
        Ok(())
    }
}

async fn package_executable(
    fs: &dyn Fs,
    node_modules_dir: &Path,
    package_name: &str,
) -> Result<PathBuf> {
    check_package_manifests(fs, node_modules_dir).await?;
    let executable =
        node_runtime::read_package_executable(node_modules_dir.to_path_buf(), package_name).await?;
    ensure!(
        fs.is_file(&executable).await,
        "missing npm executable {executable:?}"
    );
    Ok(executable)
}

// An interrupted install can leave a dependency without a manifest even when npm's
// hidden lockfile says it's installed. Node then incorrectly looks for `index.js`.
async fn check_package_manifests(fs: &dyn Fs, node_modules_dir: &Path) -> Result<()> {
    let mut directories = vec![node_modules_dir.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let mut entries = fs.read_dir(&directory).await?;
        while let Some(entry) = entries.try_next().await? {
            let name = entry.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with('.') || !fs.is_dir(&entry).await {
                continue;
            }
            if directory == node_modules_dir && name.starts_with('@') {
                directories.push(entry);
            } else {
                ensure!(
                    fs.is_file(&entry.join("package.json")).await,
                    "npm package at {entry:?} is missing its package.json"
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn checks_scoped_packages_but_ignores_npm_metadata(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let root = Path::new("/node_modules");
        fs.insert_tree(
            root,
            serde_json::json!({
                ".bin": {},
                "dep": { "package.json": "{}", "lib": {} },
                "@scope": { ".partial": {}, "server": { "package.json": "{}" } },
            }),
        )
        .await;
        check_package_manifests(fs.as_ref(), root)
            .await
            .expect("healthy install");
        fs.create_dir(&root.join("@scope/broken"))
            .await
            .expect("incomplete dependency");
        assert!(check_package_manifests(fs.as_ref(), root).await.is_err());
    }
}
