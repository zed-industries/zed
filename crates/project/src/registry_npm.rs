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
use semver::{Version, VersionReq};
use serde::Deserialize;
use util::ResultExt as _;

pub(crate) struct NpmPackageSpec<'a> {
    pub name: &'a str,
    pub install_argument: String,
    /// `None` means only npm can resolve the spec, so a healthy cache still needs an install.
    pub cache_requirement: Option<VersionReq>,
    /// Newest installed version that may still be used when npm fails to install the spec.
    pub fallback_ceiling: Option<Version>,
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
        let executable = if let Ok((executable, version)) = &cached
            && let Some(requirement) = &self.cache_requirement
            && requirement.matches(version)
            && !is_missing_platform_package(fs.as_ref(), &install_dir)
                .await
                .log_err()
                .unwrap_or_default()
        {
            executable.clone()
        } else {
            let can_fall_back = cached
                .as_ref()
                .is_ok_and(|(_, version)| Some(version) <= self.fallback_ceiling.as_ref());
            let repair = cached.err().map(|error| {
                log::warn!("Unusable cached npm package {}: {error:#}", self.name);
                (fs.clone(), node_modules_dir.clone())
            });
            let installed = ManagedResourceStore::execute::<node_runtime::Npm, _>(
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
            .await
            .map_err(anyhow::Error::from)
            .flatten();
            if let Err(error) = installed {
                if !can_fall_back {
                    return Err(error);
                }
                log::warn!("Failed to update npm package {}: {error:#}", self.name);
            }
            // A failed npm run can leave the installation half-written, so always check it again.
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
    ) -> Result<(PathBuf, Version)> {
        let installed =
            node_runtime::read_package_installed_version(node_modules_dir.to_path_buf(), self.name)
                .await?
                .context("npm package is not installed")?;
        let executable = package_executable(fs, node_modules_dir, self.name).await?;
        Ok((executable, installed))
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

/// npm succeeds even if a package for the current platform fails to download, and agents ship
/// their binaries that way. The lockfile still lists it, so we can tell that npm has to run again.
async fn is_missing_platform_package(fs: &dyn Fs, install_dir: &Path) -> Result<bool> {
    #[derive(Deserialize)]
    struct Lockfile {
        packages: HashMap<String, LockedPackage>,
    }

    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct LockedPackage {
        os: Vec<String>,
        cpu: Vec<String>,
        optional_dependencies: HashMap<String, String>,
    }

    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        os => os,
    };
    let cpu = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        cpu => cpu,
    };
    let lockfile = fs.load(&install_dir.join("package-lock.json")).await?;
    let Lockfile { packages } = serde_json::from_str(&lockfile)?;
    let is_installed = async |path: &str| {
        fs.is_file(&install_dir.join(path).join("package.json"))
            .await
    };
    for (path, package) in &packages {
        if package.optional_dependencies.is_empty() || !is_installed(path).await {
            continue;
        }
        let mut expected = false;
        // Any variant for this OS counts, because Node may run on a different architecture than Zed.
        let mut installed = false;
        for name in package.optional_dependencies.keys() {
            for path in [
                format!("{path}/node_modules/{name}"),
                format!("node_modules/{name}"),
            ] {
                if let Some(dependency) = packages.get(&path)
                    && dependency.os.iter().any(|name| name == os)
                {
                    expected |= dependency.cpu.iter().any(|name| name == cpu);
                    installed |= is_installed(&path).await;
                }
            }
        }
        if expected && !installed {
            return Ok(true);
        }
    }
    Ok(false)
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

    #[gpui::test]
    async fn detects_missing_platform_packages(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let platforms = serde_json::json!(["darwin", "linux", "win32"]);
        for (root, cpus, installed, missing) in [
            ("/missing", ["x64", "arm64"], "unrelated", true),
            ("/installed", ["x64", "arm64"], "native", false),
            ("/node-on-other-cpu", ["x64", "arm64"], "other-cpu", false),
            ("/unsupported-cpu", ["ia32", "ppc64"], "unrelated", false),
        ] {
            let lockfile = serde_json::json!({ "packages": {
                "node_modules/sdk": {
                    "optionalDependencies": { "native": "1.0.0", "other-cpu": "1.0.0" },
                },
                "node_modules/native": { "os": platforms, "cpu": cpus },
                "node_modules/other-cpu": { "os": platforms, "cpu": ["ia32"] },
            }});
            fs.insert_tree(
                root,
                serde_json::json!({
                    "package-lock.json": lockfile.to_string(),
                    "node_modules": {
                        "sdk": { "package.json": "{}" },
                        (installed): { "package.json": "{}" },
                    },
                }),
            )
            .await;
            let result = is_missing_platform_package(fs.as_ref(), Path::new(root)).await;
            assert_eq!(result.expect("valid lockfile"), missing, "{root}");
        }
    }
}
