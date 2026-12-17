use std::{collections::HashMap, path::PathBuf, sync::Arc};

use fs::Fs;
use serde::Deserialize;
use serde_json_lenient::Value;

use crate::{
    devcontainer_api::DevContainerError,
    devcontainer_json::{FeatureOptions, MountDefinition},
    safe_id_upper,
};

/// Parsed components of an OCI feature reference such as
/// `ghcr.io/devcontainers/features/aws-cli:1`.
///
/// Mirrors the CLI's `OCIRef` in `containerCollectionsOCI.ts`.
#[derive(Debug, Clone)]
pub(crate) struct OciFeatureRef {
    /// Registry hostname, e.g. `ghcr.io`
    pub registry: String,
    /// Full repository path within the registry, e.g. `devcontainers/features/aws-cli`
    pub path: String,
    /// Version tag, digest, or `latest`
    pub version: String,
}

/// Minimal representation of a `devcontainer-feature.json` file, used to
/// extract option default values after the feature tarball is downloaded.
///
/// See: https://containers.dev/implementors/features/#devcontainer-featurejson-properties
#[derive(Debug, Deserialize, Eq, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DevContainerFeatureJson {
    #[serde(rename = "id")]
    pub(crate) _id: Option<String>,
    #[serde(default)]
    pub(crate) options: HashMap<String, FeatureOptionDefinition>,
    pub(crate) mounts: Option<Vec<MountDefinition>>,
    pub(crate) init: Option<bool>,
    pub(crate) privileged: Option<bool>,
    pub(crate) entrypoint: Option<String>,
    pub(crate) container_env: Option<HashMap<String, String>>,
    pub(crate) cap_add: Option<Vec<String>>,
    pub(crate) security_opt: Option<Vec<String>>,
    pub(crate) customizations: Option<Value>,
    pub(crate) on_create_command: Option<Value>,
    pub(crate) update_content_command: Option<Value>,
    pub(crate) post_create_command: Option<Value>,
    pub(crate) post_start_command: Option<Value>,
    pub(crate) post_attach_command: Option<Value>,
}

/// A single option definition inside `devcontainer-feature.json`.
/// We only need the `default` field to populate env variables.
#[derive(Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct FeatureOptionDefinition {
    pub(crate) default: Option<Value>,
}

fn option_value_to_env(value: &Value) -> String {
    match value {
        Value::String(string) => string.clone(),
        Value::Array(items) => items
            .iter()
            .map(option_value_to_env)
            .collect::<Vec<_>>()
            .join(","),
        other => other.to_string(),
    }
}

impl FeatureOptionDefinition {
    fn serialize_default(&self) -> Option<String> {
        self.default.as_ref().map(option_value_to_env)
    }
}

#[derive(Debug, Eq, PartialEq, Default)]
pub(crate) struct FeatureManifest {
    consecutive_id: String,
    user_feature_id: String,
    file_path: PathBuf,
    feature_json: DevContainerFeatureJson,
}

impl FeatureManifest {
    pub(crate) fn new(
        consecutive_id: String,
        user_feature_id: String,
        file_path: PathBuf,
        feature_json: DevContainerFeatureJson,
    ) -> Self {
        Self {
            consecutive_id,
            user_feature_id,
            file_path,
            feature_json,
        }
    }
    pub(crate) fn container_env(&self) -> HashMap<String, String> {
        self.feature_json.container_env.clone().unwrap_or_default()
    }

    pub(crate) fn generate_dockerfile_feature_layer(
        &self,
        use_buildkit: bool,
        use_podman: bool,
        dest: &str,
    ) -> String {
        let id = &self.consecutive_id;
        if use_buildkit {
            let relabel = if use_podman { ",Z" } else { "" };
            format!(
                r#"
RUN --mount=type=bind,from=dev_containers_feature_content_source,source=./{id},target=/tmp/build-features-src/{id}{relabel} \
cp -ar /tmp/build-features-src/{id} {dest} \
&& chmod -R 0755 {dest}/{id} \
&& cd {dest}/{id} \
&& chmod +x ./devcontainer-features-install.sh \
&& ./devcontainer-features-install.sh \
&& rm -rf {dest}/{id}
"#,
            )
        } else {
            let source = format!("/tmp/build-features/{id}");
            let full_dest = format!("{dest}/{id}");
            format!(
                r#"
COPY --chown=root:root --from=dev_containers_feature_content_source {source} {full_dest}
RUN chmod -R 0755 {full_dest} \
&& cd {full_dest} \
&& chmod +x ./devcontainer-features-install.sh \
&& ./devcontainer-features-install.sh
"#
            )
        }
    }

