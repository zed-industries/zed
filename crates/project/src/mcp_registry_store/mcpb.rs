use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail, ensure};
use collections::HashMap;
use context_server::{ContextServerCommand, ContextServerId};
use fs::Fs;
use github_releases::{AssetKind, ServerAsset};
use gpui::{AsyncApp, BackgroundExecutor, WeakEntity};
use http_client::HttpClient;
use managed_resources::{ExecutionBillRoot, ManagedResourceStore, ResourceExecutionBill};
use serde::{Deserialize, de::IgnoredAny};
use settings::{McpbContextServerSettings, McpbPackage};
use sha2::{Digest, Sha256};

use super::{ResolvedPackage, https_url, inputs};
use crate::Project;
use crate::registry_archive::{ArchiveSpec, InstalledArchive};

pub(super) fn validate_package(package: &McpbPackage) -> Result<()> {
    ensure!(
        https_url(package.url.clone()).is_some() && !package.url.contains(['{', '}']),
        "MCPB packages require an HTTPS download URL"
    );
    ensure!(
        package.sha256.len() == 64 && package.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "MCPB packages require a SHA-256 digest"
    );
    Ok(())
}

#[derive(Deserialize)]
struct Manifest {
    manifest_version: String,
    name: String,
    version: String,
    server: Server,
    #[serde(default)]
    compatibility: Compatibility,
    #[serde(default)]
    user_config: HashMap<String, IgnoredAny>,
}

#[derive(Default, Deserialize)]
struct Compatibility {
    platforms: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Server {
    #[serde(rename = "type")]
    runtime: String,
    entry_point: String,
    #[serde(default)]
    mcp_config: ServerConfig,
}

#[derive(Default, Deserialize)]
struct ServerConfig {
    #[serde(flatten)]
    launch: Launch,
    #[serde(default)]
    platform_overrides: HashMap<String, Launch>,
}

#[derive(Default, Deserialize)]
struct Launch {
    command: Option<String>,
    args: Option<Vec<String>>,
    #[serde(default)]
    env: HashMap<String, String>,
}

/// Keep the verified installation leased while the user reviews its manifest.
pub struct McpbBundle {
    archive: Arc<InstalledArchive>,
    name: String,
    version: String,
    node: bool,
    entry: PathBuf,
    args: Vec<String>,
    env: HashMap<String, String>,
}

impl McpbBundle {
    pub async fn open(
        id: &str,
        version: &str,
        package: &McpbPackage,
        cx: &AsyncApp,
    ) -> Result<Self> {
        let base = paths::data_dir()
            .join("mcp_servers/mcpb")
            .join(format!("{:x}", Sha256::digest(id.as_bytes())));
        let (fs, client) = cx.update(|cx| (<dyn Fs>::global(cx), cx.http_client()));
        Self::load(
            &base,
            version,
            package,
            fs.as_ref(),
            client,
            cx.background_executor(),
        )
        .await
    }

    async fn load(
        base: &Path,
        version: &str,
        package: &McpbPackage,
        fs: &dyn Fs,
        client: Arc<dyn HttpClient>,
        executor: &BackgroundExecutor,
    ) -> Result<Self> {
        // Settings can also supply a pin, independently of registry discovery.
        validate_package(package)?;
        let archive = ArchiveSpec {
            version,
            url: &package.url,
            sha256: Some(&package.sha256),
            asset: ServerAsset::Archive(AssetKind::Zip),
        }
        .ensure_installed(base, fs, client, executor, || {})
        .await?;
        let root = fs.canonicalize(&archive.directory).await?;
        let json = fs
            .load(&root.join("manifest.json"))
            .await
            .context("Reading MCPB manifest.json")?;
        let manifest: Manifest =
            serde_json::from_str(&json).context("Invalid MCPB manifest.json")?;
        ensure!(
            matches!(
                manifest.manifest_version.as_str(),
                "0.1" | "0.2" | "0.3" | "0.4"
            ),
            "Unsupported MCPB manifest version {}",
            manifest.manifest_version
        );
        ensure!(
            manifest.user_config.is_empty(),
            "This MCP bundle requires unsupported configuration"
        );
        let platform = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        };
        if let Some(platforms) = manifest.compatibility.platforms {
            ensure!(
                platforms.iter().any(|name| name == platform),
                "This MCP bundle does not support {platform}"
            );
        }

