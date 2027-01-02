use crate::{
    RemoteArch, RemoteClientDelegate, RemoteOs, RemotePlatform,
    command::{RemoteCommand, home_staged_launcher_command, home_stdio_launcher_command},
    remote_client::{CommandTemplate, Interactive, RemoteConnection, RemoteConnectionOptions},
    transport::{HOME_DIR_ARGS, HOME_DIR_PROGRAM, parse_home_dir, parse_platform, parse_shell},
};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use collections::HashMap;
use futures::{
    StreamExt as _, TryStreamExt as _,
    channel::mpsc::{Sender, UnboundedReceiver, UnboundedSender},
};
use gpui::{App, AppContext as _, AsyncApp, Task};
use release_channel::{AppVersion, ReleaseChannel};
use rpc::proto::Envelope;
use semver::Version;
use smol::{
    fs,
    io::{self, AsyncWriteExt as _},
};
use std::{
    ffi::OsStr,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use util::{
    command::Stdio,
    paths::{PathStyle, RemotePathBuf},
    rel_path::RelPath,
    shell::{Shell, ShellKind},
    shell_builder::ShellBuilder,
};

#[derive(
    Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct WslConnectionOptions {
    pub distro_name: String,
    pub user: Option<String>,
}

impl From<settings_content::WslConnection> for WslConnectionOptions {
    fn from(val: settings_content::WslConnection) -> Self {
        WslConnectionOptions {
            distro_name: val.distro_name,
            user: val.user,
        }
    }
}

#[derive(Debug)]
pub(crate) struct WslRemoteConnection {
    remote_binary_path: Option<Arc<RelPath>>,
    platform: RemotePlatform,
    os_version: Option<String>,
    shell: String,
    shell_kind: ShellKind,
    default_system_shell: String,
    has_wsl_interop: bool,
    home_dir: Option<String>,
    connection_options: WslConnectionOptions,
}

impl WslRemoteConnection {
    pub(crate) async fn new(
        connection_options: WslConnectionOptions,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        log::info!(
            "Connecting to WSL distro {} with user {:?}",
            connection_options.distro_name,
            connection_options.user
        );
        let (release_channel, version) =
            cx.update(|cx| (ReleaseChannel::global(cx), AppVersion::global(cx)));

        let mut this = Self {
            connection_options,
            remote_binary_path: None,
            platform: RemotePlatform {
                os: RemoteOs::Linux,
                arch: RemoteArch::X86_64,
            },
            os_version: None,
            shell: String::new(),
            shell_kind: ShellKind::Posix,
            default_system_shell: String::from("/bin/sh"),
            has_wsl_interop: false,
            home_dir: None,
        };
        delegate.set_status(Some("Detecting WSL environment"), cx);
        this.shell = this
            .detect_shell()
            .await
            .context("failed detecting shell")?;
        log::info!("Remote shell discovered: {}", this.shell);
        this.shell_kind = ShellKind::new(&this.shell, false);
        this.has_wsl_interop = this.detect_has_wsl_interop().await.unwrap_or_default();
        log::info!(
            "Remote has wsl interop {}",
            if this.has_wsl_interop {
                "enabled"
            } else {
                "disabled"
            }
        );
        this.platform = this
            .detect_platform()
            .await
            .context("failed detecting platform")?;
        log::info!("Remote platform discovered: {:?}", this.platform);
        this.os_version = this.detect_os_version().await;
        log::info!("Remote OS version discovered: {:?}", this.os_version);
        this.home_dir = this.detect_home_dir().await;
        log::info!("Remote home directory discovered: {:?}", this.home_dir);
        this.remote_binary_path = Some(
            this.ensure_server_binary(&delegate, release_channel, version, cx)
                .await
                .context("failed ensuring server binary")?,
        );
        log::debug!("Detected WSL environment: {this:#?}");

        Ok(this)
    }

    async fn detect_platform(&self) -> Result<RemotePlatform> {
        let program = self.shell_kind.prepend_command_prefix("uname");
        let output = self.run_wsl_command_with_output(&program, &["-sm"]).await?;
        parse_platform(&output)
    }

    /// Best-effort detection of the remote OS version for telemetry. Failures
    /// result in `None` rather than failing the connection.
    async fn detect_os_version(&self) -> Option<String> {
        let (program, args) = super::os_version_command(self.platform.os);
        let program = self.shell_kind.prepend_command_prefix(program);
        match self.run_wsl_command_with_output(&program, args).await {
            Ok(output) => super::parse_os_version(self.platform.os, &output),
            Err(error) => {
                log::warn!("Failed to determine remote OS version: {error:#}");
                None
            }
        }
    }

    async fn detect_home_dir(&self) -> Option<String> {
        let program = self.shell_kind.prepend_command_prefix(HOME_DIR_PROGRAM);
        match self
            .run_wsl_command_with_output(&program, &HOME_DIR_ARGS)
            .await
        {
            Ok(output) => {
                let home_dir = parse_home_dir(&output);
                if home_dir.is_none() {
                    log::warn!("Failed to parse remote home directory from {output:?}");
                }
                home_dir
            }
            Err(error) => {
                log::warn!("Failed to determine remote home directory: {error:#}");
                None
            }
        }
    }

    async fn detect_shell(&self) -> Result<String> {
        const DEFAULT_SHELL: &str = "sh";
        match self
            .run_wsl_command_with_output("sh", &["-c", "echo $SHELL"])
            .await
        {
            Ok(output) => Ok(parse_shell(&output, DEFAULT_SHELL)),
            Err(e) => {
                log::error!("Failed to detect remote shell: {e}");
                Ok(DEFAULT_SHELL.to_owned())
            }
        }
    }

    async fn detect_has_wsl_interop(&self) -> Result<bool> {
        let interop = match self
            .run_wsl_command_with_output("cat", &["/proc/sys/fs/binfmt_misc/WSLInterop"])
            .await
        {
            Ok(interop) => interop,
            Err(err) => self
                .run_wsl_command_with_output("cat", &["/proc/sys/fs/binfmt_misc/WSLInterop-late"])
                .await
                .inspect_err(|err2| log::error!("Failed to detect wsl interop: {err}; {err2}"))?,
        };
        Ok(interop.contains("enabled"))
    }

    async fn windows_path_to_wsl_path(&self, source: &Path) -> Result<String> {
        windows_path_to_wsl_path_impl(&self.connection_options, source).await
    }

    async fn run_wsl_command_with_output(&self, program: &str, args: &[&str]) -> Result<String> {
        run_wsl_command_with_output_impl(&self.connection_options, program, args).await
    }

    async fn run_wsl_command(&self, program: &str, args: &[&str]) -> Result<()> {
        run_wsl_command_impl(wsl_command_impl(
            &self.connection_options,
            program,
            args,
            false,
        ))
        .await
        .map(|_| ())
    }

    async fn ensure_server_binary(
        &self,
        delegate: &Arc<dyn RemoteClientDelegate>,
        release_channel: ReleaseChannel,
        version: Version,
        cx: &mut AsyncApp,
    ) -> Result<Arc<RelPath>> {
        let version_str = match release_channel {
            ReleaseChannel::Dev => "build".to_string(),
            _ => version.to_string(),
        };

        let binary_name = format!(
            "zed-remote-server-{}-{}",
            release_channel.dev_name(),
            version_str
        );

        let dst_path =
            paths::remote_server_dir_relative().join(RelPath::from_unix_str(&binary_name).unwrap());

        if let Some(parent) = dst_path.parent() {
            let parent = parent.display(PathStyle::Unix);
            let mkdir = self.shell_kind.prepend_command_prefix("mkdir");
            self.run_wsl_command(&mkdir, &["-p", &parent])
                .await
                .map_err(|e| e.context("Failed to create directory"))?;
        }

        let binary_exists_on_server = self
            .run_wsl_command(&dst_path.display(PathStyle::Unix), &["version"])
            .await
            .is_ok();

        #[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
        if let Some(remote_server_path) = super::build_remote_server_from_source(
            &self.platform,
            delegate.as_ref(),
            binary_exists_on_server,
            cx,
        )
        .await?
        {
            let tmp_path = paths::remote_server_dir_relative().join(
                &RelPath::from_unix_str(&format!(
                    "download-{}-{}",
                    std::process::id(),
                    remote_server_path.file_name().unwrap().to_string_lossy()
                ))
                .unwrap(),
            );
            self.upload_file(&remote_server_path, &tmp_path, delegate, cx)
                .await?;
            self.extract_and_install(&tmp_path, &dst_path, delegate, cx)
                .await?;
            return Ok(dst_path.into());
        }

        if binary_exists_on_server {
            return Ok(dst_path.into());
        }

        let wanted_version = match release_channel {
            ReleaseChannel::Nightly | ReleaseChannel::Dev => None,
            _ => Some(cx.update(|cx| AppVersion::global(cx))),
        };

        let src_path = delegate
            .download_server_binary_locally(self.platform, release_channel, wanted_version, cx)
            .await?;

        let tmp_path = format!(
            "{}.{}.gz",
            dst_path.display(PathStyle::Unix),
            std::process::id()
        );
        let tmp_path = RelPath::from_unix_str(&tmp_path).unwrap();

        self.upload_file(&src_path, &tmp_path, delegate, cx).await?;
        self.extract_and_install(&tmp_path, &dst_path, delegate, cx)
            .await?;

        Ok(dst_path.into())
    }

    async fn upload_file(
        &self,
        src_path: &Path,
        dst_path: &RelPath,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        delegate.set_status(Some("Uploading remote server"), cx);

        if let Some(parent) = dst_path.parent() {
            let parent = parent.display(PathStyle::Unix);
            let mkdir = self.shell_kind.prepend_command_prefix("mkdir");
            self.run_wsl_command(&mkdir, &["-p", &parent])
                .await
                .context("Failed to create directory when uploading file")?;
        }

        let t0 = Instant::now();
        let src_stat = fs::metadata(&src_path)
            .await
            .with_context(|| format!("source path does not exist: {}", src_path.display()))?;
        let size = src_stat.len();
        log::info!(
            "uploading remote server to WSL {:?} ({}kb)",
            dst_path,
            size / 1024
        );

        match self.copy_via_wslpath_and_cp(src_path, dst_path).await {
            Ok(()) => {}
            Err(cp_err) => {
                log::warn!(
                    "failed to upload remote server via /mnt, falling back to wsl.exe stdin: {cp_err:#}"
                );
                delegate.set_status(Some("Streaming remote server into WSL"), cx);
                Self::stream_file_into_wsl(
                    &self.connection_options,
                    src_path,
                    &dst_path.display(PathStyle::Unix),
                )
                .await
                .with_context(|| {
                    format!("failed to stream file into WSL after /mnt copy failed: {cp_err:#}")
                })?;
            }
        }

        log::info!("uploaded remote server in {:?}", t0.elapsed());
        Ok(())
    }

    async fn copy_via_wslpath_and_cp(&self, src_path: &Path, dst_path: &RelPath) -> Result<()> {
        let src_path_in_wsl = self.windows_path_to_wsl_path(src_path).await?;
        let cp = self.shell_kind.prepend_command_prefix("cp");
        self.run_wsl_command(
            &cp,
            &["-f", &src_path_in_wsl, &dst_path.display(PathStyle::Unix)],
        )
        .await
        .map_err(|e| {
            anyhow!(
                "Failed to copy file {}({}) to WSL {:?}: {}",
                src_path.display(),
                src_path_in_wsl,
                dst_path,
                e
            )
        })
    }

    async fn copy_directory_via_wslpath_and_cp(options: &WslConnectionOptions, src_path: &Path, dst_path: &str) -> Result<()> {
        let wsl_src = windows_path_to_wsl_path_impl(options, src_path).await?;
        let mut command = wsl_command_impl(options, "cp", &["-r", &wsl_src, dst_path], true);
        command.kill_on_drop(true);
        run_wsl_command_impl(command).await.map_err(|e| {
            anyhow!(
                "failed to upload directory {} -> {}: {}",
                src_path.display(),
                dst_path,
                e
            )
        })?;
        Ok(())
    }

    async fn stream_file_into_wsl(options: &WslConnectionOptions, src_path: &Path, dst_path: &str) -> Result<()> {
        let mut file = fs::File::open(src_path).await.with_context(|| {
            format!(
                "failed to open {} for streaming into WSL",
                src_path.display()
            )
        })?;

        let mut command = wsl_command_impl(
            options,
            "sh",
            &["-c", r#"mkdir -p "${1%/*}" && cat > "$1""#, "zed-upload", dst_path],
            true,
        );
        command.kill_on_drop(true);

        let mut child = command
            .spawn()
            .context("failed to spawn wsl.exe for stdin upload")?;
        let mut stdin = child
            .stdin
            .take()
            .context("wsl.exe child did not expose stdin")?;

        let copy_result = io::copy(&mut file, &mut stdin).await;
        let flush_result = stdin.flush().await;
        drop(stdin);

        let output = child
            .output()
            .await
            .context("failed to await wsl.exe stdin-upload child")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "wsl.exe stdin upload failed (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            );
        }

        copy_result.with_context(|| {
            format!("failed to write {} into wsl.exe stdin", src_path.display())
        })?;
        flush_result.context("failed to flush wsl.exe stdin")?;

        Ok(())
    }

    async fn stream_directory_into_wsl(options: &WslConnectionOptions, src_path: PathBuf, dst_path: String) -> Result<()> {
        const MAX_CONCURRENT_UPLOADS: usize = 4;
        let files = list_files_to_upload(src_path, dst_path).await?;
        futures::stream::iter(files.into_iter().map(anyhow::Ok))
            .try_for_each_concurrent(
                MAX_CONCURRENT_UPLOADS,
                |(local_path, remote_path)| async move {
                    Self::stream_file_into_wsl(options, &local_path, &remote_path).await
                },
            )
            .await
    }

    async fn extract_and_install(
        &self,
        tmp_path: &RelPath,
        dst_path: &RelPath,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        delegate.set_status(Some("Extracting remote server"), cx);

        let tmp_path_str = tmp_path.display(PathStyle::Unix);
        let dst_path_str = dst_path.display(PathStyle::Unix);

        // Build extraction script with proper error handling
        let script = if tmp_path_str.ends_with(".gz") {
            let uncompressed = tmp_path_str.trim_end_matches(".gz");
            format!(
                "set -e; gunzip -f '{}' && chmod 755 '{}' && mv -f '{}' '{}'",
                tmp_path_str, uncompressed, uncompressed, dst_path_str
            )
        } else {
            format!(
                "set -e; chmod 755 '{}' && mv -f '{}' '{}'",
                tmp_path_str, tmp_path_str, dst_path_str
            )
        };

        self.run_wsl_command("sh", &["-c", &script])
            .await
            .map_err(|e| e.context("Failed to extract server binary"))?;
        Ok(())
    }

    fn launcher_command(&self, exec: String, startup_dir: String) -> CommandTemplate {
        let (shell, shell_args) =
            ShellBuilder::new(&Shell::Program(self.shell.clone()), false).build(Some(exec), &[]);
        let mut args = vec![
            String::from("--distribution"),
            self.connection_options.distro_name.clone(),
        ];
        if let Some(user) = &self.connection_options.user {
            args.push(String::from("--user"));
            args.push(user.clone());
        }
        args.extend([String::from("--cd"), startup_dir, String::from("--"), shell]);
        args.extend(shell_args);
        CommandTemplate {
            program: String::from("wsl.exe"),
            args,
            env: HashMap::default(),
        }
    }
}

#[async_trait(?Send)]
impl RemoteConnection for WslRemoteConnection {
    fn start_proxy(
        &self,
        unique_identifier: String,
        reconnect: bool,
        incoming_tx: UnboundedSender<Envelope>,
        outgoing_rx: UnboundedReceiver<Envelope>,
        connection_activity_tx: Sender<()>,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Task<Result<i32>> {
        delegate.set_status(Some("Starting proxy"), cx);

        let Some(remote_binary_path) = &self.remote_binary_path else {
            return Task::ready(Err(anyhow!("Remote binary path not set")));
        };

        let mut proxy_args = vec![];
        for env_var in ["RUST_LOG", "RUST_BACKTRACE", "ZED_GENERATE_MINIDUMPS"] {
            if let Some(value) = std::env::var(env_var).ok() {
                // We don't quote the value here as it seems excessive and may result in invalid envs for the
                // proxy server. For example, `RUST_LOG='debug'` will result in a warning "invalid logging spec 'debug'', ignoring it"
                // in the proxy server. Therefore, we pass the env vars as is.
                proxy_args.push(format!("{}={}", env_var, value));
            }
        }

        proxy_args.push(remote_binary_path.display(PathStyle::Unix).into_owned());
        proxy_args.push("proxy".to_owned());
        proxy_args.push("--identifier".to_owned());
        proxy_args.push(unique_identifier);

        if reconnect {
            proxy_args.push("--reconnect".to_owned());
        }

        let proxy_process =
            match wsl_command_impl(&self.connection_options, "env", &proxy_args, true)
                .kill_on_drop(true)
                .spawn()
            {
                Ok(process) => process,
                Err(error) => {
                    return Task::ready(Err(
                        anyhow::Error::new(error).context("failed to spawn remote server")
                    ));
                }
            };

        super::handle_rpc_messages_over_child_process_stdio(
            proxy_process,
            incoming_tx,
            outgoing_rx,
            connection_activity_tx,
            cx,
        )
    }

    fn upload_directory(
        &self,
        src_path: PathBuf,
        dest_path: RemotePathBuf,
        cx: &App,
    ) -> Task<Result<()>> {
        cx.background_spawn({
            let options = self.connection_options.clone();
            async move {
                let dest_path = dest_path.to_string();
                if let Err(cp_err) = Self::copy_directory_via_wslpath_and_cp(&options, &src_path, &dest_path).await
                {
                    log::warn!(
                        "failed to upload directory via /mnt, falling back to wsl.exe stdin: {cp_err:#}"
                    );
                    Self::stream_directory_into_wsl(&options, src_path, dest_path)
                        .await
                        .with_context(|| {
                            format!("failed to stream directory into WSL after /mnt copy failed: {cp_err:#}")
                        })?;
                }
                Ok(())
            }
        })
    }

    async fn kill(&self) -> Result<()> {
        Ok(())
    }

    fn has_been_killed(&self) -> bool {
        false
    }

    fn shares_network_interface(&self) -> bool {
        true
    }

    fn build_command(
        &self,
        program: Option<String>,
        args: &[String],
        env: &HashMap<String, String>,
        working_dir: Option<String>,
        port_forward: Option<(u16, String, u16)>,
        _interactive: Interactive,
    ) -> Result<CommandTemplate> {
        if port_forward.is_some() {
            bail!("WSL shares the network interface with the host system");
        }

        let shell_kind = self.shell_kind;
        let working_dir = working_dir
            .map(|working_dir| RemotePathBuf::new(working_dir, PathStyle::Unix).to_string())
            .unwrap_or("~".to_string());

        let mut exec = String::from("exec env ");

        for (key, value) in env.iter() {
            let assignment = format!("{key}={value}");
            let assignment = shell_kind.try_quote(&assignment).context("shell quoting")?;
            write!(exec, "{assignment} ")?;
        }

        if let Some(program) = program {
            write!(
                exec,
                "{}",
                shell_kind
                    .try_quote_prefix_aware(&program)
                    .context("shell quoting")?
            )?;
            for arg in args {
                let arg = shell_kind.try_quote(&arg).context("shell quoting")?;
                write!(exec, " {arg}")?;
            }
        } else {
            write!(&mut exec, "{} -l", self.shell)?;
        }
        let (command, args) =
            ShellBuilder::new(&Shell::Program(self.shell.clone()), false).build(Some(exec), &[]);

        let mut wsl_args = if let Some(user) = &self.connection_options.user {
            vec![
                "--distribution".to_string(),
                self.connection_options.distro_name.clone(),
                "--user".to_string(),
                user.clone(),
                "--cd".to_string(),
                working_dir,
                "--".to_string(),
                command,
            ]
        } else {
            vec![
                "--distribution".to_string(),
                self.connection_options.distro_name.clone(),
                "--cd".to_string(),
                working_dir,
                "--".to_string(),
                command,
            ]
        };
        wsl_args.extend(args);

        Ok(CommandTemplate {
            program: "wsl.exe".to_string(),
            args: wsl_args,
            env: HashMap::default(),
        })
    }

    fn build_stdio_command(
        &self,
        mut command: RemoteCommand,
    ) -> Result<(CommandTemplate, Vec<u8>)> {
        let remote_binary_path = self
            .remote_binary_path
            .as_ref()
            .context("Remote binary path not set")?;
        command.retain_valid_env();
        let startup_dir = startup_dir(command.working_dir.take());
        let exec = home_stdio_launcher_command(
            self.shell_kind,
            self.home_dir.as_deref(),
            &remote_binary_path.display(PathStyle::Unix),
        )?;
        Ok((self.launcher_command(exec, startup_dir), command.encode()?))
    }

    fn build_staged_command(
        &self,
        working_dir: Option<String>,
        socket_path: &str,
        token: &str,
        _interactive: Interactive,
    ) -> Result<CommandTemplate> {
        let remote_binary_path = self
            .remote_binary_path
            .as_ref()
            .context("Remote binary path not set")?;
        let exec = home_staged_launcher_command(
            self.shell_kind,
            self.home_dir.as_deref(),
            &remote_binary_path.display(PathStyle::Unix),
            socket_path,
            token,
        )?;
        Ok(self.launcher_command(exec, startup_dir(working_dir)))
    }

    fn build_forward_ports_command(
        &self,
        _: Vec<(u16, String, u16)>,
    ) -> anyhow::Result<CommandTemplate> {
        Err(anyhow!("WSL shares a network interface with the host"))
    }

    fn connection_options(&self) -> RemoteConnectionOptions {
        RemoteConnectionOptions::Wsl(self.connection_options.clone())
    }

    fn path_style(&self) -> PathStyle {
        PathStyle::Unix
    }

    fn remote_platform(&self) -> RemotePlatform {
        self.platform
    }

    fn remote_os_version(&self) -> Option<String> {
        self.os_version.clone()
    }

    fn shell(&self) -> String {
        self.shell.clone()
    }

    fn default_system_shell(&self) -> String {
        self.default_system_shell.clone()
    }

    fn has_wsl_interop(&self) -> bool {
        self.has_wsl_interop
    }
}

/// `wslpath` is a executable available in WSL, it's a linux binary.
/// So it doesn't support Windows style paths.
async fn sanitize_path(path: &Path) -> Result<String> {
    let path = smol::fs::canonicalize(path)
        .await
        .with_context(|| format!("Failed to canonicalize path {}", path.display()))?;
    let path_str = path.to_string_lossy();

    let sanitized = path_str.trim_prefix(r"\\?\");
    Ok(sanitized.replace('\\', "/"))
}

fn run_wsl_command_with_output_impl(
    options: &WslConnectionOptions,
    program: &str,
    args: &[&str],
) -> impl Future<Output = Result<String>> + use<> {
    let exec_command = wsl_command_impl(options, program, args, true);
    let command = wsl_command_impl(options, program, args, false);
    async move {
        match run_wsl_command_impl(exec_command).await {
            Ok(res) => Ok(res),
            Err(exec_err) => match run_wsl_command_impl(command).await {
                Ok(res) => Ok(res),
                Err(e) => Err(e.context(exec_err)),
            },
        }
    }
}

impl WslConnectionOptions {
    pub fn abs_windows_path_to_wsl_path(
        &self,
        source: &Path,
    ) -> impl Future<Output = Result<String>> + use<> {
        let path_str = source.to_string_lossy();

        let source = path_str.trim_prefix(r"\\?\");
        let source = source.replace('\\', "/");
        run_wsl_command_with_output_impl(self, "wslpath", &["-u", &source])
    }
}

async fn windows_path_to_wsl_path_impl(
    options: &WslConnectionOptions,
    source: &Path,
) -> Result<String> {
    let source = sanitize_path(source).await?;
    run_wsl_command_with_output_impl(options, "wslpath", &["-u", &source]).await
}

async fn list_files_to_upload(src_path: PathBuf, dst_path: String) -> Result<Vec<(PathBuf, String)>> {
    let mut files = Vec::new();
    let mut pending = vec![(src_path, dst_path)];
    while let Some((local_directory, remote_directory)) = pending.pop() {
        let mut entries = fs::read_dir(&local_directory)
            .await
            .with_context(|| format!("failed to read {}", local_directory.display()))?;
        while let Some(entry) = entries.next().await {
            let entry = entry?;
            let remote_path = format!("{remote_directory}/{}", entry.file_name().to_string_lossy());
            if entry.file_type().await?.is_dir() {
                pending.push((entry.path(), remote_path));
            } else {
                files.push((entry.path(), remote_path));
            }
        }
    }
    Ok(files)
}

/// Converts a WSL/POSIX path to a Windows path using `wslpath -w`.
///
/// For example, `/home/user/project` becomes `\\wsl.localhost\Ubuntu\home\user\project`
#[cfg(target_os = "windows")]
pub fn wsl_path_to_windows_path(
    options: &WslConnectionOptions,
    wsl_path: &Path,
) -> impl Future<Output = Result<PathBuf>> + use<> {
    let wsl_path_str = wsl_path.to_string_lossy().to_string();
    let command = wsl_command_impl(options, "wslpath", &["-w", &wsl_path_str], true);
    async move {
        let windows_path = run_wsl_command_impl(command).await?;
        Ok(PathBuf::from(windows_path))
    }
}

fn run_wsl_command_impl(
    mut command: util::command::Command,
) -> impl Future<Output = Result<String>> {
    async move {
        let output = command
            .output()
            .await
            .with_context(|| format!("Failed to run command '{:?}'", command))?;

        if !output.status.success() {
            return Err(anyhow!(
                "Command '{:?}' failed: {}",
                command,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }
}

/// Creates a new `wsl.exe` command that runs the given program with the given arguments.
///
/// If `exec` is true, the command will be executed in the WSL environment without spawning a new shell.
fn wsl_command_impl(
    options: &WslConnectionOptions,
    program: &str,
    args: &[impl AsRef<OsStr>],
    exec: bool,
) -> util::command::Command {
    let mut command = util::command::new_command("wsl.exe");

    if let Some(user) = &options.user {
        command.arg("--user").arg(user);
    }

    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("--distribution")
        .arg(&options.distro_name)
        .arg("--cd")
        .arg("~");

    if exec {
        command.arg("--exec");
    }

    command.arg(program).args(args);

    log::debug!("wsl {:?}", command);
    command
}

fn startup_dir(working_dir: Option<String>) -> String {
    working_dir
        .map(|working_dir| RemotePathBuf::new(working_dir, PathStyle::Unix).to_string())
        .unwrap_or_else(|| String::from("~"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_stdio_command() -> Result<()> {
        let mut connection = WslRemoteConnection {
            remote_binary_path: None,
            platform: RemotePlatform {
                os: RemoteOs::Linux,
                arch: RemoteArch::X86_64,
            },
            os_version: None,
            shell: String::from("/bin/fish"),
            shell_kind: ShellKind::Fish,
            default_system_shell: String::from("/bin/sh"),
            has_wsl_interop: false,
            home_dir: None,
            connection_options: WslConnectionOptions {
                distro_name: String::from("Ubuntu"),
                user: None,
            },
        };
        let command = |env: HashMap<String, String>, working_dir: Option<&str>| RemoteCommand {
            program: String::from("agent"),
            args: vec![String::from("--token=argument-secret")],
            env,
            working_dir: working_dir.map(str::to_owned),
        };
        let valid_env =
            HashMap::from_iter([(String::from("API_KEY"), String::from("agent-secret"))]);
        assert_eq!(
            connection
                .build_stdio_command(command(valid_env.clone(), Some("~/project")))
                .unwrap_err()
                .to_string(),
            "Remote binary path not set"
        );

        connection.remote_binary_path = Some(Arc::from(RelPath::from_unix_str(
            ".local/share/zed/remote server",
        )?));
        for (home_dir, user, working_dir, shell, shell_kind, expected_args) in [
            (
                None,
                None,
                Some("~/project"),
                "/bin/bash",
                ShellKind::Posix,
                vec![
                    "--distribution",
                    "Ubuntu",
                    "--cd",
                    "~/project",
                    "--",
                    "/bin/bash",
                    "-i",
                    "-c",
                    "exec \"$HOME\"/'.local/share/zed/remote server' exec",
                ],
            ),
            (
                Some("/home/user"),
                None,
                Some("/home/user$UNSET/project 'x'"),
                "/bin/fish",
                ShellKind::Fish,
                vec![
                    "--distribution",
                    "Ubuntu",
                    "--cd",
                    "/home/user$UNSET/project 'x'",
                    "--",
                    "/bin/fish",
                    "-i",
                    "-c",
                    "exec '/home/user/.local/share/zed/remote server' exec",
                ],
            ),
            (
                Some("/home/user"),
                Some(String::from("user")),
                None,
                "/usr/bin/nu",
                ShellKind::Nushell,
                vec![
                    "--distribution",
                    "Ubuntu",
                    "--user",
                    "user",
                    "--cd",
                    "~",
                    "--",
                    "/usr/bin/nu",
                    "-i",
                    "-c",
                    "exec '/home/user/.local/share/zed/remote server' exec",
                ],
            ),
            (
                Some("/home/a^b"),
                None,
                None,
                "/usr/bin/nu",
                ShellKind::Nushell,
                vec![
                    "--distribution",
                    "Ubuntu",
                    "--cd",
                    "~",
                    "--",
                    "/usr/bin/nu",
                    "-i",
                    "-c",
                    "exec '/home/a^b/.local/share/zed/remote server' exec",
                ],
            ),
            (
                None,
                None,
                Some("~/project"),
                "/usr/bin/nu",
                ShellKind::Nushell,
                vec![
                    "--distribution",
                    "Ubuntu",
                    "--cd",
                    "~/project",
                    "--",
                    "/usr/bin/nu",
                    "-i",
                    "-c",
                    "exec ($env.HOME | path join '.local/share/zed/remote server') exec",
                ],
            ),
            (
                Some("/home/bang!user"),
                None,
                None,
                "/bin/tcsh",
                ShellKind::Tcsh,
                vec![
                    "--distribution",
                    "Ubuntu",
                    "--cd",
                    "~",
                    "--",
                    "/bin/tcsh",
                    "-i",
                    "-c",
                    "exec '/home/bang'\\!'user/.local/share/zed/remote server' exec",
                ],
            ),
        ] {
            connection.home_dir = home_dir.map(String::from);
            connection.connection_options.user = user;
            connection.shell = String::from(shell);
            connection.shell_kind = shell_kind;
            let expected_payload = command(valid_env.clone(), None).encode()?;
            let mut env = valid_env.clone();
            env.insert(String::from("NAME=VALUE"), String::from("dropped"));
            let (template, payload) = connection.build_stdio_command(command(env, working_dir))?;
            assert_eq!(template.program, "wsl.exe");
            assert_eq!(template.args, expected_args);
            assert_eq!(template.env, HashMap::default());
            assert_eq!(payload, expected_payload);
        }

        connection.home_dir = Some(String::from("/home/user"));
        connection.connection_options.user = None;
        connection.shell = String::from("/bin/fish");
        connection.shell_kind = ShellKind::Fish;
        let template = connection.build_staged_command(
            Some(String::from("/home/user/work dir")),
            "/home/user/state dir/exec.sock",
            "0123abcd",
            Interactive::Yes,
        )?;
        assert_eq!(template.program, "wsl.exe");
        assert_eq!(
            template.args,
            [
                "--distribution",
                "Ubuntu",
                "--cd",
                "/home/user/work dir",
                "--",
                "/bin/fish",
                "-i",
                "-c",
                "exec '/home/user/.local/share/zed/remote server' exec --socket '/home/user/state dir/exec.sock' --token 0123abcd",
            ]
        );
        assert_eq!(template.env, HashMap::default());
        Ok(())
    }

    #[test]
    fn test_list_files_to_upload() -> Result<()> {
        let extension = tempfile::tempdir()?;
        let language = extension.path().join("languages").join("rust");
        std::fs::create_dir_all(&language)?;
        std::fs::write(extension.path().join("extension.toml"), "id = \"rust\"")?;
        std::fs::write(language.join("config.toml"), "name = \"Rust\"")?;

        let mut files = smol::block_on(list_files_to_upload(
            extension.path().to_path_buf(),
            String::from("/home/user/uploads/rust"),
        ))?;
        files.sort();

        assert_eq!(
            files,
            [
                (
                    extension.path().join("extension.toml"),
                    String::from("/home/user/uploads/rust/extension.toml"),
                ),
                (
                    language.join("config.toml"),
                    String::from("/home/user/uploads/rust/languages/rust/config.toml"),
                ),
            ]
        );
        Ok(())
    }
}