    pub(crate) fn generate_dockerfile_env(&self) -> String {
        let mut layer = "".to_string();
        let env = self.container_env();
        let mut env: Vec<(&String, &String)> = env.iter().collect();
        env.sort();

        for (key, value) in env {
            layer = format!("{layer}ENV {key}={value}\n")
        }
        layer
    }

    /// Merges user options from devcontainer.json with default options defined in this feature manifest
    pub(crate) fn generate_merged_env(&self, options: &FeatureOptions) -> HashMap<String, String> {
        let mut merged: HashMap<String, String> = self
            .feature_json
            .options
            .iter()
            .filter_map(|(k, v)| {
                v.serialize_default()
                    .map(|v_some| (safe_id_upper(k), v_some))
            })
            .collect();

        match options {
            FeatureOptions::Bool(_) => {}
            FeatureOptions::String(version) => {
                merged.insert("VERSION".to_string(), version.clone());
            }
            FeatureOptions::Options(map) => {
                for (key, value) in map {
                    merged.insert(safe_id_upper(key), option_value_to_env(value));
                }
            }
        }
        merged
    }

    pub(crate) async fn write_feature_env(
        &self,
        fs: &Arc<dyn Fs>,
        options: &FeatureOptions,
    ) -> Result<String, DevContainerError> {
        let merged_env = self.generate_merged_env(options);

        let mut env_vars: Vec<(&String, &String)> = merged_env.iter().collect();
        env_vars.sort();

        let mut env_file_content = String::new();
        for (key, value) in env_vars {
            let quoted_value = shlex::try_quote(value).map_err(|error| {
                log::error!("error quoting devcontainer feature option {key}: {error}");
                DevContainerError::DevContainerParseFailed
            })?;
            env_file_content.push_str(key);
            env_file_content.push('=');
            env_file_content.push_str(&quoted_value);
            env_file_content.push('\n');
        }

        fs.write(
            &self.file_path.join("devcontainer-features.env"),
            env_file_content.as_bytes(),
        )
        .await
        .map_err(|e| {
            log::error!("error writing devcontainer feature environment: {e}");
            DevContainerError::FilesystemError
        })?;

        Ok(env_file_content)
    }

    pub(crate) fn mounts(&self) -> Vec<MountDefinition> {
        if let Some(mounts) = &self.feature_json.mounts {
            mounts.clone()
        } else {
            vec![]
        }
    }

    pub(crate) fn init(&self) -> bool {
        self.feature_json.init.unwrap_or(false)
    }

    pub(crate) fn privileged(&self) -> bool {
        self.feature_json.privileged.unwrap_or(false)
    }

    pub(crate) fn entrypoint(&self) -> Option<String> {
        self.feature_json.entrypoint.clone()
    }

    pub(crate) fn cap_add(&self) -> Vec<String> {
        self.feature_json.cap_add.clone().unwrap_or_default()
    }

    pub(crate) fn security_opt(&self) -> Vec<String> {
        self.feature_json.security_opt.clone().unwrap_or_default()
    }

    pub(crate) fn file_path(&self) -> PathBuf {
        self.file_path.clone()
    }

    pub(crate) fn build_metadata_entry(
        &self,
    ) -> serde_json_lenient::Map<String, serde_json_lenient::Value> {
        use serde_json_lenient::Value;
        let mut entry = serde_json_lenient::Map::new();
        entry.insert(
            "id".to_string(),
            Value::String(self.user_feature_id.clone()),
        );
        if let Some(true) = self.feature_json.init {
            entry.insert("init".to_string(), Value::Bool(true));
        }
        if let Some(true) = self.feature_json.privileged {
            entry.insert("privileged".to_string(), Value::Bool(true));
        }
        if let Some(caps) = &self.feature_json.cap_add {
            if !caps.is_empty() {
                entry.insert(
                    "capAdd".to_string(),
                    Value::Array(caps.iter().map(|s| Value::String(s.clone())).collect()),
                );
            }
        }
        if let Some(opts) = &self.feature_json.security_opt {
            if !opts.is_empty() {
                entry.insert(
                    "securityOpt".to_string(),
                    Value::Array(opts.iter().map(|s| Value::String(s.clone())).collect()),
                );
            }
        }
        if let Some(ep) = &self.feature_json.entrypoint {
            entry.insert("entrypoint".to_string(), Value::String(ep.clone()));
        }
        if let Some(mounts) = &self.feature_json.mounts {
            if !mounts.is_empty() {
                entry.insert(
                    "mounts".to_string(),
                    Value::Array(
                        mounts
                            .iter()
                            .filter_map(|mount| serde_json_lenient::to_value(mount).ok())
                            .collect(),
                    ),
                );
            }
        }
        if let Some(customizations) = &self.feature_json.customizations {
            if !customizations.is_null() {
                entry.insert("customizations".to_string(), customizations.clone());
            }
        }
        for (key, value) in [
            ("onCreateCommand", &self.feature_json.on_create_command),
            (
                "updateContentCommand",
                &self.feature_json.update_content_command,
            ),
            ("postCreateCommand", &self.feature_json.post_create_command),
            ("postStartCommand", &self.feature_json.post_start_command),
            ("postAttachCommand", &self.feature_json.post_attach_command),
        ] {
            if let Some(value) = value {
                if !value.is_null() {
                    entry.insert(key.to_string(), value.clone());
                }
            }
        }
        entry
    }
}