        let Server {
            runtime,
            entry_point,
            mut mcp_config,
        } = manifest.server;
        let overrides = mcp_config
            .platform_overrides
            .remove(platform)
            .unwrap_or_default();
        let command = overrides.command.or(mcp_config.launch.command);
        let mut args = overrides
            .args
            .or(mcp_config.launch.args)
            .unwrap_or_default();
        let mut env = mcp_config.launch.env;
        env.extend(overrides.env);
        for key in env.keys() {
            ensure!(
                inputs::valid_environment_key(&key.to_ascii_lowercase()),
                "Unsupported MCPB environment variable: {key}"
            );
        }
        let mut entry = entry_path(&entry_point)?;
        let node = match runtime.as_str() {
            "binary" => {
                if let Some(command) = command {
                    entry = entry_path(&command)?;
                }
                #[cfg(windows)]
                if entry.extension().is_none() {
                    entry.set_extension("exe");
                }
                false
            }
            "node" => {
                ensure!(
                    command.as_deref().is_none_or(|cmd| cmd == "node"),
                    "Expected the MCPB Node runtime"
                );
                // Node must run the bundled script, not a flag such as `-e` or an external file.
                if let Some(script) = args.first() {
                    ensure!(
                        entry_path(script)? == entry,
                        "MCPB Node command must start with its entry point"
                    );
                    args.remove(0);
                }
                true
            }
            _ => bail!("Unsupported MCPB runtime: {runtime}"),
        };
        let entry = fs
            .canonicalize(&root.join(entry))
            .await
            .context("Missing MCPB entry point")?;
        ensure!(
            entry.starts_with(&root) && fs.is_file(&entry).await,
            "MCPB entry point must be a file inside the bundle"
        );
        for value in args.iter_mut().chain(env.values_mut()) {
            *value = value
                .replace("${__dirname}", &root.to_string_lossy())
                .replace("${pathSeparator}", std::path::MAIN_SEPARATOR_STR)
                .replace("${/}", std::path::MAIN_SEPARATOR_STR);
            ensure!(
                !value.contains("${"),
                "Unsupported variable in MCPB launch configuration"
            );
        }
        Ok(Self {
            archive: Arc::new(archive),
            name: manifest.name,
            version: manifest.version,
            node,
            entry,
            args,
            env,
        })
    }

    pub fn description(&self) -> String {
        let runtime = if self.node { "Node.js" } else { "binary" };
        format!(
            "{} {} ({runtime})\nEntry point: {}",
            self.name,
            self.version,
            self.entry.display()
        )
    }
}

fn entry_path(value: &str) -> Result<PathBuf> {
    let value = value
        .replace('\\', "/")
        .replace("${pathSeparator}", "/")
        .replace("${/}", "/");
    let value = value.strip_prefix("${__dirname}/").unwrap_or(&value);
    let path = Path::new(value);
    ensure!(
        !value.is_empty()
            && !value.contains([':', '\0'])
            && !value.contains("${")
            && path
                .components()
                .all(|component| matches!(component, Component::Normal(_) | Component::CurDir)),
        "MCPB entry point must be relative to the bundle"
    );
    Ok(path.to_owned())
}

