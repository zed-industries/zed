use std::{collections::HashMap, path::PathBuf};

use async_trait::async_trait;
use semver::Version;
use serde::{Deserialize, Deserializer, Serialize, de};
use smol::lock::OnceCell;
use util::command::Command;

use crate::{
    command_json::{evaluate_json_command, evaluate_yaml_command},
    devcontainer_api::DevContainerError,
    devcontainer_json::MountDefinition,
    devcontainer_manifest::command_to_shell_string,
};

#[derive(Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerPs {
    #[serde(alias = "ID")]
    pub(crate) id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerState {
    pub(crate) running: bool,
    #[serde(default)]
    pub(crate) started_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerInspect {
    pub(crate) id: String,
    pub(crate) config: DockerInspectConfig,
    pub(crate) mounts: Option<Vec<DockerInspectMount>>,
    pub(crate) state: Option<DockerState>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerConfigLabels {
    #[serde(
        default,
        rename = "devcontainer.metadata",
        deserialize_with = "deserialize_metadata"
    )]
    pub(crate) metadata: Option<Vec<HashMap<String, serde_json_lenient::Value>>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerInspectConfig {
    #[serde(default, deserialize_with = "deserialize_nullable_labels")]
    pub(crate) labels: DockerConfigLabels,
    #[serde(rename = "User")]
    pub(crate) image_user: Option<String>,
    #[serde(default)]
    pub(crate) env: Vec<String>,
}

impl DockerInspectConfig {
    pub(crate) fn env_as_map(&self) -> Result<HashMap<String, String>, DevContainerError> {
        let mut map = HashMap::new();
        for env_var in &self.env {
            let Some((key, value)) = env_var.split_once('=') else {
                log::warn!("Skipping environment variable without a value: {env_var}");
                continue;
            };
            map.insert(key.to_string(), value.to_string());
        }
        Ok(map)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerInspectMount {
    pub(crate) source: String,
    pub(crate) destination: String,
}

struct PasswdEntry {
    name: String,
    uid: u32,
    gid: u32,
}

impl PasswdEntry {
    fn parse(entry: &str) -> anyhow::Result<Self> {
        // syntax: name:_:uid:gid:...
        let mut split = entry.split(':');
        let name = split
            .nth(0)
            .ok_or_else(|| anyhow::anyhow!("Missing username"))?
            .to_string();
        let uid = split
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("Missing uid"))?
            .parse()?;
        let gid = split
            .nth(0)
            .ok_or_else(|| anyhow::anyhow!("Missing gid"))?
            .parse()?;
        Ok(Self { name, uid, gid })
    }
}

struct GroupEntry {
    name: String,
    gid: u32,
}

impl GroupEntry {
    fn parse(entry: &str) -> anyhow::Result<Self> {
        // syntax: name:_:gid:...
        let mut split = entry.split(':');
        let name = split
            .nth(0)
            .ok_or_else(|| anyhow::anyhow!("Missing name"))?
            .to_string();
        let gid = split
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("Missing gid"))?
            .parse()?;
        Ok(Self { name, gid })
    }
}

fn lookup_user_ids(
    query: &str,
    passwd_content: &str,
    group_content: &str,
) -> Option<PartialUserIds> {
    let (user, group) = query
        .split_once(':')
        .map_or((query, None), |(user, group)| (user, Some(group)));
    let explicit_uid = user.parse().ok();
    let (uid, primary_gid) = passwd_content
        .lines()
        .filter_map(|line| PasswdEntry::parse(line).ok())
        .find(|entry| Some(entry.uid) == explicit_uid || entry.name == user)
        .map(|entry| (entry.uid, Some(entry.gid)))
        .or_else(|| match user {
            "root" => Some((0, Some(0))),
            _ if let Some(uid) = explicit_uid => Some((uid, None)),
            _ => None,
        })?;
    let gid = match group {
        Some(group) if let Ok(gid) = group.parse() => Some(gid),
        Some(group) => Some(
            group_content
                .lines()
                .filter_map(|line| GroupEntry::parse(line).ok())
                .find(|entry| entry.name == group)
                .map(|entry| entry.gid)
                .or_else(|| match group {
                    "root" => Some(0),
                    _ => None,
                })?,
        ),
        None => primary_gid,
    };
    Some(PartialUserIds { uid, gid })
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeServiceBuild {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dockerfile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) args: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) additional_contexts: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeServicePort {
    #[serde(deserialize_with = "deserialize_string_or_int")]
    pub(crate) target: String,
    #[serde(deserialize_with = "deserialize_string_or_int")]
    pub(crate) published: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) host_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) app_protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
}

fn deserialize_string_or_int<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrInt {
        String(String),
        Int(u32),
    }

    match StringOrInt::deserialize(deserializer)? {
        StringOrInt::String(s) => Ok(s),
        StringOrInt::Int(b) => Ok(b.to_string()),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeService {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) entrypoint: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cap_add: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) security_opt: Option<Vec<String>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_labels"
    )]
    pub(crate) labels: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) build: Option<DockerComposeServiceBuild>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) privileged: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) init: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_compose_volumes"
    )]
    pub(crate) volumes: Vec<MountDefinition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) env_file: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) ports: Vec<DockerComposeServicePort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) network_mode: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_nullable_vec"
    )]
    pub(crate) command: Vec<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_environment"
    )]
    pub(crate) environment: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeVolume {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    pub(crate) services: HashMap<String, DockerComposeService>,
    #[serde(default, deserialize_with = "deserialize_compose_top_level_volumes")]
    pub(crate) volumes: HashMap<String, DockerComposeVolume>,
}