/// Parses an OCI feature reference string into its components.
///
/// Handles formats like:
/// - `ghcr.io/devcontainers/features/aws-cli:1`
/// - `ghcr.io/user/repo/go`  (implicitly `:latest`)
/// - `ghcr.io/devcontainers/features/rust@sha256:abc123`
///
/// Returns `None` for local paths (`./…`) and direct tarball URIs (`https://…`).
pub(crate) fn parse_oci_feature_ref(input: &str) -> Option<OciFeatureRef> {
    if input.starts_with('.')
        || input.starts_with('/')
        || input.starts_with("https://")
        || input.starts_with("http://")
    {
        return None;
    }

    let input_lower = input.to_lowercase();

    let (resource, version) = if let Some(at_idx) = input_lower.rfind('@') {
        // Digest-based: ghcr.io/foo/bar@sha256:abc
        (
            input_lower[..at_idx].to_string(),
            input_lower[at_idx + 1..].to_string(),
        )
    } else {
        let last_slash = input_lower.rfind('/');
        let last_colon = input_lower.rfind(':');
        match (last_slash, last_colon) {
            (Some(slash), Some(colon)) if colon > slash => (
                input_lower[..colon].to_string(),
                input_lower[colon + 1..].to_string(),
            ),
            _ => (input_lower, "latest".to_string()),
        }
    };

    let parts: Vec<&str> = resource.split('/').collect();
    if parts.len() < 3 {
        return None;
    }

    let registry = parts[0].to_string();
    let path = parts[1..].join("/");

    Some(OciFeatureRef {
        registry,
        path,
        version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json_lenient::json;

    #[test]
    fn test_merged_env_formats_user_and_default_option_values() {
        let manifest = FeatureManifest::new(
            "apt-packages_0".to_string(),
            "ghcr.io/rocker-org/devcontainer-features/apt-packages:1".to_string(),
            PathBuf::new(),
            DevContainerFeatureJson {
                options: HashMap::from([
                    (
                        "packages".to_string(),
                        FeatureOptionDefinition {
                            default: Some(json!("")),
                        },
                    ),
                    (
                        "upgradePackages".to_string(),
                        FeatureOptionDefinition {
                            default: Some(json!(false)),
                        },
                    ),
                    (
                        "extraPackages".to_string(),
                        FeatureOptionDefinition {
                            default: Some(json!(["curl", "nano"])),
                        },
                    ),
                ]),
                ..DevContainerFeatureJson::default()
            },
        );
        let options = serde_json_lenient::from_value::<FeatureOptions>(json!({
            "packages": ["libsnappy-dev", "libvips-dev", "xauth"],
            "emptyPackages": [],
            "timeout": 30,
            "extraConfig": null,
            "settings": {"b": 1, "a": 2},
        }))
        .unwrap();

        assert_eq!(
            manifest.generate_merged_env(&options),
            HashMap::from([
                (
                    "PACKAGES".to_string(),
                    "libsnappy-dev,libvips-dev,xauth".to_string()
                ),
                ("EMPTYPACKAGES".to_string(), "".to_string()),
                ("UPGRADEPACKAGES".to_string(), "false".to_string()),
                ("EXTRAPACKAGES".to_string(), "curl,nano".to_string()),
                ("TIMEOUT".to_string(), "30".to_string()),
                ("EXTRACONFIG".to_string(), "null".to_string()),
                ("SETTINGS".to_string(), r#"{"b":1,"a":2}"#.to_string()),
            ])
        );
    }
}
