use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail, ensure};
use collections::{BTreeMap, HashMap, HashSet};
use context_server::{ContextServerCommand, ContextServerId};
use fs::Fs;
use github_releases::{AssetKind, ServerAsset};
use gpui::{AsyncApp, WeakEntity};
use managed_resources::{ExecutionBillRoot, ManagedResourceStore, ResourceExecutionBill};
use serde::Deserialize;
use serde_json::{Number, Value};
use settings::{McpbContextServerSettings, McpbPackage};
use sha2::{Digest, Sha256};

use super::{RegistryInput, RegistryInputKind, ResolvedPackage, https_url, inputs};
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
    user_config: BTreeMap<String, UserOption>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct UserOption {
    #[serde(rename = "type")]
    format: String,
    title: Option<String>,
    description: Option<String>,
    required: bool,
    multiple: bool,
    sensitive: bool,
    default: Option<Value>,
    min: Option<Number>,
    max: Option<Number>,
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
    pub inputs: Vec<RegistryInput>,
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
        Self::open_in(&base, version, package, cx).await
    }

    async fn open_in(
        base: &Path,
        version: &str,
        package: &McpbPackage,
        cx: &AsyncApp,
    ) -> Result<Self> {
        // Settings can also supply a pin, independently of registry discovery.
        validate_package(package)?;
        let (fs, client) = cx.update(|cx| (<dyn Fs>::global(cx), cx.http_client()));
        let archive = ArchiveSpec {
            version,
            url: &package.url,
            sha256: Some(&package.sha256),
            asset: ServerAsset::Archive(AssetKind::Zip),
        }
        .ensure_installed(base, fs.as_ref(), client, cx.background_executor(), || {})
        .await?;
        Self::from_archive(archive, fs.as_ref()).await
    }

    async fn from_archive(archive: InstalledArchive, fs: &dyn Fs) -> Result<Self> {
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

        let mut config = manifest.server.mcp_config;
        let overrides = config
            .platform_overrides
            .remove(platform)
            .unwrap_or_default();
        let command = overrides.command.or(config.launch.command);
        let mut args = overrides.args.or(config.launch.args).unwrap_or_default();
        let mut env = config.launch.env;
        env.extend(overrides.env);
        for key in env.keys() {
            ensure!(
                inputs::valid_environment_key(&key.to_ascii_lowercase()),
                "Unsupported MCPB environment variable: {key}"
            );
        }
        let entry_point = &manifest.server.entry_point;
        let (entry, node) = match manifest.server.runtime.as_str() {
            "binary" => {
                let entry = entry_path(command.as_deref().unwrap_or(entry_point))?;
                #[cfg(windows)]
                let entry = match entry.extension() {
                    None => entry.with_extension("exe"),
                    Some(ext) if ext.eq_ignore_ascii_case("exe") => entry,
                    _ => bail!("Expected an MCPB executable"),
                };
                (entry, false)
            }
            "node" => {
                ensure!(
                    matches!(command.as_deref(), None | Some("node")),
                    "Expected the MCPB Node runtime"
                );
                let entry = entry_path(entry_point)?;
                // Node must run the bundled script, not a flag such as `-e` or an external file.
                if let Some(script) = args.first() {
                    ensure!(
                        entry_path(script)? == entry,
                        "MCPB Node command must start with its entry point"
                    );
                    args.remove(0);
                }
                (entry, true)
            }
            runtime => bail!("Unsupported MCPB runtime: {runtime}"),
        };
        let entry = fs
            .canonicalize(&root.join(entry))
            .await
            .context("Missing MCPB entry point")?;
        ensure!(
            entry.starts_with(&root) && fs.is_file(&entry).await,
            "MCPB entry point must be a file inside the bundle"
        );
        let inputs = bundle_inputs(manifest.user_config, &mut env, &root)?;
        Ok(Self {
            inputs,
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
        let mut description = format!(
            "{} {} ({runtime})\nEntry point: {}",
            self.name,
            self.version,
            self.entry.display()
        );
        if !self.args.is_empty() {
            description.push_str(&format!("\nArguments: {:?}", self.args));
        }
        description
    }

    fn configure(&mut self, settings: &McpbContextServerSettings) -> Result<()> {
        let mut values = HashMap::default();
        for field in &self.inputs {
            if field.secret {
                ensure!(
                    !field.required || settings.registry_credentials.is_some(),
                    "Missing credentials for {}",
                    field.name
                );
                continue;
            }
            let value = settings
                .user_config
                .get(&field.name)
                .or(field.default.as_ref())
                .map_or("", String::as_str);
            ensure!(
                !field.required || !value.trim().is_empty(),
                "Missing bundle setting: {}",
                field.name
            );
            values.insert(field.name.as_str(), value);
        }
        for value in self.args.iter_mut().chain(self.env.values_mut()) {
            *value = expand(value, &self.archive.directory, &values)?;
        }
        Ok(())
    }
}

fn bundle_inputs(
    options: BTreeMap<String, UserOption>,
    env: &mut HashMap<String, String>,
    root: &Path,
) -> Result<Vec<RegistryInput>> {
    let mut fields = Vec::new();
    let mut names = HashSet::default();
    for (key, option) in options {
        ensure!(
            !option.multiple
                && matches!(
                    option.format.as_str(),
                    "string" | "boolean" | "number" | "file" | "directory"
                ),
            "Unsupported MCPB setting: {key}"
        );
        let variable = format!("${{user_config.{key}}}");
        let secret = option.sensitive
            || inputs::sensitive_key(&key.to_ascii_lowercase())
            || env.iter().any(|(name, value)| {
                value.contains(&variable) && inputs::sensitive_key(&name.to_ascii_lowercase())
            });
        // A secret must supply an entire environment variable. Store it under
        // that name so only the transport sees it, never the resolved command.
        let (kind, name) = if secret {
            let (name, _) = env
                .extract_if(|_, value| *value == variable)
                .next()
                .with_context(|| {
                    format!("Secret {key} must map directly to an environment variable")
                })?;
            (RegistryInputKind::Environment, name)
        } else {
            (RegistryInputKind::BundleSetting, key)
        };
        ensure!(names.insert(name.clone()), "Duplicate bundle input: {name}");
        let default = match option.default {
            Some(Value::String(value)) => Some(expand(&value, root, &HashMap::default())?),
            Some(value @ (Value::Bool(_) | Value::Number(_))) => Some(value.to_string()),
            Some(_) => bail!("Unsupported default for bundle setting: {name}"),
            None => None,
        };
        fields.push(RegistryInput {
            kind,
            name,
            description: option.description.or(option.title),
            placeholder: None,
            choices: Vec::new(),
            required: option.required,
            secret,
            value: None,
            default,
            format: Some(option.format),
            min: option.min,
            max: option.max,
        });
    }
    Ok(fields)
}

// Expand only manifest tokens. User values stay literal, including whitespace
// and any `${...}` in a file name.
fn expand(template: &str, root: &Path, values: &HashMap<&str, &str>) -> Result<String> {
    let mut result = String::new();
    let mut rest = template;
    while let Some((text, variable)) = rest.split_once("${") {
        result.push_str(text);
        let (key, after) = variable.split_once('}').context("Unclosed MCPB variable")?;
        match key {
            "__dirname" => result.push_str(&root.to_string_lossy()),
            "HOME" => result.push_str(&paths::home_dir().to_string_lossy()),
            "/" | "pathSeparator" => result.push(std::path::MAIN_SEPARATOR),
            _ => {
                let value = key
                    .strip_prefix("user_config.")
                    .and_then(|key| values.get(key))
                    .with_context(|| format!("Unsupported or sensitive MCPB variable: {key}"))?;
                result.push_str(value);
            }
        }
        rest = after;
    }
    result.push_str(rest);
    Ok(result)
}

fn entry_path(value: &str) -> Result<PathBuf> {
    let value = value
        .replace('\\', "/")
        .replace("${pathSeparator}", "/")
        .replace("${/}", "/");
    let value = value.strip_prefix("${__dirname}/").unwrap_or(&value);
    let path = Path::new(value.strip_prefix("./").unwrap_or(value));
    ensure!(
        !value.contains(':')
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
    let mut bundle =
        McpbBundle::open(&id.0, &settings.registry_version, &settings.mcpb, cx).await?;
    bundle.configure(settings)?;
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
        bundle
            .args
            .insert(0, bundle.entry.to_string_lossy().into_owned());
        bundle.env.extend(node_runtime::npm_command_env(&node));
        node
    } else {
        util::fs::make_file_executable(&bundle.entry).await?;
        bundle.entry
    };
    Ok(ResolvedPackage {
        command: ContextServerCommand {
            path,
            args: bundle.args,
            env: Some(bundle.env),
            timeout: None,
        },
        archive: Some(bundle.archive),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_registry_store::RegistryInputValues;
    use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
    use gpui::TestAppContext;
    use http_client::{AsyncBody, BlockedHttpClient, FakeHttpClient, Response};
    use serde_json::json;

    #[gpui::test]
    async fn selects_the_platform_binary_and_rejects_external_runtimes(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let directory = PathBuf::from(util::path!("/bundle"));
        let open = async |server: Value| {
            let manifest = json!({
                "manifest_version": "0.3", "name": "tools", "version": "2", "server": server
            });
            fs.insert_tree(
                &directory,
                json!({"manifest.json": manifest.to_string(), "server": {"tools.exe": ""}}),
            )
            .await;
            let archive = InstalledArchive {
                directory: directory.clone(),
                lease: None,
            };
            McpbBundle::from_archive(archive, fs.as_ref()).await
        };
        let launch = json!({"command": "${__dirname}/server/tools.exe", "args": ["--stdio"]});
        let bundle = open(json!({
            "type": "binary", "entry_point": "server/tools",
            "mcp_config": {"platform_overrides": {
                "darwin": launch, "linux": launch, "win32": launch, "freebsd": launch
            }}
        }))
        .await
        .expect("binary override");
        assert!(!bundle.node && bundle.entry.ends_with("server/tools.exe"));
        assert_eq!(bundle.args, ["--stdio"]);

        for server in [
            json!({"type": "python", "entry_point": "server/tools.exe"}),
            json!({"type": "node", "entry_point": "server/tools.exe", "mcp_config": {"command": "node", "args": ["-e", "code"]}}),
            json!({"type": "binary", "entry_point": "server/tools.exe", "mcp_config": {"command": "/bin/sh"}}),
        ] {
            assert!(open(server).await.is_err());
        }
    }

    #[gpui::test]
    async fn verifies_before_extraction_and_reopens_a_leased_bundle_offline(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let fs = fs::RealFs::new(None, cx.executor());
        let base = tempfile::tempdir().expect("cache");
        let manifest = json!({
            "manifest_version": "0.3", "name": "tools", "version": "1.2.3",
            "server": {"type": "node", "entry_point": "server/main.js",
                "mcp_config": {
                    "command": "node",
                    "args": ["${__dirname}/server/main.js", "--limit=${user_config.limit}", "${user_config.path}"],
                    "env": {"TOOLS_AUTH": "${user_config.auth}"}
                }},
            "user_config": {
                "auth": {"type": "string", "sensitive": true, "required": true},
                "limit": {"type": "number", "min": 1, "max": 10, "default": 3},
                "path": {"type": "directory", "required": true}
            }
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
        cx.update(|cx| {
            <dyn Fs>::set_global(fs, cx);
            cx.set_http_client(client);
        });
        let cx = &cx.to_async();
        let mut package = McpbPackage {
            url: "https://example.test/server.mcpb".into(),
            sha256: "0".repeat(64),
        };
        let error = McpbBundle::open_in(base.path(), "1", &package, cx)
            .await
            .err()
            .expect("bad digest");
        assert!(format!("{error:#}").contains("SHA-256 mismatch"));

        package.sha256 = digest;
        let mut bundle = McpbBundle::open_in(base.path(), "1", &package, cx)
            .await
            .expect("verified bundle");
        assert!(bundle.archive.lease.is_some());
        let [auth, limit, path] = bundle.inputs.as_slice() else {
            panic!("expected manifest fields");
        };
        let mut values = RegistryInputValues::default();
        values.add(auth, "fixture".into()).expect("secret");
        assert!(values.add(limit, "11".into()).is_err());
        values.add(path, "two words/${HOME}".into()).expect("path");
        assert_eq!(values.secrets.get("TOOLS_AUTH").expect("secret"), "fixture");
        assert!(!values.values.contains_key("TOOLS_AUTH"));
        let settings = McpbContextServerSettings {
            enabled: true,
            mcpb: package,
            registry_version: "1".into(),
            user_config: values.values,
            registry_credentials: Some("ref".into()),
        };
        bundle.args.push("--auth=${user_config.auth}".into());
        assert!(bundle.configure(&settings).is_err());
        drop(bundle);

        cx.update(|cx| cx.set_http_client(Arc::new(BlockedHttpClient)));
        let mut offline = McpbBundle::open_in(base.path(), "1", &settings.mcpb, cx)
            .await
            .expect("offline launch");
        assert!(offline.node && offline.entry.ends_with("server/main.js"));
        offline.configure(&settings).expect("configured offline");
        assert_eq!(offline.args, ["--limit=3", "two words/${HOME}"]);
        assert!(!offline.env.contains_key("TOOLS_AUTH"));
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