pub(super) async fn resolve(
    project: &WeakEntity<Project>,
    id: &ContextServerId,
    settings: &McpbContextServerSettings,
    cx: &mut AsyncApp,
) -> Result<ResolvedPackage> {
    let bundle = McpbBundle::open(&id.0, &settings.registry_version, &settings.mcpb, cx).await?;
    let mut args = bundle.args;
    let mut env = bundle.env;
    let path = if bundle.node {
        let resources = project
            .read_with(cx, |project, _| project.managed_resources().cloned())?
            .context("Managed Node.js is unavailable in this project")?;
        let node = ManagedResourceStore::execute::<node_runtime::Npm, _>(
            &resources,
            "node".into(),
            node_runtime::NodeBinaryPath,
            ResourceExecutionBill {
                root: ExecutionBillRoot::McpServer {
                    name: id.0.clone().into(),
                },
                reasoning: vec!["Run the bundled MCP server with Node.js".into()],
                source: Some(project.entity_id()),
            },
            cx,
        )
        .await??;
        args.insert(0, bundle.entry.to_string_lossy().into_owned());
        env.extend(node_runtime::npm_command_env(&node));
        node
    } else {
        util::fs::make_file_executable(&bundle.entry).await?;
        bundle.entry
    };
    Ok(ResolvedPackage {
        command: ContextServerCommand {
            path,
            args,
            env: Some(env),
            timeout: None,
        },
        archive: Some(bundle.archive),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
    use http_client::{AsyncBody, FakeHttpClient, Response};
    use serde_json::json;

    #[gpui::test]
    async fn verifies_before_extraction_and_reopens_a_leased_bundle_offline(
        executor: BackgroundExecutor,
    ) {
        executor.allow_parking();
        let fs = fs::RealFs::new(None, executor.clone());
        let base = tempfile::tempdir().expect("cache");
        let manifest = json!({
            "manifest_version": "0.3", "name": "tools", "version": "1.2.3",
            "server": {"type": "node", "entry_point": "server/main.js",
                "mcp_config": {"command": "node", "args": ["${__dirname}/server/main.js", "two words"]}}
        });
        let mut writer = ZipFileWriter::new(Vec::new());
        for (name, data) in [
            ("manifest.json", manifest.to_string()),
            ("server/main.js", String::new()),
        ] {
            writer
                .write_entry_whole(
                    ZipEntryBuilder::new(name.into(), Compression::Stored),
                    data.as_bytes(),
                )
                .await
                .expect("ZIP entry");
        }
        let bytes = writer.close().await.expect("ZIP");
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let client = FakeHttpClient::create(move |_| {
            let bytes = bytes.clone();
            async move { Ok(Response::new(AsyncBody::from(bytes))) }
        });
        let mut package = McpbPackage {
            url: "https://example.test/server.mcpb".into(),
            sha256: "0".repeat(64),
        };
        let error = McpbBundle::load(
            base.path(),
            "1",
            &package,
            fs.as_ref(),
            client.clone(),
            &executor,
        )
        .await
        .err()
        .expect("bad digest");
        assert!(format!("{error:#}").contains("SHA-256 mismatch"));

        package.sha256 = digest;
        let bundle = McpbBundle::load(base.path(), "1", &package, fs.as_ref(), client, &executor)
            .await
            .expect("verified bundle");
        assert!(bundle.node && bundle.entry.ends_with("server/main.js"));
        assert_eq!(bundle.args, ["two words"]);
        let directory = bundle.archive.directory.clone();
        assert!(
            crate::registry_archive::InstallationLease::is_held_for(fs.as_ref(), &directory)
                .await
                .expect("lease")
        );
        drop(bundle);
        let offline = McpbBundle::load(
            base.path(),
            "1",
            &package,
            fs.as_ref(),
            Arc::new(http_client::BlockedHttpClient),
            &executor,
        )
        .await
        .expect("offline launch");
        assert_eq!(offline.archive.directory, directory);
    }

    #[test]
    fn bundle_entry_points_are_relative() {
        for path in [
            "../other",
            "${__dirname}/../other",
            "/bin/sh",
            "C:\\program.exe",
            "${HOME}/bin/tool",
        ] {
            assert!(entry_path(path).is_err(), "{path}");
        }
    }
}