#[derive(Debug, Clone, Deserialize)]
struct DockerVersionClientOrServer {
    #[serde(rename = "Version")]
    version: Version,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DockerVersion {
    #[serde(rename = "Client")]
    client: DockerVersionClientOrServer,
    #[serde(rename = "Server")]
    server: Option<DockerVersionClientOrServer>,
}

impl DockerVersion {
    async fn from_cli(docker_cli: &str) -> Result<Self, DevContainerError> {
        let mut command = Command::new(docker_cli);
        command.args(["version", "--format", "json"]);
        match evaluate_json_command::<DockerVersion>(command).await {
            Ok(None) => Err(DevContainerError::DockerNotAvailable),
            Ok(Some(version)) => Ok(version),
            Err(e) => Err(e),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(client_version: Version, server_version: Option<Version>) -> Self {
        Self {
            client: DockerVersionClientOrServer {
                version: client_version,
            },
            server: server_version.map(|version| DockerVersionClientOrServer { version }),
        }
    }

    pub(crate) fn client_version(&self) -> Version {
        self.client.version.clone()
    }

    pub(crate) fn server_version(&self) -> Version {
        match &self.server {
            Some(server) => server.version.clone(),
            None => self.client_version(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct DockerInfoPodmanSecurity {
    rootless: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct DockerInfoPodmanHost {
    security: DockerInfoPodmanSecurity,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DockerInfo {
    /// Only present for Podman
    host: Option<DockerInfoPodmanHost>,
    /// Only present for Docker
    #[serde(rename = "SecurityOptions")]
    security_options: Option<Vec<String>>,
}

impl DockerInfo {
    async fn from_cli(docker_cli: &str) -> Result<Self, DevContainerError> {
        let mut command = Command::new(docker_cli);
        command.args(["info", "--format", "json"]);
        match evaluate_json_command::<DockerInfo>(command).await {
            Ok(None) => Err(DevContainerError::DockerNotAvailable),
            Ok(Some(info)) => Ok(info),
            Err(e) => Err(e),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(rootless: bool) -> Self {
        Self {
            host: Some(DockerInfoPodmanHost {
                security: DockerInfoPodmanSecurity { rootless },
            }),
            security_options: None,
        }
    }

    pub(crate) fn rootless(&self) -> bool {
        if let Some(host) = &self.host {
            return host.security.rootless;
        }
        self.security_options
            .iter()
            .flatten()
            .any(|option| option.split(',').any(|field| field == "name=rootless"))
    }
}

pub(crate) struct Docker {
    docker_cli: String,
    version: OnceCell<Result<DockerVersion, DevContainerError>>,
    info: OnceCell<Result<DockerInfo, DevContainerError>>,
    has_buildx: bool,
}

impl DockerInspect {
    pub(crate) fn is_running(&self) -> bool {
        self.state.as_ref().map_or(false, |s| s.running)
    }
}

impl Docker {
    pub(crate) async fn new(docker_cli: &str, use_buildkit: Option<bool>) -> Self {
        let has_buildx = if docker_cli == "podman" {
            false
        } else if let Some(use_buildkit) = use_buildkit {
            // Honor the explicit `dev_container_use_buildkit` setting. Setting it
            // to `false` forces the classic Docker builder for Docker-compatible
            // engines that lack an integrated BuildKit (e.g. Apple Container via
            // a Docker-API bridge), where BuildKit builds cannot resolve
            // locally-built images. The classic builder builds the feature
            // content as an image and references it with an ordinary
            // multi-stage `FROM`.
            use_buildkit
        } else {
            let output = Command::new(docker_cli)
                .args(["buildx", "version"])
                .output()
                .await;
            output.map(|o| o.status.success()).unwrap_or(false)
        };
        if !has_buildx && docker_cli != "podman" {
            log::info!(
                "Using the classic Docker builder for dev container builds (BuildKit unavailable or disabled)"
            );
        }
        Self {
            docker_cli: docker_cli.to_string(),
            version: OnceCell::new(),
            info: OnceCell::new(),
            has_buildx,
        }
    }

    async fn pull_image(&self, image: &String) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);
        command.args(&["pull", "--", image]);

        let output = command.output().await.map_err(|e| {
            log::error!("Error pulling image: {e}");
            DevContainerError::ResourceFetchFailed
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success result from docker pull: {stderr}");
            return Err(DevContainerError::ResourceFetchFailed);
        }
        Ok(())
    }

    fn create_docker_query_containers(&self, filters: Vec<String>) -> Command {
        let mut command = Command::new(&self.docker_cli);
        command.args(&["ps", "-a"]);

        for filter in filters {
            command.arg("--filter");
            command.arg(filter);
        }
        command.arg("--format={{ json . }}");
        command
    }

    fn create_docker_inspect(&self, id: &str) -> Command {
        let mut command = Command::new(&self.docker_cli);
        command.args(&["inspect", "--format={{json . }}", id]);
        command
    }

    fn create_docker_compose_config_command(&self, config_files: &Vec<PathBuf>) -> Command {
        let mut command = Command::new(&self.docker_cli);
        command.arg("compose");
        for file_path in config_files {
            command.args(&["-f", &file_path.display().to_string()]);
        }
        command.arg("config");
        command
    }
}

#[async_trait]
impl DockerClient for Docker {
    fn is_podman(&self) -> bool {
        self.docker_cli == "podman"
    }

    async fn version(&self) -> Result<DockerVersion, DevContainerError> {
        self.version
            .get_or_init(|| DockerVersion::from_cli(&self.docker_cli))
            .await
            .clone()
    }

    async fn info(&self) -> Result<DockerInfo, DevContainerError> {
        self.info
            .get_or_init(|| DockerInfo::from_cli(&self.docker_cli))
            .await
            .clone()
    }

    async fn inspect(&self, id: &String) -> Result<DockerInspect, DevContainerError> {
        // Always try inspect first — avoid pulling unless necessary.
        let command = self.create_docker_inspect(id);
        match evaluate_json_command::<DockerInspect>(command).await {
            Ok(Some(docker_inspect)) => return Ok(docker_inspect),
            Ok(None) | Err(_) => {}
        }

        // Inspect failed — try pulling and retry.
        self.pull_image(id).await.ok();

        let command = self.create_docker_inspect(id);
        let Some(docker_inspect): Option<DockerInspect> = evaluate_json_command(command).await?
        else {
            log::error!("Docker inspect produced no deserializable output");
            return Err(DevContainerError::CommandFailed(self.docker_cli.clone()));
        };
        Ok(docker_inspect)
    }

    async fn get_docker_compose_config(
        &self,
        config_files: &Vec<PathBuf>,
    ) -> Result<Option<DockerComposeConfig>, DevContainerError> {
        let command = self.create_docker_compose_config_command(config_files);
        evaluate_yaml_command(command).await
    }

    async fn docker_compose_build(
        &self,
        config_files: &Vec<PathBuf>,
        project_name: &str,
        services: Option<&Vec<String>>,
    ) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);
        if !self.is_podman() {
            if self.has_buildx {
                command.env("DOCKER_BUILDKIT", "1");
            } else {
                // Without a usable BuildKit, build through the classic builder so
                // multi-stage `FROM` of locally-built images (the feature content
                // image) resolves from the daemon's image store.
                command.env("DOCKER_BUILDKIT", "0");
                command.env("COMPOSE_DOCKER_CLI_BUILD", "0");
            }
        }
        command.args(&["compose", "--project-name", project_name]);
        for docker_compose_file in config_files {
            command.args(&["-f", &docker_compose_file.display().to_string()]);
        }
        command.arg("build");
        if let Some(services) = services {
            command.args(services);
        }

        let output = command.output().await.map_err(|e| {
            log::error!("Error running docker compose up: {e}");
            DevContainerError::CommandFailed(command.get_program().display().to_string())
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success status from docker compose up: {}", stderr);
            return Err(DevContainerError::CommandFailed(
                command.get_program().display().to_string(),
            ));
        }

        Ok(())
    }
    async fn run_docker_exec(
        &self,
        container_id: &str,
        remote_folder: &str,
        user: &str,
        env: &HashMap<String, String>,
        inner_command: Command,
    ) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);

        command.args(&["exec", "-w", remote_folder, "-u", user]);

        for (k, v) in env.iter() {
            command.arg("-e");
            let env_declaration = format!("{}={}", k, v);
            command.arg(&env_declaration);
        }

        command.arg(container_id);

        command.arg("sh");

        let inner_program_script = if inner_command.get_args().next().is_none() {
            inner_command.get_program().display().to_string()
        } else {
            command_to_shell_string(&inner_command)
        };
        command.args(&["-c", &inner_program_script]);

        let output = command.output().await.map_err(|e| {
            log::error!("Error running command {e} in container exec");
            DevContainerError::ContainerNotValid(container_id.to_string())
        })?;
        let std_out = String::from_utf8_lossy(&output.stdout);
        log::debug!("Command output:\n {std_out}");
        if !output.status.success() {
            let std_err = String::from_utf8_lossy(&output.stderr);
            log::error!("Command produced a non-successful output. StdErr: {std_err}");
            return Err(DevContainerError::DevContainerScriptsFailed);
        }

        Ok(())
    }
    async fn start_container(&self, id: &str) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);

        command.args(&["start", id]);

        let output = command.output().await.map_err(|e| {
            log::error!("Error running docker start: {e}");
            DevContainerError::CommandFailed(command.get_program().display().to_string())
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success status from docker start: {stderr}");
            return Err(DevContainerError::CommandFailed(
                command.get_program().display().to_string(),
            ));
        }

        Ok(())
    }

    async fn find_process_by_filters(
        &self,
        filters: Vec<String>,
    ) -> Result<Option<DockerPs>, DevContainerError> {
        let mut command = self.create_docker_query_containers(filters);
        let output = command.output().await.map_err(|e| {
            log::error!("Error running command {:?}: {e}", command);
            DevContainerError::CommandFailed(command.get_program().display().to_string())
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success status from docker ps: {stderr}");
            return Err(DevContainerError::CommandFailed(
                command.get_program().display().to_string(),
            ));
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        parse_find_process_output(&raw).map_err(|e| {
            // Preserve the dedicated multi-match error; log and re-wrap other parse failures.
            if let DevContainerError::MultipleMatchingContainers(_) = &e {
                e
            } else {
                log::error!("Error parsing docker ps output: {e}");
                DevContainerError::CommandFailed(command.get_program().display().to_string())
            }
        })
    }

    async fn resolve_user_ids(
        &self,
        image: &str,
        user: &str,
        additional_mounts: &[MountDefinition],
    ) -> Result<PartialUserIds, DevContainerError> {
        // Skip potentially expensive container spawn if `user` is exactly in `uid:gid` form
        if let Some((uid, gid)) = user.split_once(':')
            && let Ok(uid) = uid.parse()
            && let Ok(gid) = gid.parse()
        {
            return Ok(PartialUserIds {
                uid,
                gid: Some(gid),
            });
        }

        // Spawn a small container to dump out the contents of the files needed for lookup
        const MARKER: &str = "=====ZED_DELIM_7f3a9c=====";
        let mut dump_command = Command::new(&self.docker_cli);
        dump_command.args(&[
            "run",
            "--rm",
            "--user",
            "0:0",
            "--workdir",
            "/",
            "--entrypoint",
            "/bin/sh",
        ]);
        if self.is_podman() {
            dump_command.arg("--security-opt=label=disable");
            // --userns=host is Podman's default behavior, but it may be overridden by
            // containers.conf or envvars. Set it explicitly here to avoid subid exhaustion.
            dump_command.arg("--userns=host");
        }
        for mount in additional_mounts {
            dump_command.arg("--mount");
            dump_command.arg(mount.to_string());
        }
        dump_command.args(&[image, "-c"]);
        dump_command.arg(format!(
            "cat /etc/passwd; printf '{MARKER}'; cat /etc/group; true"
        ));
        let (passwd_content, group_content) = match dump_command.output().await {
            Ok(output) if output.status.success() => {
                match String::from_utf8_lossy(&output.stdout).split_once(MARKER) {
                    Some((passwd_content, group_content)) => {
                        (passwd_content.to_string(), group_content.to_string())
                    }
                    None => {
                        log::error!(
                            "Failed to resolve user ids for {user}: corrupt output from container: {:?} stderr={:?}",
                            output.status,
                            String::from_utf8_lossy(&output.stderr)
                        );
                        return Err(DevContainerError::CommandFailed(self.docker_cli.clone()));
                    }
                }
            }
            Ok(output) if matches!(output.status.code(), Some(126 | 127)) => {
                // Container command failed, so there's no usable /bin/sh in the image.
                // Treat this as if `/etc/passwd` and `/etc/group` are empty.
                log::warn!(
                    "Failed to fetch /etc/passwd and /etc/group from container: {:?} stderr={:?}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
                (String::new(), String::new())
            }
            Ok(output) => {
                log::error!(
                    "Failed to resolve user ids for {user}: container exited with error: {:?} stderr={:?}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
                return Err(DevContainerError::CommandFailed(self.docker_cli.clone()));
            }
            Err(err) => {
                log::error!(
                    "Failed to resolve user ids for {user}: failed to spawn container: {err:?}"
                );
                return Err(DevContainerError::CommandFailed(self.docker_cli.clone()));
            }
        };

        // Lookup the requested user/group from the contents.
        match lookup_user_ids(user, &passwd_content, &group_content) {
            Some(ids) => Ok(ids),
            None => {
                log::error!(
                    "Failed to resolve user ids for {user}: could not find user/group {user:?} in /etc/passwd or /etc/group"
                );
                Err(DevContainerError::CommandFailed(self.docker_cli.clone()))
            }
        }
    }

    fn docker_cli(&self) -> String {
        self.docker_cli.clone()
    }

    fn supports_compose_buildkit(&self) -> bool {
        self.has_buildx
    }
}

/// Parses output of `docker ps -a --format={{ json . }}`. When a single
/// container matches the label filters, docker emits one JSON object; when
/// multiple match, it emits newline-delimited JSON (one object per line).
///
/// Returns `Ok(None)` for no matches, `Ok(Some(_))` for exactly one match,
/// and `DevContainerError::MultipleMatchingContainers` for ≥2 matches — the
/// spec expects identifying labels to be unique per project, so the caller
/// can't silently pick one.
fn parse_find_process_output(raw: &str) -> Result<Option<DockerPs>, DevContainerError> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let containers: Vec<DockerPs> = serde_json_lenient::Deserializer::from_str(raw)
        .into_iter::<DockerPs>()
        .collect::<Result<_, _>>()
        .map_err(|e| {
            DevContainerError::CommandFailed(format!("failed to parse docker ps output: {e}"))
        })?;
    match containers.len() {
        0 => Ok(None),
        1 => Ok(containers.into_iter().next()),
        _ => Err(DevContainerError::MultipleMatchingContainers(
            containers.into_iter().map(|c| c.id).collect(),
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UserIds {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartialUserIds {
    pub(crate) uid: u32,
    pub(crate) gid: Option<u32>,
}

impl From<UserIds> for PartialUserIds {
    fn from(value: UserIds) -> Self {
        Self {
            uid: value.uid,
            gid: Some(value.gid),
        }
    }
}

#[async_trait]
pub(crate) trait DockerClient {
    /// Returns true if the DockerClient is a Podman runtime
    fn is_podman(&self) -> bool;
    /// Return the versions of the Docker CLI and runtime/server
    async fn version(&self) -> Result<DockerVersion, DevContainerError>;
    /// Return information about the Docker runtime/server
    async fn info(&self) -> Result<DockerInfo, DevContainerError>;
    async fn inspect(&self, id: &String) -> Result<DockerInspect, DevContainerError>;
    async fn get_docker_compose_config(
        &self,
        config_files: &Vec<PathBuf>,
    ) -> Result<Option<DockerComposeConfig>, DevContainerError>;
    async fn docker_compose_build(
        &self,
        config_files: &Vec<PathBuf>,
        project_name: &str,
        services: Option<&Vec<String>>,
    ) -> Result<(), DevContainerError>;
    async fn run_docker_exec(
        &self,
        container_id: &str,
        remote_folder: &str,
        user: &str,
        env: &HashMap<String, String>,
        inner_command: Command,
    ) -> Result<(), DevContainerError>;
    async fn start_container(&self, id: &str) -> Result<(), DevContainerError>;
    async fn find_process_by_filters(
        &self,
        filters: Vec<String>,
    ) -> Result<Option<DockerPs>, DevContainerError>;
    /// Look up the numeric UID and GID when running as `user` inside of an `image`.
    async fn resolve_user_ids(
        &self,
        image: &str,
        user: &str,
        additional_mounts: &[MountDefinition],
    ) -> Result<PartialUserIds, DevContainerError>;
    fn supports_compose_buildkit(&self) -> bool;
    /// This operates as an escape hatch for more custom uses of the docker API.
    /// See DevContainerManifest::create_docker_build as an example
    fn docker_cli(&self) -> String;
}

fn deserialize_environment<'de, D>(
    deserializer: D,
) -> Result<Option<HashMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(value) = Option::<serde_json_lenient::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };

    match value {
        serde_json_lenient::Value::Object(object) => Ok(Some(
            object
                .into_iter()
                .filter_map(|(key, value)| match value {
                    serde_json_lenient::Value::Null => None,
                    serde_json_lenient::Value::String(value) => Some((key, value)),
                    other => Some((key, other.to_string())),
                })
                .collect(),
        )),
        serde_json_lenient::Value::Array(values) => Ok(Some(
            values
                .into_iter()
                .filter_map(|value| {
                    let value = value.as_str()?;
                    let (key, value) = value.split_once('=').unwrap_or((value, ""));
                    Some((key.to_string(), value.to_string()))
                })
                .collect(),
        )),
        _ => Ok(None),
    }
}

fn deserialize_labels<'de, D>(deserializer: D) -> Result<Option<HashMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct LabelsVisitor;

    impl<'de> de::Visitor<'de> for LabelsVisitor {
        type Value = Option<HashMap<String, String>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a sequence of strings or a map of string key-value pairs")
        }

        fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
        where
            A: de::SeqAccess<'de>,
        {
            let values = Vec::<String>::deserialize(de::value::SeqAccessDeserializer::new(seq))?;

            Ok(Some(
                values
                    .iter()
                    .filter_map(|v| {
                        let (key, value) = v.split_once('=')?;
                        Some((key.to_string(), value.to_string()))
                    })
                    .collect(),
            ))
        }

        fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
        where
            M: de::MapAccess<'de>,
        {
            HashMap::<String, String>::deserialize(de::value::MapAccessDeserializer::new(map))
                .map(|v| Some(v))
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }
    }

    deserializer.deserialize_any(LabelsVisitor)
}

fn deserialize_compose_volumes<'de, D>(deserializer: D) -> Result<Vec<MountDefinition>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum VolumeItem {
        Object(MountDefinition),
        String(String),
    }

    let items = Vec::<VolumeItem>::deserialize(deserializer)?;
    items
        .into_iter()
        .map(|item| match item {
            VolumeItem::Object(mount) => Ok(mount),
            VolumeItem::String(s) => parse_compose_volume_string(&s)
                .ok_or_else(|| de::Error::custom(format!("invalid volume string: {s}"))),
        })
        .collect()
}

/// Parses Docker Compose short volume syntax: `[SOURCE:]TARGET[:MODE]`.
/// A leading drive letter (e.g. `C:`) on the source is treated as part of the
/// path rather than as a source/target separator.
fn parse_compose_volume_string(s: &str) -> Option<MountDefinition> {
    let bytes = s.as_bytes();

    // Find the colon that separates source from target, skipping a possible
    // Windows drive-letter prefix (single ASCII letter followed by `:`).
    let separator_start = if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2).map_or(false, |&b| b == b'/' || b == b'\\')
    {
        // Skip past the drive letter prefix (e.g. "C:\")
        3
    } else {
        0
    };

    if let Some(colon_pos) = s[separator_start..].find(':') {
        let colon_pos = colon_pos + separator_start;
        let source = &s[..colon_pos];

        let rest = &s[colon_pos + 1..];

        // `rest` may itself start with a Windows drive letter, so skip past
        // that before looking for a second colon that would delimit the mode.
        let mode_search_start = if rest.len() >= 2
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
        {
            2
        } else {
            0
        };

        let (target, _mode) = if let Some(pos) = rest[mode_search_start..].find(':') {
            let pos = pos + mode_search_start;
            (&rest[..pos], Some(&rest[pos + 1..]))
        } else {
            (rest, None)
        };

        if target.is_empty() {
            return None;
        }

        Some(MountDefinition {
            source: Some(source.to_string()),
            target: target.to_string(),
            mount_type: None,
            ..Default::default()
        })
    } else {
        // No colon at all — anonymous volume with only a target path
        if s.is_empty() {
            return None;
        }
        Some(MountDefinition {
            source: None,
            target: s.to_string(),
            mount_type: None,
            ..Default::default()
        })
    }
}

fn deserialize_compose_top_level_volumes<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, DockerComposeVolume>, D::Error>
where
    D: Deserializer<'de>,
{
    let map: HashMap<String, Option<DockerComposeVolume>> = HashMap::deserialize(deserializer)?;
    Ok(map
        .into_iter()
        .map(|(key, value)| (key, value.unwrap_or_default()))
        .collect())
}

fn deserialize_nullable_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<Vec<T>>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}

fn deserialize_nullable_labels<'de, D>(deserializer: D) -> Result<DockerConfigLabels, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<DockerConfigLabels>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}

fn deserialize_metadata<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<HashMap<String, serde_json_lenient::Value>>>, D::Error>
where
    D: Deserializer<'de>,
{
    let s: Option<String> = Option::deserialize(deserializer)?;
    match s {
        Some(json_string) => {
            // The devcontainer metadata label can be either a JSON array (e.g. from
            // image-based devcontainers) or a single JSON object (e.g. from
            // docker-compose-based devcontainers created by the devcontainer CLI).
            // Handle both formats.
            let parsed: Vec<HashMap<String, serde_json_lenient::Value>> =
                serde_json_lenient::from_str(&json_string).or_else(|_| {
                    let single: HashMap<String, serde_json_lenient::Value> =
                        serde_json_lenient::from_str(&json_string).map_err(|e| {
                            log::error!("Error deserializing metadata: {e}");
                            serde::de::Error::custom(e)
                        })?;
                    Ok(vec![single])
                })?;
            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::HashMap,
        ffi::OsStr,
        process::{ExitStatus, Output},
    };

    use semver::Version;
    use smol::lock::OnceCell;

    use crate::{
        command_json::deserialize_json_output,
        devcontainer_api::DevContainerError,
        devcontainer_json::MountDefinition,
        docker::{
            Docker, DockerClient, DockerComposeConfig, DockerComposeService,
            DockerComposeServicePort, DockerComposeVolume, DockerInfo, DockerInspect, DockerPs,
            DockerVersion, PartialUserIds, lookup_user_ids, parse_find_process_output,
        },
    };
    #[cfg(not(target_os = "windows"))]
    use util::command::Command;

    #[test]
    fn docker_version_parsing() {
        let version: DockerVersion = serde_json::from_str(
            r#"
                {
                    "Client": {
                        "Version": "29.9.3",
                        "ApiVersion": "1.56",
                        "Os": "linux"
                    },
                    "Server": {
                        "Version": "29.9.3",
                        "ApiVersion": "1.56",
                        "Os": "linux"
                    }
                }
            "#,
        )
        .unwrap();
        assert_eq!(version.client_version(), Version::new(29, 9, 3));
        assert_eq!(version.server_version(), Version::new(29, 9, 3));

        let version: DockerVersion = serde_json::from_str(
            r#"
                {
                    "Client": {
                        "Version": "6.1.4",
                        "APIVersion": "6.1.4",
                        "Os": "linux"
                    }
                }
            "#,
        )
        .unwrap();
        assert_eq!(version.client_version(), Version::new(6, 1, 4));
        assert_eq!(version.server_version(), Version::new(6, 1, 4));

        let version: DockerVersion = serde_json::from_str(
            r#"
                {
                    "Client": {
                        "Version": "6.1.5",
                        "APIVersion": "6.1.5",
                        "Os": "linux"
                    },
                    "Server": {
                        "Version": "6.1.4",
                        "APIVersion": "6.1.4",
                        "Os": "linux"
                    }
                }
            "#,
        )
        .unwrap();
        assert_eq!(version.client_version(), Version::new(6, 1, 5));
        assert_eq!(version.server_version(), Version::new(6, 1, 4));

        let version: DockerVersion = serde_json::from_str(
            r#"
                {
                    "Client": {
                        "Version": "29.10.1",
                        "ApiVersion": "1.44",
                        "Os": "linux"
                    },
                    "Server": {
                        "Version": "6.1.4",
                        "ApiVersion": "1.44",
                        "Os": "linux",
                        "Components": [
                            {
                                "Name": "Podman Engine",
                                "Version": "6.1.4"
                            }
                        ]
                    }
                }
            "#,
        )
        .unwrap();
        assert_eq!(version.client_version(), Version::new(29, 10, 1));
        assert_eq!(version.server_version(), Version::new(6, 1, 4));
    }

    #[test]
    fn docker_info_parsing() {
        let info: DockerInfo = serde_json::from_str(
            r#"
                {
                    "ServerVersion": "29.9.3",
                    "OSType": "linux",
                    "SecurityOptions": ["name=seccomp,profile=builtin", "name=selinux", "name=cgroupns"]
                }
            "#,
        )
        .unwrap();
        assert_eq!(info.rootless(), false);

        let info: DockerInfo = serde_json::from_str(
            r#"
                {
                    "ServerVersion": "29.9.3",
                    "OSType": "linux",
                    "SecurityOptions": ["name=seccomp,profile=builtin", "name=rootless", "name=cgroupns"]
                }
            "#,
        )
        .unwrap();
        assert_eq!(info.rootless(), true);

        let info: DockerInfo = serde_json::from_str(
            r#"
                {
                    "host": {
                        "arch": "amd64",
                        "security": {
                            "rootless": true,
                            "seccompEnabled": true,
                            "selinuxEnabled": false
                        }
                    },
                    "version": {
                        "Version": "6.2.1"
                    }
                }
            "#,
        )
        .unwrap();
        assert_eq!(info.rootless(), true);

        let info: DockerInfo = serde_json::from_str(
            r#"
                {
                    "host": {
                        "arch": "amd64",
                        "security": {
                            "rootless": false,
                            "seccompEnabled": true,
                            "selinuxEnabled": false
                        }
                    },
                    "version": {
                        "Version": "6.2.1"
                    }
                }
            "#,
        )
        .unwrap();
        assert_eq!(info.rootless(), false);
    }

    #[test]
    fn use_buildkit_setting_overrides_buildx_detection() {
        // `Some(_)` short-circuits the `buildx version` probe, so these run
        // without invoking docker.
        let forced_off = futures::executor::block_on(Docker::new("docker", Some(false)));
        assert!(
            !forced_off.supports_compose_buildkit(),
            "use_buildkit=false must force the classic builder"
        );

        let forced_on = futures::executor::block_on(Docker::new("docker", Some(true)));
        assert!(
            forced_on.supports_compose_buildkit(),
            "use_buildkit=true must enable BuildKit"
        );

        // podman never supports the BuildKit/buildx path, regardless of the setting.
        let podman = futures::executor::block_on(Docker::new("podman", Some(true)));
        assert!(!podman.supports_compose_buildkit());
    }

    #[test]
    fn should_parse_simple_env_var() {
        let config = super::DockerInspectConfig {
            labels: super::DockerConfigLabels { metadata: None },
            image_user: None,
            env: vec!["KEY=value".to_string()],
        };

        let map = config.env_as_map().unwrap();
        assert_eq!(map.get("KEY").unwrap(), "value");
    }

    #[test]
    fn should_parse_env_var_with_equals_in_value() {
        let config = super::DockerInspectConfig {
            labels: super::DockerConfigLabels { metadata: None },
            image_user: None,
            env: vec!["COMPLEX=key=val other>=1.0".to_string()],
        };

        let map = config.env_as_map().unwrap();
        assert_eq!(map.get("COMPLEX").unwrap(), "key=val other>=1.0");
    }

    #[test]
    fn should_parse_database_url_with_equals_in_query_string() {
        let config = super::DockerInspectConfig {
            labels: super::DockerConfigLabels { metadata: None },
            image_user: None,
            env: vec![
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
                "TEST_DATABASE_URL=postgres://postgres:postgres@db:5432/mydb?sslmode=disable"
                    .to_string(),
            ],
        };

        let map = config.env_as_map().unwrap();
        assert_eq!(
            map.get("TEST_DATABASE_URL").unwrap(),
            "postgres://postgres:postgres@db:5432/mydb?sslmode=disable"
        );
    }

    #[test]
    fn should_skip_env_var_without_equals() {
        let config = super::DockerInspectConfig {
            labels: super::DockerConfigLabels { metadata: None },
            image_user: None,
            env: vec![
                "VALID_KEY=valid_value".to_string(),
                "NO_EQUALS_VAR".to_string(),
                "ANOTHER_VALID=value".to_string(),
            ],
        };

        let map = config.env_as_map().unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("VALID_KEY").unwrap(), "valid_value");
        assert_eq!(map.get("ANOTHER_VALID").unwrap(), "value");
        assert!(!map.contains_key("NO_EQUALS_VAR"));
    }

    #[test]
    fn should_parse_simple_label() {
        let json = r#"{"volumes": [], "labels": ["com.example.key=value"]}"#;
        let service: DockerComposeService = serde_json_lenient::from_str(json).unwrap();
        let labels = service.labels.unwrap();
        assert_eq!(labels.get("com.example.key").unwrap(), "value");
    }

    #[test]
    fn should_parse_label_with_equals_in_value() {
        let json = r#"{"volumes": [], "labels": ["com.example.key=value=with=equals"]}"#;
        let service: DockerComposeService = serde_json_lenient::from_str(json).unwrap();
        let labels = service.labels.unwrap();
        assert_eq!(labels.get("com.example.key").unwrap(), "value=with=equals");
    }

    #[test]
    fn should_create_docker_inspect_command() {
        let docker = Docker {
            docker_cli: "docker".to_string(),
            version: OnceCell::new(),
            info: OnceCell::new(),
            has_buildx: false,
        };
        let given_id = "given_docker_id";

        let command = docker.create_docker_inspect(given_id);

        assert_eq!(
            command.get_args().collect::<Vec<&OsStr>>(),
            vec![
                OsStr::new("inspect"),
                OsStr::new("--format={{json . }}"),
                OsStr::new(given_id)
            ]
        )
    }

    #[test]
    fn resolve_user_ids_short_circuits() {
        let docker = Docker {
            docker_cli: "false".to_string(),
            version: OnceCell::new(),
            info: OnceCell::new(),
            has_buildx: false,
        };
        for (user, expected) in [
            (
                "0:0",
                PartialUserIds {
                    uid: 0,
                    gid: Some(0),
                },
            ),
            (
                "1000:1000",
                PartialUserIds {
                    uid: 1000,
                    gid: Some(1000),
                },
            ),
            (
                "12:34",
                PartialUserIds {
                    uid: 12,
                    gid: Some(34),
                },
            ),
        ] {
            assert_eq!(
                gpui::block_on(docker.resolve_user_ids("image", user, &[]))
                    .unwrap_or_else(|err| panic!("{user}: {err:?}")),
                expected,
                "{user}"
            );
        }
        for user in [
            "user",
            "1000",
            "user:1000",
            "1000:users",
            "root",
            "root:root",
        ] {
            assert!(
                gpui::block_on(docker.resolve_user_ids("image", user, &[])).is_err(),
                "{user} should require container spawn"
            );
        }
    }

    #[test]
    fn lookup_user_ids_finds_users() {
        const EXAMPLE_PASSWD: &str = "u:x:10:20:::\nv:x:11:21:::\nw:x:12:22:::";
        assert_eq!(
            lookup_user_ids("u", EXAMPLE_PASSWD, ""),
            Some(PartialUserIds {
                uid: 10,
                gid: Some(20)
            })
        );
        assert_eq!(
            lookup_user_ids("v", EXAMPLE_PASSWD, ""),
            Some(PartialUserIds {
                uid: 11,
                gid: Some(21)
            })
        );
        assert_eq!(
            lookup_user_ids("12", EXAMPLE_PASSWD, ""),
            Some(PartialUserIds {
                uid: 12,
                gid: Some(22)
            })
        );
    }

    #[test]
    fn lookup_user_ids_finds_groups() {
        const EXAMPLE_GROUP: &str = "g:x:30:\nh:x:31:";
        assert_eq!(
            lookup_user_ids("10:g", "", EXAMPLE_GROUP),
            Some(PartialUserIds {
                uid: 10,
                gid: Some(30)
            })
        );
        assert_eq!(
            lookup_user_ids("10:h", "", EXAMPLE_GROUP),
            Some(PartialUserIds {
                uid: 10,
                gid: Some(31)
            })
        );
        assert_eq!(
            lookup_user_ids("10:99", "", EXAMPLE_GROUP),
            Some(PartialUserIds {
                uid: 10,
                gid: Some(99)
            })
        );
    }

    #[test]
    fn lookup_user_ids_falls_back_for_root() {
        assert_eq!(
            lookup_user_ids("root", "", ""),
            Some(PartialUserIds {
                uid: 0,
                gid: Some(0)
            })
        );
        assert_eq!(
            lookup_user_ids("root", "root:x:1:1", ""),
            Some(PartialUserIds {
                uid: 1,
                gid: Some(1)
            })
        );
        assert_eq!(
            lookup_user_ids("root:root", "", ""),
            Some(PartialUserIds {
                uid: 0,
                gid: Some(0)
            })
        );
        assert_eq!(
            lookup_user_ids("root:root", "", "root:x:1"),
            Some(PartialUserIds {
                uid: 0,
                gid: Some(1)
            })
        );
        assert_eq!(
            lookup_user_ids("10:root", "", ""),
            Some(PartialUserIds {
                uid: 10,
                gid: Some(0)
            })
        );
        assert_eq!(
            lookup_user_ids("root:10", "", ""),
            Some(PartialUserIds {
                uid: 0,
                gid: Some(10)
            })
        );
    }

    #[test]
    fn lookup_user_ids_fails_or_falls_back_when_not_found() {
        const EXAMPLE_PASSWD: &str = "u:x:10:20:::";
        assert_eq!(lookup_user_ids("NO", "", ""), None);
        assert_eq!(lookup_user_ids("u:NO", EXAMPLE_PASSWD, ""), None);
        assert_eq!(lookup_user_ids("10:NO", EXAMPLE_PASSWD, ""), None);
        assert_eq!(
            lookup_user_ids("88", EXAMPLE_PASSWD, ""),
            Some(PartialUserIds { uid: 88, gid: None })
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn docker_exec_returns_error_on_nonzero_exit() {
        let docker = Docker {
            docker_cli: "false".to_string(),
            version: OnceCell::new(),
            info: OnceCell::new(),
            has_buildx: false,
        };

        let result = gpui::block_on(docker.run_docker_exec(
            "container",
            "/workspace",
            "root",
            &HashMap::new(),
            Command::new("true"),
        ));

        assert!(matches!(
            result,
            Err(DevContainerError::DevContainerScriptsFailed)
        ));
    }

    #[test]
    fn should_deserialize_docker_ps_with_filters() {
        // First, deserializes empty
        let empty_output = Output {
            status: ExitStatus::default(),
            stderr: vec![],
            stdout: String::from("").into_bytes(),
        };

        let result: Option<DockerPs> = deserialize_json_output(empty_output).unwrap();

        assert!(result.is_none());

        let full_output = Output {
                status: ExitStatus::default(),
                stderr: vec![],
                stdout: String::from(r#"
    {
        "Command": "\"/bin/sh -c 'echo Co…\"",
        "CreatedAt": "2026-02-04 15:44:21 -0800 PST",
        "ID": "abdb6ab59573",
        "Image": "mcr.microsoft.com/devcontainers/base:ubuntu",
        "Labels": "desktop.docker.io/mounts/0/Source=/somepath/cli,desktop.docker.io/mounts/0/SourceKind=hostFile,desktop.docker.io/mounts/0/Target=/workspaces/cli,desktop.docker.io/ports.scheme=v2,dev.containers.features=common,dev.containers.id=base-ubuntu,dev.containers.release=v0.4.24,dev.containers.source=https://github.com/devcontainers/images,dev.containers.timestamp=Fri, 30 Jan 2026 16:52:34 GMT,dev.containers.variant=noble,devcontainer.config_file=/somepath/cli/.devcontainer/dev_container_2/devcontainer.json,devcontainer.local_folder=/somepath/cli,devcontainer.metadata=[{\"id\":\"ghcr.io/devcontainers/features/common-utils:2\"},{\"id\":\"ghcr.io/devcontainers/features/git:1\",\"customizations\":{\"vscode\":{\"settings\":{\"github.copilot.chat.codeGeneration.instructions\":[{\"text\":\"This dev container includes an up-to-date version of Git, built from source as needed, pre-installed and available on the `PATH`.\"}]}}}},{\"remoteUser\":\"vscode\"}],org.opencontainers.image.ref.name=ubuntu,org.opencontainers.image.version=24.04,version=2.1.6",
        "LocalVolumes": "0",
        "Mounts": "/host_mnt/User…",
        "Names": "objective_haslett",
        "Networks": "bridge",
        "Platform": {
        "architecture": "arm64",
        "os": "linux"
        },
        "Ports": "",
        "RunningFor": "47 hours ago",
        "Size": "0B",
        "State": "running",
        "Status": "Up 47 hours"
    }
                    "#).into_bytes(),
            };

        let result: Option<DockerPs> = deserialize_json_output(full_output).unwrap();

        assert!(result.is_some());
        let result = result.unwrap();
        assert_eq!(result.id, "abdb6ab59573".to_string());

        // Podman variant (Id, not ID)
        let full_output = Output {
                status: ExitStatus::default(),
                stderr: vec![],
                stdout: String::from(r#"
    {
        "Command": "\"/bin/sh -c 'echo Co…\"",
        "CreatedAt": "2026-02-04 15:44:21 -0800 PST",
        "Id": "abdb6ab59573",
        "Image": "mcr.microsoft.com/devcontainers/base:ubuntu",
        "Labels": "desktop.docker.io/mounts/0/Source=/somepath/cli,desktop.docker.io/mounts/0/SourceKind=hostFile,desktop.docker.io/mounts/0/Target=/workspaces/cli,desktop.docker.io/ports.scheme=v2,dev.containers.features=common,dev.containers.id=base-ubuntu,dev.containers.release=v0.4.24,dev.containers.source=https://github.com/devcontainers/images,dev.containers.timestamp=Fri, 30 Jan 2026 16:52:34 GMT,dev.containers.variant=noble,devcontainer.config_file=/somepath/cli/.devcontainer/dev_container_2/devcontainer.json,devcontainer.local_folder=/somepath/cli,devcontainer.metadata=[{\"id\":\"ghcr.io/devcontainers/features/common-utils:2\"},{\"id\":\"ghcr.io/devcontainers/features/git:1\",\"customizations\":{\"vscode\":{\"settings\":{\"github.copilot.chat.codeGeneration.instructions\":[{\"text\":\"This dev container includes an up-to-date version of Git, built from source as needed, pre-installed and available on the `PATH`.\"}]}}}},{\"remoteUser\":\"vscode\"}],org.opencontainers.image.ref.name=ubuntu,org.opencontainers.image.version=24.04,version=2.1.6",
        "LocalVolumes": "0",
        "Mounts": "/host_mnt/User…",
        "Names": "objective_haslett",
        "Networks": "bridge",
        "Platform": {
        "architecture": "arm64",
        "os": "linux"
        },
        "Ports": "",
        "RunningFor": "47 hours ago",
        "Size": "0B",
        "State": "running",
        "Status": "Up 47 hours"
    }
                    "#).into_bytes(),
            };

        let result: Option<DockerPs> = deserialize_json_output(full_output).unwrap();

        assert!(result.is_some());
        let result = result.unwrap();
        assert_eq!(result.id, "abdb6ab59573".to_string());
    }

    #[test]
    fn parse_find_process_output_none() {
        assert!(matches!(parse_find_process_output(""), Ok(None)));
        assert!(matches!(parse_find_process_output("   \n\n"), Ok(None)));
    }

    #[test]
    fn parse_find_process_output_single() {
        let raw = r#"{"ID":"abc123"}"#;
        let result = parse_find_process_output(raw).expect("single match must parse");
        assert_eq!(result.unwrap().id, "abc123");
    }

    #[test]
    fn parse_find_process_output_multiple_errors() {
        // `docker ps --format={{ json . }}` emits newline-delimited JSON when
        // multiple containers match the filters. The spec expects the
        // identifying labels to be unique per project, so this is an error.
        let raw = "{\"ID\":\"abc\"}\n{\"ID\":\"def\"}\n";
        match parse_find_process_output(raw) {
            Err(DevContainerError::MultipleMatchingContainers(ids)) => {
                assert_eq!(ids, vec!["abc".to_string(), "def".to_string()]);
            }
            other => panic!("expected MultipleMatchingContainers, got {other:?}"),
        }
    }

    #[test]
    fn should_deserialize_object_metadata_from_docker_compose_container() {
        // The devcontainer CLI writes metadata as a bare JSON object (not an array)
        // when there is only one metadata entry (e.g. docker-compose with no features).
        // See https://github.com/devcontainers/cli/issues/1054
        let given_config = r#"
    {
      "Id": "dc4e7b8ff4bf",
      "Config": {
        "Labels": {
          "devcontainer.metadata": "{\"remoteUser\":\"ubuntu\"}"
        }
      }
    }
                "#;
        let config = serde_json_lenient::from_str::<DockerInspect>(given_config).unwrap();

        assert!(config.config.labels.metadata.is_some());
        let metadata = config.config.labels.metadata.unwrap();
        assert_eq!(metadata.len(), 1);
        assert!(metadata[0].contains_key("remoteUser"));
        assert_eq!(metadata[0]["remoteUser"], "ubuntu");
    }

    #[test]
    fn should_deserialize_docker_compose_config() {
        let given_config = r#"
    {
        "name": "devcontainer",
        "networks": {
        "default": {
            "name": "devcontainer_default",
            "ipam": {}
        }
        },
        "services": {
            "app": {
                "command": [
                "sleep",
                "infinity"
                ],
                "depends_on": {
                "db": {
                    "condition": "service_started",
                    "restart": true,
                    "required": true
                }
                },
                "entrypoint": null,
                "environment": {
                "POSTGRES_DB": "postgres",
                "POSTGRES_HOSTNAME": "localhost",
                "POSTGRES_PASSWORD": "postgres",
                "POSTGRES_PORT": "5432",
                "POSTGRES_USER": "postgres"
                },
                "ports": [
                    {
                        "target": "5443",
                        "published": "5442"
                    },
                    {
                        "name": "custom port",
                        "protocol": "udp",
                        "host_ip": "127.0.0.1",
                        "app_protocol": "http",
                        "mode": "host",
                        "target": "8081",
                        "published": "8083"

                    }
                ],
                "image": "mcr.microsoft.com/devcontainers/rust:2-1-bookworm",
                "network_mode": "service:db",
                "volumes": [
                {
                    "type": "bind",
                    "source": "/path/to",
                    "target": "/workspaces",
                    "bind": {
                    "create_host_path": true
                    }
                }
                ]
            },
            "db": {
                "command": null,
                "entrypoint": null,
                "environment": {
                "POSTGRES_DB": "postgres",
                "POSTGRES_HOSTNAME": "localhost",
                "POSTGRES_PASSWORD": "postgres",
                "POSTGRES_PORT": "5432",
                "POSTGRES_USER": "postgres"
                },
                "image": "postgres:14.1",
                "networks": {
                "default": null
                },
                "restart": "unless-stopped",
                "volumes": [
                {
                    "type": "volume",
                    "source": "postgres-data",
                    "target": "/var/lib/postgresql/data",
                    "volume": {}
                }
                ]
            }
        },
        "volumes": {
        "postgres-data": {
            "name": "devcontainer_postgres-data"
        }
        }
    }
                "#;

        let docker_compose_config: DockerComposeConfig =
            serde_json_lenient::from_str(given_config).unwrap();

        let expected_config = DockerComposeConfig {
            name: Some("devcontainer".to_string()),
            services: HashMap::from([
                (
                    "app".to_string(),
                    DockerComposeService {
                        command: vec!["sleep".to_string(), "infinity".to_string()],
                        image: Some(
                            "mcr.microsoft.com/devcontainers/rust:2-1-bookworm".to_string(),
                        ),
                        volumes: vec![MountDefinition {
                            mount_type: Some("bind".to_string()),
                            source: Some("/path/to".to_string()),
                            target: "/workspaces".to_string(),
                            ..Default::default()
                        }],
                        network_mode: Some("service:db".to_string()),

                        ports: vec![
                            DockerComposeServicePort {
                                target: "5443".to_string(),
                                published: "5442".to_string(),
                                ..Default::default()
                            },
                            DockerComposeServicePort {
                                target: "8081".to_string(),
                                published: "8083".to_string(),
                                mode: Some("host".to_string()),
                                protocol: Some("udp".to_string()),
                                host_ip: Some("127.0.0.1".to_string()),
                                app_protocol: Some("http".to_string()),
                                name: Some("custom port".to_string()),
                            },
                        ],
                        environment: Some(HashMap::from([
                            ("POSTGRES_DB".to_string(), "postgres".to_string()),
                            ("POSTGRES_HOSTNAME".to_string(), "localhost".to_string()),
                            ("POSTGRES_PASSWORD".to_string(), "postgres".to_string()),
                            ("POSTGRES_PORT".to_string(), "5432".to_string()),
                            ("POSTGRES_USER".to_string(), "postgres".to_string()),
                        ])),
                        ..Default::default()
                    },
                ),
                (
                    "db".to_string(),
                    DockerComposeService {
                        image: Some("postgres:14.1".to_string()),
                        volumes: vec![MountDefinition {
                            mount_type: Some("volume".to_string()),
                            source: Some("postgres-data".to_string()),
                            target: "/var/lib/postgresql/data".to_string(),
                            ..Default::default()
                        }],
                        environment: Some(HashMap::from([
                            ("POSTGRES_DB".to_string(), "postgres".to_string()),
                            ("POSTGRES_HOSTNAME".to_string(), "localhost".to_string()),
                            ("POSTGRES_PASSWORD".to_string(), "postgres".to_string()),
                            ("POSTGRES_PORT".to_string(), "5432".to_string()),
                            ("POSTGRES_USER".to_string(), "postgres".to_string()),
                        ])),
                        ..Default::default()
                    },
                ),
            ]),
            volumes: HashMap::from([(
                "postgres-data".to_string(),
                DockerComposeVolume {
                    name: Some("devcontainer_postgres-data".to_string()),
                },
            )]),
        };

        assert_eq!(docker_compose_config, expected_config);
    }

    #[test]
    fn should_deserialize_compose_labels_as_map() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "app": {
                    "image": "node:22-alpine",
                    "volumes": [],
                    "labels": {
                        "com.example.test": "value",
                        "another.label": "another-value"
                    }
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        let service = config.services.get("app").unwrap();
        let labels = service.labels.clone().unwrap();
        assert_eq!(
            labels,
            HashMap::from([
                ("another.label".to_string(), "another-value".to_string()),
                ("com.example.test".to_string(), "value".to_string())
            ])
        );
    }

    #[test]
    fn should_deserialize_compose_labels_as_array() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "app": {
                    "image": "node:22-alpine",
                    "volumes": [],
                    "labels": ["com.example.test=value"]
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        let service = config.services.get("app").unwrap();
        assert_eq!(
            service.labels,
            Some(HashMap::from([(
                "com.example.test".to_string(),
                "value".to_string()
            )]))
        );
    }

    #[test]
    fn should_deserialize_compose_environment_key_only_entries() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "array": {
                    "image": "node:22-alpine",
                    "environment": ["USER_INPUT", "DEFINED=value"]
                },
                "map": {
                    "image": "node:22-alpine",
                    "environment": {
                        "USER_INPUT": null,
                        "DEFINED": "value"
                    }
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        assert_eq!(
            config.services.get("array").unwrap().environment,
            Some(HashMap::from([
                ("DEFINED".to_string(), "value".to_string()),
                ("USER_INPUT".to_string(), "".to_string()),
            ]))
        );
        assert_eq!(
            config.services.get("map").unwrap().environment,
            Some(HashMap::from([(
                "DEFINED".to_string(),
                "value".to_string()
            )]))
        );
    }

    #[test]
    fn should_deserialize_compose_without_volumes() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "app": {
                    "image": "node:22-alpine",
                    "volumes": []
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        assert!(config.volumes.is_empty());
    }

    #[test]
    fn should_deserialize_compose_with_missing_volumes_field() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "sidecar": {
                    "image": "ubuntu:24.04"
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        let service = config.services.get("sidecar").unwrap();
        assert!(service.volumes.is_empty());
    }

    #[test]
    fn should_deserialize_compose_volume_without_source() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "app": {
                    "image": "ubuntu:24.04",
                    "volumes": [
                        {
                            "type": "tmpfs",
                            "target": "/tmp"
                        }
                    ]
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        let service = config.services.get("app").unwrap();
        assert_eq!(service.volumes.len(), 1);
        assert_eq!(service.volumes[0].source, None);
        assert_eq!(service.volumes[0].target, "/tmp");
        assert_eq!(service.volumes[0].mount_type, Some("tmpfs".to_string()));
    }

    #[test]
    fn should_deserialize_compose_inline_volume_strings() {
        let given_yaml = indoc::indoc! {r#"
            name: devcontainer
            services:
              app:
                image: node:18
                volumes:
                  - postgres-data:/var/lib/postgresql/data
                  - /host/path:/container/path
                  - /anonymous/volume
                  - type: bind
                    source: /explicit
                    target: /mnt/explicit
            volumes:
              postgres-data:
                name: devcontainer_postgres-data
        "#};

        let config: DockerComposeConfig = serde_yaml::from_str(given_yaml).unwrap();
        let service = config.services.get("app").unwrap();
        assert_eq!(service.volumes.len(), 4);

        assert_eq!(service.volumes[0].source, Some("postgres-data".to_string()));
        assert_eq!(service.volumes[0].target, "/var/lib/postgresql/data");
        assert_eq!(service.volumes[0].mount_type, None);

        assert_eq!(service.volumes[1].source, Some("/host/path".to_string()));
        assert_eq!(service.volumes[1].target, "/container/path");

        assert_eq!(service.volumes[2].source, None);
        assert_eq!(service.volumes[2].target, "/anonymous/volume");

        assert_eq!(service.volumes[3].source, Some("/explicit".to_string()));
        assert_eq!(service.volumes[3].target, "/mnt/explicit");
        assert_eq!(service.volumes[3].mount_type, Some("bind".to_string()));
    }

    #[test]
    fn should_deserialize_compose_top_level_volumes_with_null_value() {
        let given_yaml = indoc::indoc! {r#"
            name: devcontainer
            services:
              app:
                image: node:18
            volumes:
              postgres-data:
              named-vol:
                name: custom-name
        "#};

        let config: DockerComposeConfig = serde_yaml::from_str(given_yaml).unwrap();
        assert_eq!(config.volumes.len(), 2);

        let bare = config
            .volumes
            .get("postgres-data")
            .expect("bare volume should exist");
        assert_eq!(bare.name, None);

        let named = config
            .volumes
            .get("named-vol")
            .expect("named volume should exist");
        assert_eq!(named.name, Some("custom-name".to_string()));
    }

    #[test]
    fn should_deserialize_inspect_without_labels() {
        let given_config = r#"
        {
            "Id": "sha256:abc123",
            "Config": {
                "Env": ["PATH=/usr/bin"],
                "Cmd": ["node"],
                "WorkingDir": "/"
            }
        }
        "#;

        let inspect: DockerInspect = serde_json_lenient::from_str(given_config).unwrap();
        assert!(inspect.config.labels.metadata.is_none());
        assert!(inspect.config.image_user.is_none());
    }

    #[test]
    fn should_deserialize_inspect_with_null_labels() {
        let given_config = r#"
        {
            "Id": "sha256:abc123",
            "Config": {
                "Labels": null,
                "Env": ["PATH=/usr/bin"]
            }
        }
        "#;

        let inspect: DockerInspect = serde_json_lenient::from_str(given_config).unwrap();
        assert!(inspect.config.labels.metadata.is_none());
    }

    #[test]
    fn should_deserialize_inspect_with_labels_but_no_metadata() {
        let given_config = r#"
        {
            "Id": "sha256:abc123",
            "Config": {
                "Labels": {
                    "com.example.test": "value"
                },
                "Env": ["PATH=/usr/bin"]
            }
        }
        "#;

        let inspect: DockerInspect = serde_json_lenient::from_str(given_config).unwrap();
        assert!(inspect.config.labels.metadata.is_none());
    }
}
