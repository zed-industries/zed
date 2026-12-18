use crate::{
    RemoteArch, RemoteClientDelegate, RemoteOs, RemotePlatform,
    command::{
        RemoteCommand, home_relative_path, home_staged_launcher_command,
        home_stdio_launcher_command,
    },
    remote_client::{CommandTemplate, Interactive, RemoteConnection, RemoteConnectionOptions},
    transport::{HOME_DIR_ARGS, HOME_DIR_PROGRAM, parse_home_dir, parse_platform, parse_shell},
};
use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use collections::HashMap;
use futures::{
    AsyncReadExt as _, AsyncWriteExt as _, FutureExt as _,
    channel::mpsc::{Sender, UnboundedReceiver, UnboundedSender},
    select_biased,
};
use gpui::{App, AppContext as _, AsyncApp, Task};
use parking_lot::Mutex;
use paths::remote_server_dir_relative;
use release_channel::{AppVersion, ReleaseChannel};
use rpc::proto::Envelope;
use semver::Version;
pub use settings_content::SshPortForwardOption;
use smol::fs;
use std::{
    borrow::Cow,
    fmt::Write as _,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::TempDir;
use util::command::{Child, Command, Stdio};
use util::{
    ResultExt as _,
    paths::{PathStyle, RemotePathBuf},
    rel_path::RelPath,
    shell::ShellKind,
};

/// How long to wait for SSH to connect when no askpass prompt has opened.
const SSH_CONNECTION_PROMPT_TIMEOUT: Duration = Duration::from_secs(17);

pub(crate) struct SshRemoteConnection {
    socket: SshSocket,
    master_process: Mutex<Option<MasterProcess>>,
    /// Whether `kill()` has been called. Separate from `master_process` because
    /// reused ControlMaster sessions start with `master_process` as `None`.
    killed: AtomicBool,
    remote_binary_path: Option<Arc<RelPath>>,
    ssh_platform: RemotePlatform,
    ssh_os_version: Option<String>,
    ssh_path_style: PathStyle,
    ssh_shell: String,
    ssh_shell_kind: ShellKind,
    ssh_default_system_shell: String,
    ssh_home_dir: Option<String>,
    _temp_dir: TempDir,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SshConnectionHost {
    IpAddr(IpAddr),
    Hostname(String),
}

impl SshConnectionHost {
    pub fn to_bracketed_string(&self) -> String {
        match self {
            Self::IpAddr(IpAddr::V4(ip)) => ip.to_string(),
            Self::IpAddr(IpAddr::V6(ip)) => format!("[{}]", ip),
            Self::Hostname(hostname) => hostname.clone(),
        }
    }

    pub fn to_string(&self) -> String {
        self.to_cow().into_owned()
    }

    pub fn to_cow(&self) -> Cow<'_, str> {
        match self {
            Self::IpAddr(ip) => Cow::Owned(ip.to_string()),
            Self::Hostname(hostname) => Cow::Borrowed(hostname),
        }
    }
}

impl From<&str> for SshConnectionHost {
    fn from(value: &str) -> Self {
        if let Ok(address) = value.parse() {
            Self::IpAddr(address)
        } else {
            Self::Hostname(value.to_string())
        }
    }
}

impl From<String> for SshConnectionHost {
    fn from(value: String) -> Self {
        if let Ok(address) = value.parse() {
            Self::IpAddr(address)
        } else {
            Self::Hostname(value)
        }
    }
}

impl Default for SshConnectionHost {
    fn default() -> Self {
        Self::Hostname(Default::default())
    }
}

fn bracket_ipv6(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{}]", host)
    } else {
        host.to_string()
    }
}

// Quote paths for sftp batch parsing and double backslashes for POSIX glob();
// Win32-OpenSSH accepts the same encoding.
fn escape_sftp_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len() + 2);
    escaped.push('"');
    for character in path.chars() {
        if character == '"' || character == '\\' {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped.push('"');
    escaped
}

fn sftp_put_command(source_path: &str, destination_path: &str) -> String {
    let source = escape_sftp_path(source_path);
    let destination = escape_sftp_path(destination_path);
    format!("put {source} {destination}\n")
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SshConnectionOptions {
    pub host: SshConnectionHost,
    pub username: Option<String>,
    pub port: Option<u16>,
    pub password: Option<String>,
    pub args: Option<Vec<String>>,
    pub port_forwards: Option<Vec<SshPortForwardOption>>,
    pub connection_timeout: Option<u16>,

    pub nickname: Option<String>,
    pub upload_binary_over_ssh: bool,
}

impl From<settings_content::SshConnection> for SshConnectionOptions {
    fn from(val: settings_content::SshConnection) -> Self {
        SshConnectionOptions {
            host: val.host.to_string().into(),
            username: val.username,
            port: val.port,
            password: None,
            args: Some(val.args),
            nickname: val.nickname,
            upload_binary_over_ssh: val.upload_binary_over_ssh.unwrap_or_default(),
            port_forwards: val.port_forwards,
            connection_timeout: val.connection_timeout,
        }
    }
}

struct SshSocket {
    connection_options: SshConnectionOptions,
    #[cfg(not(windows))]
    socket_path: std::path::PathBuf,
    /// Extra environment variables needed for the ssh process
    envs: HashMap<String, String>,
    #[cfg(windows)]
    _proxy: askpass::PasswordProxy,
}

struct RemoteEnvironment {
    shell: String,
    platform: RemotePlatform,
    os_version: Option<String>,
}

impl RemoteEnvironment {
    fn posix_script() -> String {
        r#"
            platform=$(uname -sm) || exit;
            printf "\000%s\000%s\000" "$SHELL" "$platform";
            status=0;
            case "$platform" in
                "Linux "*) cat /etc/os-release || status=$?;;
                "Darwin "*) sw_vers -productVersion || status=$?;;
            esac;
            printf "\000%s" "$status";
        "#
        // Remove extra whitespaces
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
    }

    fn windows_script() -> String {
        r#"
            $shell = "";
            try {
                $process = Get-CimInstance Win32_Process -Filter "ProcessId=$PID" -ErrorAction Stop;
                $shell = (Get-CimInstance Win32_Process -Filter "ProcessId=$($process.ParentProcessId)" -ErrorAction Stop).Name;
            } catch {
                Write-Error -ErrorRecord $_ -ErrorAction Continue;
            };

            $architecture = $env:PROCESSOR_ARCHITEW6432;
            if (-not $architecture) {
                $architecture = $env:PROCESSOR_ARCHITECTURE;
            };

            $version = "";
            $status = 1;
            try {
                $version = cmd.exe /c ver;
                $status = $LASTEXITCODE;
            } catch {
                Write-Error -ErrorRecord $_ -ErrorAction Continue;
            };

            Write-Output ([string]::Join([char]0, @("", $shell, ($architecture -join "`n"), ($version -join "`n"), $status)));
        "#
        // Remove extra whitespaces
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
    }

    fn parse_posix(output: &str) -> Result<Self> {
        let mut fields = output.splitn(5, '\0').skip(1);

        let shell = parse_shell(fields.next().context("Missing remote shell")?, "sh");
        let platform = parse_platform(fields.next().context("Missing remote platform")?)?;
        let version = fields.next().context("Missing remote OS version")?;
        let status = fields
            .next()
            .context("Missing remote OS version exit status")?;
        let os_version = if status == "0" {
            super::parse_os_version(platform.os, version)
        } else {
            log::warn!("Failed to determine remote OS version: exit status {status}");
            None
        };

        Ok(Self {
            shell,
            platform,
            os_version,
        })
    }

    fn parse_windows(output: &str) -> Result<Self> {
        let mut fields = output.splitn(5, '\0').skip(1);

        let shell = parse_shell(fields.next().context("Missing remote shell")?, "cmd.exe");
        let architecture = fields
            .next()
            .context("Missing remote Windows architecture")?
            .trim();
        let platform = RemotePlatform {
            os: RemoteOs::Windows,
            arch: match architecture {
                "AMD64" => RemoteArch::X86_64,
                "ARM64" => RemoteArch::Aarch64,
                architecture => anyhow::bail!(
                    "Prebuilt remote servers are not yet available for windows-{architecture}. See https://zed.dev/docs/remote-development"
                ),
            },
        };
        let version = fields.next().context("Missing remote OS version")?;
        let status = fields
            .next()
            .context("Missing remote OS version exit status")?
            .trim();
        let os_version = if status == "0" {
            super::parse_os_version(RemoteOs::Windows, version)
        } else {
            log::warn!("Failed to determine remote OS version: exit status {status}");
            None
        };

        Ok(Self {
            shell,
            platform,
            os_version,
        })
    }
}

struct MasterProcess {
    process: Child,
}

#[cfg(not(windows))]
impl MasterProcess {
    pub fn new(
        askpass_script_path: &std::ffi::OsStr,
        additional_args: Vec<String>,
        socket_path: &std::path::Path,
        destination_args: Vec<String>,
    ) -> Result<Self> {
        let args = [
            "-N",
            "-o",
            "ControlPersist=no",
            "-o",
            "ControlMaster=yes",
            "-o",
        ];

        let mut master_process = util::command::new_command("ssh");
        master_process
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("SSH_ASKPASS", askpass_script_path)
            .args(additional_args)
            .args(args);

        master_process.arg(format!("ControlPath={}", socket_path.display()));

        let process = master_process.args(destination_args).spawn()?;

        Ok(MasterProcess { process })
    }

    pub async fn wait_connected(&mut self) -> Result<()> {
        let Some(mut stdout) = self.process.stdout.take() else {
            anyhow::bail!("ssh process stdout capture failed");
        };

        let mut output = Vec::new();
        stdout.read_to_end(&mut output).await?;
        Ok(())
    }
}

#[cfg(windows)]
impl MasterProcess {
    const CONNECTION_ESTABLISHED_MAGIC: &str = "ZED_SSH_CONNECTION_ESTABLISHED";

    pub fn new(
        askpass_script_path: &std::ffi::OsStr,
        askpass_socket_path: &std::ffi::OsStr,
        additional_args: Vec<String>,
        destination_args: Vec<String>,
    ) -> Result<Self> {
        // On Windows, `ControlMaster` and `ControlPath` are not supported:
        // https://github.com/PowerShell/Win32-OpenSSH/issues/405
        // https://github.com/PowerShell/Win32-OpenSSH/wiki/Project-Scope
        //
        // Using an ugly workaround to detect connection establishment
        // -N doesn't work with JumpHosts as windows openssh never closes stdin in that case
        let remote_command = format!("echo '{}'; exec $0", Self::CONNECTION_ESTABLISHED_MAGIC);

        let mut master_process = util::command::new_command("ssh");
        master_process
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("SSH_ASKPASS", askpass_script_path)
            .env("ZED_ASKPASS_SOCKET", askpass_socket_path)
            .args(additional_args)
            .arg("-t")
            .args(destination_args)
            .arg(remote_command);

        let process = master_process.spawn()?;

        Ok(MasterProcess { process })
    }

    pub async fn wait_connected(&mut self) -> Result<()> {
        use smol::io::AsyncBufReadExt;

        let Some(stdout) = self.process.stdout.take() else {
            anyhow::bail!("ssh process stdout capture failed");
        };

        let mut reader = smol::io::BufReader::new(stdout);

        let mut line = String::new();

        loop {
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                anyhow::bail!("ssh process exited before connection established");
            }

            if line.contains(Self::CONNECTION_ESTABLISHED_MAGIC) {
                return Ok(());
            }
        }
    }
}

impl AsRef<Child> for MasterProcess {
    fn as_ref(&self) -> &Child {
        &self.process
    }
}

impl AsMut<Child> for MasterProcess {
    fn as_mut(&mut self) -> &mut Child {
        &mut self.process
    }
}

#[async_trait(?Send)]
impl RemoteConnection for SshRemoteConnection {
    async fn kill(&self) -> Result<()> {
        self.killed.store(true, Ordering::Release);
        let Some(mut process) = self.master_process.lock().take() else {
            log::debug!("no master process to kill (external ControlMaster session)");
            return Ok(());
        };
        process.as_mut().kill().ok();
        process.as_mut().status().await?;
        Ok(())
    }

    fn has_been_killed(&self) -> bool {
        self.killed.load(Ordering::Acquire)
    }

    fn connection_options(&self) -> RemoteConnectionOptions {
        RemoteConnectionOptions::Ssh(self.socket.connection_options.clone())
    }

    fn shell(&self) -> String {
        self.ssh_shell.clone()
    }

    fn default_system_shell(&self) -> String {
        self.ssh_default_system_shell.clone()
    }

    fn build_command(
        &self,
        input_program: Option<String>,
        input_args: &[String],
        input_env: &HashMap<String, String>,
        working_dir: Option<String>,
        port_forward: Option<(u16, String, u16)>,
        interactive: Interactive,
    ) -> Result<CommandTemplate> {
        let Self {
            ssh_path_style,
            socket,
            ssh_shell_kind,
            ssh_shell,
            ..
        } = self;
        let env = socket.envs.clone();

        if self.ssh_platform.os.is_windows() {
            build_command_windows(
                input_program,
                input_args,
                input_env,
                working_dir,
                port_forward,
                env,
                *ssh_path_style,
                ssh_shell,
                *ssh_shell_kind,
                socket.ssh_command_options(),
                socket.connection_options.ssh_destination_args(),
                interactive,
            )
        } else {
            build_command_posix(
                input_program,
                input_args,
                input_env,
                working_dir,
                port_forward,
                env,
                *ssh_path_style,
                ssh_shell,
                *ssh_shell_kind,
                socket.ssh_command_options(),
                socket.connection_options.ssh_destination_args(),
                interactive,
            )
        }
    }

    fn build_stdio_command(
        &self,
        mut command: RemoteCommand,
    ) -> Result<(CommandTemplate, Vec<u8>)> {
        if self.ssh_platform.os.is_windows() {
            let template = self.build_command(
                Some(command.program),
                &command.args,
                &HashMap::default(),
                command.working_dir,
                None,
                Interactive::No,
            )?;
            return Ok((template, Vec::new()));
        }
        let remote_binary_path = self
            .remote_binary_path
            .as_ref()
            .context("Remote binary path not set")?;
        command.retain_valid_env();
        let mut exec = posix_working_dir_prefix(
            command.working_dir.take(),
            self.ssh_path_style,
            self.ssh_shell_kind,
        )?;
        exec.push_str(&home_stdio_launcher_command(
            self.ssh_shell_kind,
            self.ssh_home_dir.as_deref(),
            &remote_binary_path.display(PathStyle::Unix),
        )?);
        let template = ssh_command_template(
            self.socket.ssh_command_options(),
            None,
            Interactive::No,
            self.socket.connection_options.ssh_destination_args(),
            exec,
            self.socket.envs.clone(),
        );
        Ok((template, command.encode()?))
    }

    fn build_staged_command(
        &self,
        working_dir: Option<String>,
        socket_path: &str,
        token: &str,
        interactive: Interactive,
    ) -> Result<CommandTemplate> {
        let remote_binary_path = self
            .remote_binary_path
            .as_ref()
            .context("Remote binary path not set")?;
        let mut exec =
            posix_working_dir_prefix(working_dir, self.ssh_path_style, self.ssh_shell_kind)?;
        exec.push_str(&home_staged_launcher_command(
            self.ssh_shell_kind,
            self.ssh_home_dir.as_deref(),
            &remote_binary_path.display(PathStyle::Unix),
            socket_path,
            token,
        )?);
        Ok(ssh_command_template(
            self.socket.ssh_command_options(),
            None,
            interactive,
            self.socket.connection_options.ssh_destination_args(),
            exec,
            self.socket.envs.clone(),
        ))
    }

    fn build_forward_ports_command(
        &self,
        forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate> {
        let Self { socket, .. } = self;
        let mut args = socket.ssh_command_options();
        args.push("-N".into());
        for (local_port, host, remote_port) in forwards {
            args.push("-L".into());
            args.push(format!(
                "{}:{}:{}",
                local_port,
                bracket_ipv6(&host),
                remote_port
            ));
        }
        args.extend(socket.connection_options.ssh_destination_args());
        Ok(CommandTemplate {
            program: "ssh".into(),
            args,
            env: Default::default(),
        })
    }

    fn upload_directory(
        &self,
        src_path: PathBuf,
        dest_path: RemotePathBuf,
        cx: &App,
    ) -> Task<Result<()>> {
        let dest_path_str = dest_path.to_string();
        let src_path_display = src_path.display().to_string();

        let shell_upload_command = if self.ssh_platform.os.is_windows() {
            None
        } else {
            quote_posix(&dest_path_str)
                .map(|dest| {
                    self.shell_upload_command(format!("mkdir -p {dest} && tar -xf - -C {dest}"))
                })
                .log_err()
        };
        let mut sftp_command = self.build_sftp_command();
        sftp_command.kill_on_drop(true);
        let mut scp_command =
            self.build_scp_command(&src_path, &dest_path_str, Some(&["-C", "-r"]));
        scp_command.kill_on_drop(true);

        cx.background_spawn(async move {
            if let Some(command) = shell_upload_command {
                match upload_directory_through_shell(command, &src_path).await {
                    Ok(()) => return Ok(()),
                    Err(error) => log::warn!(
                        "failed to upload directory through the remote shell, falling back to SFTP/SCP: {error:#}"
                    ),
                }
            }

            // We will try SFTP first, and if that fails, we will fall back to SCP.
            // If SCP fails also, we give up and return an error.
            // The reason we allow a fallback from SFTP to SCP is that if the user has to specify a password,
            // depending on the implementation of SSH stack, SFTP may disable interactive password prompts in batch mode.
            // This is for example the case on Windows as evidenced by this implementation snippet:
            // https://github.com/PowerShell/openssh-portable/blob/b8c08ef9da9450a94a9c5ef717d96a7bd83f3332/sshconnect2.c#L417
            if Self::is_sftp_available().await {
                log::debug!("using SFTP for directory upload");
                let mut child = sftp_command.spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    use futures::AsyncWriteExt;
                    let sftp_batch = format!("put -r \"{src_path_display}\" \"{dest_path_str}\"\n");
                    stdin.write_all(sftp_batch.as_bytes()).await?;
                    stdin.flush().await?;
                }

                let output = child.output().await?;
                if output.status.success() {
                    return Ok(());
                }

                let stderr = String::from_utf8_lossy(&output.stderr);
                log::debug!("failed to upload directory via SFTP {src_path_display} -> {dest_path_str}: {stderr}");
            }

            log::debug!("using SCP for directory upload");
            let output = scp_command.output().await?;

            if output.status.success() {
                return Ok(());
            }

            let stderr = String::from_utf8_lossy(&output.stderr);
            log::debug!("failed to upload directory via SCP {src_path_display} -> {dest_path_str}: {stderr}");

            anyhow::bail!(
                "failed to upload directory via SFTP/SCP {} -> {}: {}",
                src_path_display,
                dest_path_str,
                stderr,
            );
        })
    }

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
        const VARS: [&str; 3] = ["RUST_LOG", "RUST_BACKTRACE", "ZED_GENERATE_MINIDUMPS"];
        delegate.set_status(Some("Starting proxy"), cx);

        let Some(remote_binary_path) = self.remote_binary_path.clone() else {
            return Task::ready(Err(anyhow!("Remote binary path not set")));
        };

        let mut ssh_command = if self.ssh_platform.os.is_windows() {
            // TODO: Set the `VARS` environment variables, we do not have `env` on windows
            // so this needs a different approach
            let mut proxy_args = vec![];
            proxy_args.push("proxy".to_owned());
            proxy_args.push("--identifier".to_owned());
            proxy_args.push(unique_identifier);

            if reconnect {
                proxy_args.push("--reconnect".to_owned());
            }
            self.socket.ssh_command(
                self.ssh_shell_kind,
                &remote_binary_path.display(self.path_style()),
                &proxy_args,
                false,
            )
        } else {
            let mut proxy_args = vec![];
            for env_var in VARS {
                if let Some(value) = std::env::var(env_var).ok() {
                    proxy_args.push(format!("{env_var}={value}"));
                }
            }
            proxy_args.push(remote_binary_path.display(self.path_style()).into_owned());
            proxy_args.push("proxy".to_owned());
            proxy_args.push("--identifier".to_owned());
            proxy_args.push(unique_identifier);

            if reconnect {
                proxy_args.push("--reconnect".to_owned());
            }
            self.socket
                .ssh_command(self.ssh_shell_kind, "env", &proxy_args, false)
        };

        let ssh_proxy_process = match ssh_command
            // IMPORTANT: we kill this process when we drop the task that uses it.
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
            ssh_proxy_process,
            incoming_tx,
            outgoing_rx,
            connection_activity_tx,
            cx,
        )
    }

    fn path_style(&self) -> PathStyle {
        self.ssh_path_style
    }

    fn remote_platform(&self) -> RemotePlatform {
        self.ssh_platform
    }

    fn remote_os_version(&self) -> Option<String> {
        self.ssh_os_version.clone()
    }

    fn has_wsl_interop(&self) -> bool {
        false
    }
}

/// Check if the user already has an active SSH ControlMaster session for the
/// given destination. See: https://github.com/zed-industries/zed/issues/45271
#[cfg(not(windows))]
async fn find_existing_control_master(
    connection_options: &SshConnectionOptions,
) -> Option<PathBuf> {
    let additional_args = connection_options.additional_args();
    let destination_args = connection_options.ssh_destination_args();
    // Use `ssh -G` to resolve the user's effective SSH config for this host.
    // This expands ControlPath tokens (%h, %p, %r, %C, etc.) into actual paths.
    let output = match util::command::new_command("ssh")
        .args(&additional_args)
        .arg("-G")
        .args(&destination_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
    {
        Ok(output) => output,
        Err(e) => {
            log::debug!("failed to run ssh -G: {e}");
            return None;
        }
    };

    if !output.status.success() {
        log::debug!(
            "ssh -G failed for {}, skipping ControlMaster reuse",
            connection_options.connection_string()
        );
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let control_path = stdout.lines().find_map(|line| {
        let path = line.strip_prefix("controlpath ")?.trim();
        if path == "none" || path.is_empty() {
            None
        } else {
            Some(PathBuf::from(path))
        }
    })?;

    // Verify the master is actually alive by sending a control command.
    let check = match util::command::new_command("ssh")
        .args(additional_args)
        .args(["-O", "check"])
        .arg("-o")
        .arg(format!("ControlPath={}", control_path.display()))
        .args(&destination_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
    {
        Ok(output) => output,
        Err(e) => {
            log::debug!("failed to run ssh -O check: {e}");
            return None;
        }
    };

    if check.status.success() {
        log::info!(
            "reusing existing SSH ControlMaster at {}",
            control_path.display()
        );
        Some(control_path)
    } else {
        log::debug!(
            "ControlMaster socket at {} is not alive, creating new connection",
            control_path.display()
        );
        None
    }
}

impl SshRemoteConnection {
    pub(crate) async fn new(
        connection_options: SshConnectionOptions,
        known_os: Option<RemoteOs>,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        use askpass::AskPassResult;

        let temp_dir = tempfile::Builder::new()
            .prefix("zed-ssh-session")
            .tempdir()?;

        // On non-Windows, check if the user already has an active ControlMaster
        // session for this host. If so, reuse it instead of prompting for auth.
        #[cfg(not(windows))]
        let reused_socket = find_existing_control_master(&connection_options).await;

        #[cfg(not(windows))]
        let (socket, master_process_option) = if let Some(reused_path) = reused_socket {
            delegate.set_status(Some("Connecting (reusing session)"), cx);
            log::info!("reusing existing ControlMaster, skipping authentication");
            let socket = SshSocket::new(connection_options, reused_path).await?;
            (socket, None)
        } else {
            let askpass_delegate = askpass::AskPassDelegate::new_with_cancellation(cx, {
                let delegate = delegate.clone();
                move |prompt, tx, cancellation, cx| {
                    delegate.ask_password(prompt, tx, cancellation, cx)
                }
            });

            let mut askpass =
                askpass::AskPassSession::new(cx.background_executor().clone(), askpass_delegate)
                    .await?;

            delegate.set_status(Some("Connecting"), cx);

            // Start the master SSH process, which does not do anything except
            // for establish the connection and keep it open, allowing other ssh
            // commands to reuse it via a control socket.
            let socket_path = temp_dir.path().join("ssh.sock");
            let mut master_process = MasterProcess::new(
                askpass.script_path().as_ref(),
                connection_options.additional_args(),
                &socket_path,
                connection_options.ssh_destination_args(),
            )?;

            let result = select_biased! {
                result = askpass.run(Some(SSH_CONNECTION_PROMPT_TIMEOUT)).fuse() => {
                    match result {
                        AskPassResult::CancelledByUser => {
                            master_process.as_mut().kill().ok();
                            anyhow::bail!("SSH connection canceled")
                        }
                        AskPassResult::Timedout => {
                            anyhow::bail!("connecting to host timed out")
                        }
                    }
                }
                _ = master_process.wait_connected().fuse() => {
                    anyhow::Ok(())
                }
            };

            if let Err(e) = result {
                return Err(e.context("Failed to connect to host"));
            }

            if master_process.as_mut().try_status()?.is_some() {
                let mut output = Vec::new();
                let mut stderr = master_process.as_mut().stderr.take().unwrap();
                stderr.read_to_end(&mut output).await?;

                let error_message = format!(
                    "failed to connect: {}",
                    String::from_utf8_lossy(&output).trim()
                );
                anyhow::bail!(error_message);
            }

            let socket = SshSocket::new(connection_options, socket_path).await?;
            drop(askpass);
            (socket, Some(master_process))
        };

        #[cfg(windows)]
        let (socket, master_process_option) = {
            let askpass_delegate = askpass::AskPassDelegate::new_with_cancellation(cx, {
                let delegate = delegate.clone();
                move |prompt, tx, cancellation, cx| {
                    delegate.ask_password(prompt, tx, cancellation, cx)
                }
            });

            let mut askpass =
                askpass::AskPassSession::new(cx.background_executor().clone(), askpass_delegate)
                    .await?;

            delegate.set_status(Some("Connecting"), cx);

            let mut master_process = MasterProcess::new(
                askpass.script_path().as_ref(),
                askpass.socket_path().as_ref(),
                connection_options.additional_args(),
                connection_options.ssh_destination_args(),
            )?;

            let result = select_biased! {
                result = askpass.run(Some(SSH_CONNECTION_PROMPT_TIMEOUT)).fuse() => {
                    match result {
                        AskPassResult::CancelledByUser => {
                            master_process.as_mut().kill().ok();
                            anyhow::bail!("SSH connection canceled")
                        }
                        AskPassResult::Timedout => {
                            anyhow::bail!("connecting to host timed out")
                        }
                    }
                }
                _ = master_process.wait_connected().fuse() => {
                    anyhow::Ok(())
                }
            };

            if let Err(e) = result {
                return Err(e.context("Failed to connect to host"));
            }

            if master_process.as_mut().try_status()?.is_some() {
                let mut output = Vec::new();
                let mut stderr = master_process.as_mut().stderr.take().unwrap();
                stderr.read_to_end(&mut output).await?;

                let error_message = format!(
                    "failed to connect: {}",
                    String::from_utf8_lossy(&output).trim()
                );
                anyhow::bail!(error_message);
            }

            let socket = SshSocket::new(
                connection_options,
                askpass
                    .get_password()
                    .or_else(|| askpass::EncryptedPassword::try_from("").ok())
                    .context("Failed to fetch askpass password")?,
                cx.background_executor().clone(),
            )
            .await?;
            drop(askpass);

            (socket, Some(master_process))
        };

        let is_windows = match known_os {
            Some(os) => os.is_windows(),
            None => socket.probe_is_windows().await,
        };
        log::info!("Remote is windows: {}", is_windows);

        let RemoteEnvironment {
            shell: ssh_shell,
            platform: ssh_platform,
            os_version: ssh_os_version,
        } = if is_windows {
            socket.environment_windows().await?
        } else {
            socket.environment_posix().await?
        };
        log::info!("Remote shell discovered: {}", ssh_shell);

        let ssh_shell_kind = ShellKind::new(&ssh_shell, is_windows);
        log::info!("Remote platform discovered: {:?}", ssh_platform);

        log::info!("Remote OS version discovered: {:?}", ssh_os_version);

        let ssh_home_dir = if is_windows {
            None
        } else {
            socket.home_dir(ssh_shell_kind).await
        };
        log::info!("Remote home directory discovered: {:?}", ssh_home_dir);

        let (ssh_path_style, ssh_default_system_shell) = match ssh_platform.os {
            RemoteOs::Windows => (PathStyle::Windows, ssh_shell.clone()),
            _ => (PathStyle::Unix, String::from("/bin/sh")),
        };

        let mut this = Self {
            socket,
            master_process: Mutex::new(master_process_option),
            killed: AtomicBool::new(false),
            _temp_dir: temp_dir,
            remote_binary_path: None,
            ssh_path_style,
            ssh_platform,
            ssh_os_version,
            ssh_shell,
            ssh_shell_kind,
            ssh_default_system_shell,
            ssh_home_dir,
        };

        let (release_channel, version) =
            cx.update(|cx| (ReleaseChannel::global(cx), AppVersion::global(cx)));
        this.remote_binary_path = Some(
            this.ensure_server_binary(&delegate, release_channel, version, cx)
                .await?,
        );

        Ok(this)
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
            "zed-remote-server-{}-{}{}",
            release_channel.dev_name(),
            version_str,
            if self.ssh_platform.os.is_windows() {
                ".exe"
            } else {
                ""
            }
        );
        let dst_path =
            paths::remote_server_dir_relative().join(RelPath::from_unix_str(&binary_name).unwrap());

        let binary_exists_on_server = server_binary_responded(
            self.socket
                .run_command(
                    self.ssh_shell_kind,
                    &dst_path.display(self.path_style()),
                    &["version"],
                    false,
                )
                .await,
        );

        #[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
        if let Some(remote_server_path) = super::build_remote_server_from_source(
            &self.ssh_platform,
            delegate.as_ref(),
            binary_exists_on_server,
            cx,
        )
        .await?
        {
            let tmp_path = paths::remote_server_dir_relative().join(
                RelPath::from_unix_str(&format!(
                    "download-{}-{}",
                    std::process::id(),
                    remote_server_path.file_name().unwrap().to_string_lossy()
                ))
                .unwrap(),
            );
            self.upload_local_server_binary(&remote_server_path, &tmp_path, delegate, cx)
                .await?;
            self.extract_server_binary(&dst_path, &tmp_path, delegate, cx)
                .await?;
            return Ok(dst_path.into());
        }

        if binary_exists_on_server {
            return Ok(dst_path.into());
        }

        let wanted_version = cx.update(|cx| match release_channel {
            ReleaseChannel::Nightly => Ok(None),
            ReleaseChannel::Dev => {
                anyhow::bail!(
                    "ZED_BUILD_REMOTE_SERVER is not set and no remote server exists at ({:?})",
                    dst_path
                )
            }
            _ => Ok(Some(AppVersion::global(cx))),
        })?;

        let tmp_path_compressed = remote_server_dir_relative().join(
            RelPath::from_unix_str(&format!(
                "{}-download-{}.{}",
                binary_name,
                std::process::id(),
                if self.ssh_platform.os.is_windows() {
                    "zip"
                } else {
                    "gz"
                }
            ))
            .unwrap(),
        );
        if !self.socket.connection_options.upload_binary_over_ssh
            && let Some(url) = delegate
                .get_download_url(
                    self.ssh_platform,
                    release_channel,
                    wanted_version.clone(),
                    cx,
                )
                .await?
        {
            match self
                .download_binary_on_server(&url, &tmp_path_compressed, delegate, cx)
                .await
            {
                Ok(_) => {
                    self.extract_server_binary(&dst_path, &tmp_path_compressed, delegate, cx)
                        .await
                        .context("extracting server binary")?;
                    return Ok(dst_path.into());
                }
                Err(e) => {
                    log::error!(
                        "Failed to download binary on server, attempting to download locally and then upload it the server: {e:#}",
                    )
                }
            }
        }

        let src_path = delegate
            .download_server_binary_locally(
                self.ssh_platform,
                release_channel,
                wanted_version.clone(),
                cx,
            )
            .await
            .context("downloading server binary locally")?;
        self.upload_local_server_binary(&src_path, &tmp_path_compressed, delegate, cx)
            .await
            .context("uploading server binary")?;
        self.extract_server_binary(&dst_path, &tmp_path_compressed, delegate, cx)
            .await
            .context("extracting server binary")?;
        Ok(dst_path.into())
    }

    async fn download_binary_on_server(
        &self,
        url: &str,
        tmp_path: &RelPath,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        if let Some(parent) = tmp_path.parent() {
            let res = self
                .socket
                .run_command(
                    self.ssh_shell_kind,
                    "mkdir",
                    &["-p", parent.display(self.path_style()).as_ref()],
                    true,
                )
                .await;
            if !self.ssh_platform.os.is_windows() {
                // mkdir fails on windows if the path already exists ...
                res?;
            }
        }

        delegate.set_status(Some("Downloading remote development server on host"), cx);

        let connection_timeout = self
            .socket
            .connection_options
            .connection_timeout
            .unwrap_or(10)
            .to_string();

        match self
            .socket
            .run_command(
                self.ssh_shell_kind,
                "curl",
                &[
                    "-f",
                    "-L",
                    "--connect-timeout",
                    &connection_timeout,
                    url,
                    "-o",
                    &tmp_path.display(self.path_style()),
                ],
                true,
            )
            .await
        {
            Ok(_) => {}
            Err(e) => {
                if self
                    .socket
                    .run_command(self.ssh_shell_kind, "which", &["curl"], true)
                    .await
                    .is_ok()
                {
                    return Err(e);
                }

                log::info!("curl is not available, trying wget");
                match self
                    .socket
                    .run_command(
                        self.ssh_shell_kind,
                        "wget",
                        &[
                            "--connect-timeout",
                            &connection_timeout,
                            "--tries",
                            "1",
                            url,
                            "-O",
                            &tmp_path.display(self.path_style()),
                        ],
                        true,
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(e) => {
                        if self
                            .socket
                            .run_command(self.ssh_shell_kind, "which", &["wget"], true)
                            .await
                            .is_ok()
                        {
                            return Err(e);
                        } else {
                            anyhow::bail!("Neither curl nor wget is available");
                        }
                    }
                }
            }
        }

        Ok(())
    }

    async fn upload_local_server_binary(
        &self,
        src_path: &Path,
        tmp_path: &RelPath,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        if let Some(parent) = tmp_path.parent() {
            let res = self
                .socket
                .run_command(
                    self.ssh_shell_kind,
                    "mkdir",
                    &["-p", parent.display(self.path_style()).as_ref()],
                    true,
                )
                .await;
            if !self.ssh_platform.os.is_windows() {
                // mkdir fails on windows if the path already exists ...
                res?;
            }
        }

        let src_stat = fs::metadata(&src_path)
            .await
            .with_context(|| format!("failed to get metadata for {:?}", src_path))?;
        let size = src_stat.len();

        let t0 = Instant::now();
        delegate.set_status(Some("Uploading remote development server"), cx);
        log::info!(
            "uploading remote development server to {:?} ({}kb)",
            tmp_path,
            size / 1024
        );
        self.upload_file(src_path, tmp_path)
            .await
            .context("failed to upload server binary")?;
        log::info!("uploaded remote development server in {:?}", t0.elapsed());
        Ok(())
    }

    async fn extract_server_binary(
        &self,
        dst_path: &RelPath,
        tmp_path: &RelPath,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        delegate.set_status(Some("Extracting remote development server"), cx);

        if self.ssh_platform.os.is_windows() {
            self.extract_server_binary_windows(dst_path, tmp_path).await
        } else {
            self.extract_server_binary_posix(dst_path, tmp_path).await
        }
    }

    async fn extract_server_binary_posix(
        &self,
        dst_path: &RelPath,
        tmp_path: &RelPath,
    ) -> Result<()> {
        let shell_kind = ShellKind::Posix;
        let server_mode = 0o755;
        let orig_tmp_path = tmp_path.display(self.path_style());
        let server_mode = format!("{:o}", server_mode);
        let server_mode = shell_kind
            .try_quote(&server_mode)
            .context("shell quoting")?;
        let dst_path = dst_path.display(self.path_style());
        let dst_path = shell_kind.try_quote(&dst_path).context("shell quoting")?;
        let script = if let Some(tmp_path) = orig_tmp_path.strip_suffix(".gz") {
            let orig_tmp_path = shell_kind
                .try_quote(&orig_tmp_path)
                .context("shell quoting")?;
            let tmp_path = shell_kind.try_quote(&tmp_path).context("shell quoting")?;
            format!(
                "gunzip -f {orig_tmp_path} && chmod {server_mode} {tmp_path} && mv {tmp_path} {dst_path}",
            )
        } else {
            let orig_tmp_path = shell_kind
                .try_quote(&orig_tmp_path)
                .context("shell quoting")?;
            format!("chmod {server_mode} {orig_tmp_path} && mv {orig_tmp_path} {dst_path}",)
        };
        let args = shell_kind.args_for_shell(false, script.to_string());
        self.socket
            .run_command(self.ssh_shell_kind, "sh", &args, true)
            .await?;
        Ok(())
    }

    async fn extract_server_binary_windows(
        &self,
        dst_path: &RelPath,
        tmp_path: &RelPath,
    ) -> Result<()> {
        let shell_kind = ShellKind::Pwsh;
        let orig_tmp_path = tmp_path.display(self.path_style());
        let dst_path = dst_path.display(self.path_style());
        let dst_path = shell_kind.try_quote(&dst_path).context("shell quoting")?;

        let script = if let Some(tmp_path) = orig_tmp_path.strip_suffix(".zip") {
            let orig_tmp_path = shell_kind
                .try_quote(&orig_tmp_path)
                .context("shell quoting")?;
            let tmp_path = shell_kind.try_quote(tmp_path).context("shell quoting")?;
            let tmp_exe_path = format!("{tmp_path}\\remote_server.exe");
            let tmp_exe_path = shell_kind
                .try_quote(&tmp_exe_path)
                .context("shell quoting")?;
            format!(
                "Expand-Archive -Force -Path {orig_tmp_path} -DestinationPath {tmp_path} -ErrorAction Stop; Move-Item -Force {tmp_exe_path} {dst_path}; Remove-Item -Force {tmp_path} -Recurse; Remove-Item -Force {orig_tmp_path}",
            )
        } else {
            let orig_tmp_path = shell_kind
                .try_quote(&orig_tmp_path)
                .context("shell quoting")?;
            format!("Move-Item -Force {orig_tmp_path} {dst_path}")
        };

        let args = shell_kind.args_for_shell(false, script);
        self.socket
            .run_command(self.ssh_shell_kind, "powershell", &args, true)
            .await?;
        Ok(())
    }

    fn build_scp_command(
        &self,
        src_path: &Path,
        dest_path_str: &str,
        additional_args: Option<&[&str]>,
    ) -> util::command::Command {
        /// These arguments exist for `ssh` but don't exist / don't have the same semantic for `scp`.
        const SSH_DENY_ARGS_FOR_SCP: &[&str] = &["-X", "-Y"];

        let mut command = util::command::new_command("scp");
        self.socket
            .ssh_options(&mut command, false, Some(SSH_DENY_ARGS_FOR_SCP))
            .args(
                self.socket
                    .connection_options
                    .port
                    .map(|port| vec!["-P".to_string(), port.to_string()])
                    .unwrap_or_default(),
            );
        if let Some(args) = additional_args {
            command.args(args);
        }
        // scp and sftp have no option for the username, so `--` keeps a destination beginning
        // with `-` from being parsed as an option. They pass the username on to ssh via `-l`.
        command.arg("--").arg(src_path).arg(format!(
            "{}:{}",
            self.socket.connection_options.scp_destination(),
            dest_path_str
        ));
        command
    }

    fn build_sftp_command(&self) -> util::command::Command {
        // these arguments exist for "ssh" but don't exist / don't have the same semantic for "sftp"
        const SSH_DENY_ARGS_FOR_SFTP: &[&str] = &["-X", "-Y"];

        let mut command = util::command::new_command("sftp");
        self.socket
            .ssh_options(&mut command, false, Some(SSH_DENY_ARGS_FOR_SFTP))
            .args(
                self.socket
                    .connection_options
                    .port
                    .map(|port| vec!["-P".to_string(), port.to_string()])
                    .unwrap_or_default(),
            );
        command.arg("-b").arg("-");
        command
            .arg("--")
            .arg(self.socket.connection_options.scp_destination());
        command.stdin(Stdio::piped());
        command
    }

    async fn upload_file(&self, src_path: &Path, dest_path: &RelPath) -> Result<()> {
        log::debug!("uploading file {:?} to {:?}", src_path, dest_path);

        let src_path_display = src_path.display().to_string();
        let dest_path_str = dest_path.display(self.path_style());

        if !self.ssh_platform.os.is_windows() {
            match self
                .upload_file_through_shell(src_path, &dest_path_str)
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => log::warn!(
                    "failed to upload file through the remote shell, falling back to SFTP/SCP: {error:#}"
                ),
            }
        }

        // We will try SFTP first, and if that fails, we will fall back to SCP.
        // If SCP fails also, we give up and return an error.
        // The reason we allow a fallback from SFTP to SCP is that if the user has to specify a password,
        // depending on the implementation of SSH stack, SFTP may disable interactive password prompts in batch mode.
        // This is for example the case on Windows as evidenced by this implementation snippet:
        // https://github.com/PowerShell/openssh-portable/blob/b8c08ef9da9450a94a9c5ef717d96a7bd83f3332/sshconnect2.c#L417
        if Self::is_sftp_available().await {
            log::debug!("using SFTP for file upload");
            let mut command = self.build_sftp_command();
            let sftp_batch = sftp_put_command(&src_path_display, &dest_path_str);

            let mut child = command.spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                use futures::AsyncWriteExt;
                stdin.write_all(sftp_batch.as_bytes()).await?;
                stdin.flush().await?;
            }

            let output = child.output().await?;
            if output.status.success() {
                return Ok(());
            }

            let stderr = String::from_utf8_lossy(&output.stderr);
            log::debug!(
                "failed to upload file via SFTP {src_path_display} -> {dest_path_str}: {stderr}"
            );
        }

        log::debug!("using SCP for file upload");
        let mut command = self.build_scp_command(src_path, &dest_path_str, None);
        let output = command.output().await?;

        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        log::debug!(
            "failed to upload file via SCP {src_path_display} -> {dest_path_str}: {stderr}",
        );
        anyhow::bail!(
            "failed to upload file via STFP/SCP {} -> {}: {}",
            src_path_display,
            dest_path_str,
            stderr,
        );
    }

    /// Uploads a file by streaming it to the remote shell. `dest_path` is relative to the remote
    /// home directory or absolute.
    async fn upload_file_through_shell(&self, src_path: &Path, dest_path: &str) -> Result<()> {
        let file_size = fs::metadata(src_path)
            .await
            .with_context(|| format!("failed to read metadata of {}", src_path.display()))?
            .len();
        let quoted_dest_path = quote_posix(dest_path)?;
        // Reading an exact number of bytes, rather than until the end of input, keeps the upload
        // from hanging behind SSH gateways that don't forward the end of input.
        let receive = format!("head -c {file_size} > {quoted_dest_path}");
        let script = match dest_path.rsplit_once('/') {
            Some((parent, _)) if !parent.is_empty() => {
                format!("mkdir -p {} && {receive}", quote_posix(parent)?)
            }
            _ => receive,
        };
        let mut child = self
            .shell_upload_command(script)
            .spawn()
            .context("failed to spawn ssh")?;
        let mut stdin = child.stdin.take().context("ssh has no stdin")?;
        let mut file = fs::File::open(src_path)
            .await
            .with_context(|| format!("failed to open {}", src_path.display()))?;
        futures::io::copy(&mut file, &mut stdin)
            .await
            .context("failed to stream the file to the remote shell")?;
        stdin.close().await?;
        drop(stdin);
        finish_shell_upload(child).await
    }

    /// Runs a script that reads an upload from its standard input in the remote shell.
    ///
    /// Uploads go through the remote shell rather than SFTP or SCP because the shell is
    /// guaranteed to see the same filesystem as the remote server, and SFTP isn't. For example,
    /// when SSH logins land in a container but the SFTP subsystem runs outside of it, SFTP uploads
    /// succeed but end up where the remote server can't find them.
    fn shell_upload_command(&self, script: String) -> Command {
        let mut command = self.socket.ssh_command(
            self.ssh_shell_kind,
            "sh",
            &["-c".to_string(), script],
            false,
        );
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn is_sftp_available() -> bool {
        which::which("sftp").is_ok()
    }
}

fn quote_posix(text: &str) -> Result<String> {
    ShellKind::Posix
        .try_quote(text)
        .map(|quoted| quoted.into_owned())
        .with_context(|| format!("can't quote {text:?} for the remote shell"))
}

/// Uploads a directory by streaming it as a tar archive to `command`, which unpacks it remotely.
async fn upload_directory_through_shell(mut command: Command, src_path: &Path) -> Result<()> {
    // The archive is built in memory, since the builder needs a `Sync` writer and uploaded
    // directories (such as extensions) are small.
    let mut builder = async_tar::Builder::new(Vec::new());
    builder
        .append_dir_all(".", src_path)
        .await
        .with_context(|| format!("failed to archive {}", src_path.display()))?;
    let mut archive = builder.into_inner().await?;
    // GNU tar reads its input in whole 10 KiB records and only stops at the end-of-archive marker
    // once its record is full. Behind SSH gateways that don't forward the end of input, an
    // unpadded archive leaves tar waiting for the rest of the last record forever.
    const TAR_RECORD_SIZE: usize = 20 * 512;
    archive.resize(archive.len().next_multiple_of(TAR_RECORD_SIZE), 0);

    let mut child = command.spawn().context("failed to spawn ssh")?;
    let mut stdin = child.stdin.take().context("ssh has no stdin")?;
    stdin
        .write_all(&archive)
        .await
        .context("failed to stream the archive to the remote shell")?;
    stdin.close().await?;
    drop(stdin);
    finish_shell_upload(child).await
}

async fn finish_shell_upload(child: Child) -> Result<()> {
    let output = child.output().await?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

impl SshSocket {
    #[cfg(not(windows))]
    async fn new(options: SshConnectionOptions, socket_path: PathBuf) -> Result<Self> {
        Ok(Self {
            connection_options: options,
            envs: HashMap::default(),
            socket_path,
        })
    }

    #[cfg(windows)]
    async fn new(
        options: SshConnectionOptions,
        password: askpass::EncryptedPassword,
        executor: gpui::BackgroundExecutor,
    ) -> Result<Self> {
        let mut envs = HashMap::default();
        let get_password =
            move |_| Task::ready(std::ops::ControlFlow::Continue(Ok(password.clone())));

        let _proxy = askpass::PasswordProxy::new(Box::new(get_password), executor).await?;
        envs.insert("SSH_ASKPASS_REQUIRE".into(), "force".into());
        envs.insert(
            "SSH_ASKPASS".into(),
            _proxy.script_path().as_ref().display().to_string(),
        );
        envs.insert(
            "ZED_ASKPASS_SOCKET".into(),
            _proxy.socket_path().as_ref().display().to_string(),
        );

        Ok(Self {
            connection_options: options,
            envs,
            _proxy,
        })
    }

    // :WARNING: ssh unquotes arguments when executing on the remote :WARNING:
    // e.g. $ ssh host sh -c 'ls -l' is equivalent to $ ssh host sh -c ls -l
    // and passes -l as an argument to sh, not to ls.
    // Furthermore, some setups (e.g. Coder) will change directory when SSH'ing
    // into a machine. You must use `cd` to get back to $HOME.
    // You need to do it like this: $ ssh host "cd; sh -c 'ls -l /tmp'"
    fn ssh_command(
        &self,
        shell_kind: ShellKind,
        program: &str,
        args: &[impl AsRef<str>],
        allow_pseudo_tty: bool,
    ) -> util::command::Command {
        let mut command = util::command::new_command("ssh");
        let program = shell_kind.prepend_command_prefix(program);
        let mut to_run = shell_kind
            .try_quote_prefix_aware(&program)
            .expect("shell quoting")
            .into_owned();
        for arg in args {
            // We're trying to work with: sh, bash, zsh, fish, tcsh, ...?
            debug_assert!(
                !arg.as_ref().contains('\n'),
                "multiline arguments do not work in all shells"
            );
            to_run.push(' ');
            to_run.push_str(&shell_kind.try_quote(arg.as_ref()).expect("shell quoting"));
        }
        let to_run = if shell_kind == ShellKind::Cmd {
            to_run // 'cd' prints the current directory in CMD
        } else {
            let separator = shell_kind.sequential_commands_separator();
            format!("cd{separator} {to_run}")
        };
        self.ssh_options(&mut command, true, None);
        if !allow_pseudo_tty {
            command.arg("-T");
        }
        command
            .args(self.connection_options.ssh_destination_args())
            .arg(to_run);
        log::debug!("ssh {:?}", command);
        command
    }

    async fn run_command(
        &self,
        shell_kind: ShellKind,
        program: &str,
        args: &[impl AsRef<str>],
        allow_pseudo_tty: bool,
    ) -> Result<String> {
        let command = self.ssh_command(shell_kind, program, args, allow_pseudo_tty);
        command_output(command, None).await
    }

    fn ssh_options<'a>(
        &self,
        command: &'a mut util::command::Command,
        include_port_forwards: bool,
        deny_args: Option<&[&str]>,
    ) -> &'a mut util::command::Command {
        let mut args = if include_port_forwards {
            self.connection_options.additional_args()
        } else {
            self.connection_options.additional_args_for_scp()
        };

        // draining all arguments that are explicitly denied
        if let Some(deny_args) = deny_args {
            args.retain(|x| !deny_args.contains(&x.as_str()));
        }

        let cmd = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args);

        if cfg!(windows) {
            cmd.envs(self.envs.clone());
        }
        #[cfg(not(windows))]
        {
            cmd.args(["-o", "ControlMaster=no", "-o"])
                .arg(format!("ControlPath={}", self.socket_path.display()));
        }
        cmd
    }

    // Returns the SSH command-line options (without the destination) for building commands.
    // On Linux, this includes the ControlPath option to reuse the existing connection.
    // Note: The destination must be added separately after all options to ensure proper
    // SSH command structure: ssh [options] destination [command]
    fn ssh_command_options(&self) -> Vec<String> {
        let arguments = self.connection_options.additional_args();
        #[cfg(not(windows))]
        let arguments = {
            let mut args = arguments;
            args.extend(vec![
                "-o".to_string(),
                "ControlMaster=no".to_string(),
                "-o".to_string(),
                format!("ControlPath={}", self.socket_path.display()),
            ]);
            args
        };
        arguments
    }

    fn environment_posix_command(&self) -> Command {
        self.ssh_command(ShellKind::Posix, "sh", &["-s"], false)
    }

    fn environment_posix_argument_command(&self, script: &str) -> Command {
        self.ssh_command(ShellKind::Posix, "sh", &["-c", script], false)
    }

    async fn environment_posix(&self) -> Result<RemoteEnvironment> {
        let script = RemoteEnvironment::posix_script();
        probe_environment_posix(
            self.environment_posix_command(),
            || self.environment_posix_argument_command(&script),
            &script,
        )
        .await
    }

    /// Best-effort detection of the remote OS version. Failures are logged and
    /// result in `None` rather than failing the connection, since this is only
    /// used for telemetry.
    async fn os_version(&self, os: RemoteOs, shell: ShellKind) -> Option<String> {
        let (program, args) = super::os_version_command(os);
        match self.run_command(shell, program, args, false).await {
            Ok(output) => super::parse_os_version(os, &output),
            Err(error) => {
                log::warn!("Failed to determine remote OS version: {error:#}");
                None
            }
        }
    }

    async fn home_dir(&self, shell: ShellKind) -> Option<String> {
        match self
            .run_command(shell, HOME_DIR_PROGRAM, &HOME_DIR_ARGS, false)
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

    async fn platform_windows(&self, shell: ShellKind) -> Result<RemotePlatform> {
        let output = self
            .run_command(
                shell,
                "cmd.exe",
                &["/c", "echo", "%PROCESSOR_ARCHITECTURE%"],
                false,
            )
            .await
            .context(
                "Failed to run 'echo %PROCESSOR_ARCHITECTURE%' to determine Windows architecture",
            )?;

        Ok(RemotePlatform {
            os: RemoteOs::Windows,
            arch: match output.trim() {
                "AMD64" => RemoteArch::X86_64,
                "ARM64" => RemoteArch::Aarch64,
                arch => anyhow::bail!(
                    "Prebuilt remote servers are not yet available for windows-{arch}. See https://zed.dev/docs/remote-development"
                ),
            },
        })
    }

    /// Probes whether the remote host is running Windows.
    ///
    /// This is done by attempting to run a simple Windows-specific command.
    /// If it succeeds and returns Windows-like output, we assume it's Windows.
    async fn probe_is_windows(&self) -> bool {
        match self
            .run_command(ShellKind::Cmd, "cmd.exe", &["/c", "ver"], false)
            .await
        {
            // Windows 'ver' command outputs something like "Microsoft Windows [Version 10.0.19045.5011]"
            Ok(output) => output.trim().contains("indows"),
            Err(_) => false,
        }
    }

    async fn environment_windows(&self) -> Result<RemoteEnvironment> {
        use base64::Engine as _;

        let script = RemoteEnvironment::windows_script();
        // The SSH shell is still unknown, encode the script to avoid quoting issues.
        let encoded_script = base64::engine::general_purpose::STANDARD.encode(
            script
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        match self
            .run_command(
                ShellKind::Cmd,
                "powershell",
                &["-E", &encoded_script],
                false,
            )
            .await
        {
            Ok(output) => RemoteEnvironment::parse_windows(&output),
            Err(error) => {
                log::error!("Failed to determine remote Windows environment: {error:#}");
                let platform = self.platform_windows(ShellKind::Cmd).await?;
                let os_version = self.os_version(RemoteOs::Windows, ShellKind::Cmd).await;
                return Ok(RemoteEnvironment {
                    shell: "cmd.exe".to_owned(),
                    platform,
                    os_version,
                });
            }
        }
    }
}

/// Whether running `<server binary> version` on the remote shows that the binary exists.
///
/// The exit status alone is not enough: some SSH servers report 0 for every command
/// (Tailscale SSH on macOS, tailscale/tailscale#18256), so a missing binary looks like
/// a successful run. The server always prints its version, so empty output means it
/// did not run.
fn server_binary_responded(version_output: Result<String>) -> bool {
    match version_output {
        Ok(output) if output.trim().is_empty() => {
            log::warn!("remote server binary printed no version despite a successful exit status");
            false
        }
        Ok(_) => true,
        Err(_) => false,
    }
}

async fn command_output(mut command: Command, input: Option<&[u8]>) -> Result<String> {
    let (output, write_result) = if let Some(input) = input {
        let mut child = command.kill_on_drop(true).spawn()?;
        let mut stdin = child.stdin.take().context("Command did not expose stdin")?;
        futures::join!(child.output(), async move {
            let result = async {
                stdin.write_all(input).await?;
                stdin.flush().await
            }
            .await;
            drop(stdin);
            result
        })
    } else {
        (command.output().await, Ok(()))
    };
    let output = output?;
    log::debug!("{command:?}: {output:?}");
    anyhow::ensure!(
        output.status.success(),
        "failed to run command {command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    write_result.with_context(|| format!("writing stdin for command {command:?}"))?;
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

async fn probe_environment_posix(
    stdin_command: Command,
    argument_command: impl FnOnce() -> Command,
    script: &str,
) -> Result<RemoteEnvironment> {
    let output = command_output(stdin_command, Some(script.as_bytes()))
        .await
        .context("determining remote environment")?;
    match RemoteEnvironment::parse_posix(&output) {
        Ok(environment) => Ok(environment),
        Err(error) => {
            log::warn!(
                "Failed to parse the remote environment probed via stdin, retrying with the script as an argument: {error:#}"
            );
            let output = command_output(argument_command(), None)
                .await
                .context("determining remote environment")?;
            RemoteEnvironment::parse_posix(&output)
        }
    }
}

fn parse_port_number(port_str: &str) -> Result<u16> {
    port_str
        .parse()
        .with_context(|| format!("parsing port number: {port_str}"))
}

fn split_port_forward_tokens(spec: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut chars = spec.chars().peekable();

    while chars.peek().is_some() {
        if chars.peek() == Some(&'[') {
            chars.next();
            let mut bracket_content = String::new();
            loop {
                match chars.next() {
                    Some(']') => break,
                    Some(ch) => bracket_content.push(ch),
                    None => anyhow::bail!("Unmatched '[' in port forward spec: {spec}"),
                }
            }
            tokens.push(bracket_content);
            if chars.peek() == Some(&':') {
                chars.next();
            }
        } else {
            let mut token = String::new();
            for ch in chars.by_ref() {
                if ch == ':' {
                    break;
                }
                token.push(ch);
            }
            tokens.push(token);
        }
    }

    Ok(tokens)
}

fn parse_port_forward_spec(spec: &str) -> Result<SshPortForwardOption> {
    let tokens = if spec.contains('[') {
        split_port_forward_tokens(spec)?
    } else {
        spec.split(':').map(String::from).collect()
    };

    match tokens.len() {
        4 => {
            let local_port = parse_port_number(&tokens[1])?;
            let remote_port = parse_port_number(&tokens[3])?;

            Ok(SshPortForwardOption {
                local_host: Some(tokens[0].clone()),
                local_port,
                remote_host: Some(tokens[2].clone()),
                remote_port,
            })
        }
        3 => {
            let local_port = parse_port_number(&tokens[0])?;
            let remote_port = parse_port_number(&tokens[2])?;

            Ok(SshPortForwardOption {
                local_host: None,
                local_port,
                remote_host: Some(tokens[1].clone()),
                remote_port,
            })
        }
        _ => anyhow::bail!("Invalid port forward format: {spec}"),
    }
}

impl SshConnectionOptions {
    pub fn parse_command_line(input: &str) -> Result<Self> {
        let mut hostname: Option<String> = None;
        let mut username: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut args = Vec::new();
        let mut port_forwards: Vec<SshPortForwardOption> = Vec::new();

        // disallowed: -E, -e, -F, -f, -G, -g, -M, -N, -n, -O, -q, -S, -s, -T, -t, -V, -v, -W
        const ALLOWED_OPTS: &[&str] = &[
            "-4", "-6", "-A", "-a", "-C", "-K", "-k", "-X", "-x", "-Y", "-y",
        ];
        const ALLOWED_ARGS: &[&str] = &[
            "-B", "-b", "-c", "-D", "-F", "-I", "-i", "-J", "-l", "-m", "-o", "-P", "-p", "-R",
            "-w",
        ];

        let mut tokens = ShellKind::Posix.split(input).context("invalid input")?;
        // The input may be a full command such as `ssh -p 2222 host`, possibly with
        // shell-quoted tokens. Strip the executable after tokenizing so that `'ssh'`
        // is recognized too, while a lone `ssh` is still treated as a hostname.
        if tokens.len() > 1 && tokens[0] == "ssh" {
            tokens.remove(0);
        }
        let mut tokens = tokens.into_iter();

        'outer: while let Some(arg) = tokens.next() {
            if ALLOWED_OPTS.contains(&(&arg as &str)) {
                args.push(arg);
                continue;
            }
            if arg == "-p" {
                port = tokens.next().and_then(|arg| arg.parse().ok());
                continue;
            } else if let Some(p) = arg.strip_prefix("-p") {
                port = p.parse().ok();
                continue;
            }
            if arg == "-l" {
                username = tokens.next();
                continue;
            } else if let Some(l) = arg.strip_prefix("-l") {
                username = Some(l.to_string());
                continue;
            }
            if let Some(spec) = arg.strip_prefix("-L") {
                let forward_spec = if spec.is_empty() {
                    tokens.next()
                } else {
                    Some(spec.to_string())
                };

                if let Some(spec) = forward_spec {
                    port_forwards.push(parse_port_forward_spec(&spec)?);
                } else {
                    anyhow::bail!("Missing port forward format");
                }
            }

            for a in ALLOWED_ARGS {
                if arg == *a {
                    args.push(arg);
                    if let Some(next) = tokens.next() {
                        args.push(next);
                    }
                    continue 'outer;
                } else if arg.starts_with(a) {
                    args.push(arg);
                    continue 'outer;
                }
            }
            if arg.starts_with("-") || hostname.is_some() {
                anyhow::bail!("unsupported argument: {:?}", arg);
            }
            let mut input = &arg as &str;
            // Destination might be: username1@username2@ip2@ip1
            if let Some((u, rest)) = input.rsplit_once('@') {
                input = rest;
                username = Some(u.to_string());
            }

            // Handle port parsing, accounting for IPv6 addresses
            // IPv6 addresses can be: 2001:db8::1 or [2001:db8::1]:22
            if input.starts_with('[') {
                if let Some((rest, p)) = input.rsplit_once("]:") {
                    input = rest.trim_prefix('[');
                    port = p.parse().ok();
                } else if input.ends_with(']') {
                    input = input.trim_prefix('[').trim_suffix(']');
                }
            } else if let Some((rest, p)) = input.rsplit_once(':')
                && !rest.contains(":")
            {
                input = rest;
                port = p.parse().ok();
            }

            hostname = Some(input.to_string())
        }

        let Some(hostname) = hostname else {
            anyhow::bail!("missing hostname");
        };

        let port_forwards = match port_forwards.len() {
            0 => None,
            _ => Some(port_forwards),
        };

        Ok(Self {
            host: hostname.into(),
            username,
            port,
            port_forwards,
            args: Some(args),
            password: None,
            nickname: None,
            upload_binary_over_ssh: false,
            connection_timeout: None,
        })
    }

    /// Arguments identifying the remote for `ssh`, which must come after all other options.
    ///
    /// The username is passed via `-l` and the host after `--` so that neither is parsed as
    /// an option when it begins with `-`.
    fn ssh_destination_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(username) = &self.username {
            args.push("-l".to_string());
            args.push(username.clone());
        }
        args.push("--".to_string());
        args.push(self.host.to_string());
        args
    }

    pub fn additional_args_for_scp(&self) -> Vec<String> {
        self.args.iter().flatten().cloned().collect::<Vec<String>>()
    }

    pub fn additional_args(&self) -> Vec<String> {
        let mut args = self.additional_args_for_scp();

        if let Some(timeout) = self.connection_timeout {
            args.extend(["-o".to_string(), format!("ConnectTimeout={}", timeout)]);
        }

        if let Some(port) = self.port {
            args.push("-p".to_string());
            args.push(port.to_string());
        }

        if let Some(forwards) = &self.port_forwards {
            args.extend(forwards.iter().map(|pf| {
                let local_host = match &pf.local_host {
                    Some(host) => host,
                    None => "localhost",
                };
                let remote_host = match &pf.remote_host {
                    Some(host) => host,
                    None => "localhost",
                };

                format!(
                    "-L{}:{}:{}:{}",
                    bracket_ipv6(local_host),
                    pf.local_port,
                    bracket_ipv6(remote_host),
                    pf.remote_port
                )
            }));
        }

        args
    }

    fn scp_destination(&self) -> String {
        if let Some(username) = &self.username {
            format!("{}@{}", username, self.host.to_bracketed_string())
        } else {
            self.host.to_string()
        }
    }

    pub fn connection_string(&self) -> String {
        let host = if let Some(port) = &self.port {
            format!("{}:{}", self.host.to_bracketed_string(), port)
        } else {
            self.host.to_string()
        };

        if let Some(username) = &self.username {
            format!("{}@{}", username, host)
        } else {
            host
        }
    }
}

fn build_command_posix(
    input_program: Option<String>,
    input_args: &[String],
    input_env: &HashMap<String, String>,
    working_dir: Option<String>,
    port_forward: Option<(u16, String, u16)>,
    ssh_env: HashMap<String, String>,
    ssh_path_style: PathStyle,
    ssh_shell: &str,
    ssh_shell_kind: ShellKind,
    ssh_options: Vec<String>,
    ssh_destination_args: Vec<String>,
    interactive: Interactive,
) -> Result<CommandTemplate> {
    let mut exec = posix_working_dir_prefix(working_dir, ssh_path_style, ssh_shell_kind)?;
    write!(exec, "exec env ")?;

    for (k, v) in input_env.iter() {
        let assignment = format!("{k}={v}");
        let assignment = ssh_shell_kind
            .try_quote(&assignment)
            .context("shell quoting")?;
        write!(exec, "{assignment} ")?;
    }

    if let Some(input_program) = input_program {
        write!(
            exec,
            "{}",
            ssh_shell_kind
                .try_quote_prefix_aware(&input_program)
                .context("shell quoting")?
        )?;
        for arg in input_args {
            let arg = ssh_shell_kind.try_quote(&arg).context("shell quoting")?;
            write!(exec, " {arg}")?;
        }
    } else {
        write!(exec, "{ssh_shell} -l")?;
    };

    Ok(ssh_command_template(
        ssh_options,
        port_forward,
        interactive,
        ssh_destination_args,
        exec,
        ssh_env,
    ))
}

fn posix_working_dir_prefix(
    working_dir: Option<String>,
    ssh_path_style: PathStyle,
    ssh_shell_kind: ShellKind,
) -> Result<String> {
    let mut exec = String::new();
    if let Some(working_dir) = working_dir {
        let working_dir = RemotePathBuf::new(working_dir, ssh_path_style).to_string();

        // For paths starting with ~/, we need $HOME to expand, but the remainder
        // must be properly quoted to prevent command injection.
        // Pattern: cd "$HOME"/'quoted/remainder' - $HOME expands, rest is single-quoted
        const TILDE_PREFIX: &str = "~/";
        if working_dir.starts_with(TILDE_PREFIX) {
            let remainder = working_dir.trim_start_matches(TILDE_PREFIX);
            write!(
                exec,
                "cd {} {} ",
                home_relative_path(ssh_shell_kind, (!remainder.is_empty()).then_some(remainder))?,
                ssh_shell_kind.sequential_and_commands_separator()
            )?;
        } else {
            let quoted_dir = ssh_shell_kind
                .try_quote(&working_dir)
                .context("shell quoting")?;
            write!(
                exec,
                "cd {quoted_dir} {} ",
                ssh_shell_kind.sequential_and_commands_separator()
            )?;
        }
    } else {
        write!(
            exec,
            "cd {} ",
            ssh_shell_kind.sequential_and_commands_separator()
        )?;
    };
    Ok(exec)
}

fn ssh_command_template(
    ssh_options: Vec<String>,
    port_forward: Option<(u16, String, u16)>,
    interactive: Interactive,
    ssh_destination_args: Vec<String>,
    exec: String,
    ssh_env: HashMap<String, String>,
) -> CommandTemplate {
    let mut args = Vec::new();
    args.extend(ssh_options);

    if let Some((local_port, host, remote_port)) = port_forward {
        args.push("-L".into());
        args.push(format!(
            "{}:{}:{}",
            local_port,
            bracket_ipv6(&host),
            remote_port
        ));
    }

    // LogLevel=ERROR suppresses the "Connection to ... closed." message while
    // preserving SSH errors.
    args.extend(["-o".into(), "LogLevel=ERROR".into()]);
    match interactive {
        // -t forces pseudo-TTY allocation (for interactive use)
        Interactive::Yes => args.push("-t".into()),
        // -T disables pseudo-TTY allocation (for non-interactive piped stdio)
        Interactive::No => args.push("-T".into()),
    }
    // The destination must come after all options but before the command
    args.extend(ssh_destination_args);
    args.push(exec);

    CommandTemplate {
        program: "ssh".into(),
        args,
        env: ssh_env,
    }
}

fn build_command_windows(
    input_program: Option<String>,
    input_args: &[String],
    _input_env: &HashMap<String, String>,
    working_dir: Option<String>,
    port_forward: Option<(u16, String, u16)>,
    ssh_env: HashMap<String, String>,
    ssh_path_style: PathStyle,
    ssh_shell: &str,
    _ssh_shell_kind: ShellKind,
    ssh_options: Vec<String>,
    ssh_destination_args: Vec<String>,
    interactive: Interactive,
) -> Result<CommandTemplate> {
    use base64::Engine as _;
    use std::fmt::Write as _;

    let mut exec = String::new();
    let shell_kind = ShellKind::PowerShell;

    if let Some(working_dir) = working_dir {
        let working_dir = RemotePathBuf::new(working_dir, ssh_path_style).to_string();

        write!(
            exec,
            "Set-Location -Path {} {} ",
            shell_kind
                .try_quote(&working_dir)
                .context("shell quoting")?,
            shell_kind.sequential_and_commands_separator()
        )?;
    }

    // Windows OpenSSH has an 8K character limit for command lines. Sending a lot of environment variables easily puts us over the limit.
    // Until we have a better solution for this, we just won't set environment variables for now.
    // for (k, v) in input_env.iter() {
    //     write!(
    //         exec,
    //         "$env:{}={} {} ",
    //         k,
    //         shell_kind.try_quote(v).context("shell quoting")?,
    //         shell_kind.sequential_and_commands_separator()
    //     )?;
    // }

    if let Some(input_program) = input_program {
        write!(
            exec,
            "{}",
            shell_kind
                .try_quote_prefix_aware(&shell_kind.prepend_command_prefix(&input_program))
                .context("shell quoting")?
        )?;
        for arg in input_args {
            let arg = shell_kind.try_quote(arg).context("shell quoting")?;
            write!(exec, " {arg}")?;
        }
    } else {
        // Launch an interactive shell session
        write!(exec, "{ssh_shell}")?;
    };

    let mut args = Vec::new();
    args.extend(ssh_options);

    if let Some((local_port, host, remote_port)) = port_forward {
        args.push("-L".into());
        args.push(format!(
            "{}:{}:{}",
            local_port,
            bracket_ipv6(&host),
            remote_port
        ));
    }

    // LogLevel=ERROR suppresses the "Connection to ... closed." message while
    // preserving SSH errors.
    args.extend(["-o".into(), "LogLevel=ERROR".into()]);
    match interactive {
        // -t forces pseudo-TTY allocation (for interactive use)
        Interactive::Yes => args.push("-t".into()),
        // -T disables pseudo-TTY allocation (for non-interactive piped stdio)
        Interactive::No => args.push("-T".into()),
    }

    // The destination must come after all options but before the command
    args.extend(ssh_destination_args);

    // Windows OpenSSH server incorrectly escapes the command string when the PTY is used.
    // The simplest way to work around this is to use a base64 encoded command, which doesn't require escaping.
    let utf16_bytes: Vec<u16> = exec.encode_utf16().collect();
    let byte_slice: Vec<u8> = utf16_bytes.iter().flat_map(|&u| u.to_le_bytes()).collect();
    let base64_encoded = base64::engine::general_purpose::STANDARD.encode(&byte_slice);

    // Windows OpenSSH server automatically quotes the command for `ssh -T` (non-PTY),
    // but leaves it unquoted for `ssh -t` (PTY).
    // Related issue: https://github.com/PowerShell/Win32-OpenSSH/issues/2478
    match interactive {
        Interactive::Yes => args.push(format!("\"powershell.exe -E {}\"", base64_encoded)),
        Interactive::No => args.push(format!("powershell.exe -E {}", base64_encoded)),
    }

    Ok(CommandTemplate {
        program: "ssh".into(),
        args,
        env: ssh_env,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn test_upload_directory_through_shell() -> Result<()> {
        let source = tempfile::tempdir()?;
        std::fs::write(source.path().join("extension.toml"), "id = \"glua\"\n")?;
        std::fs::create_dir_all(source.path().join("languages/glua"))?;
        std::fs::write(
            source.path().join("languages/glua/config.toml"),
            "name = \"GLua\"\n",
        )?;
        let destination = tempfile::tempdir()?;
        let destination_path = destination.path().join("uploads/glua-1");

        // Runs the same script as an SSH upload, but in a local shell.
        let script = format!(
            "mkdir -p {dest} && tar -xf - -C {dest}",
            dest = quote_posix(&destination_path.to_string_lossy())?
        );
        let mut command = util::command::new_command("sh");
        command
            .args(["-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        smol::block_on(upload_directory_through_shell(command, source.path()))?;

        assert_eq!(
            std::fs::read_to_string(destination_path.join("extension.toml"))?,
            "id = \"glua\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(destination_path.join("languages/glua/config.toml"))?,
            "name = \"GLua\"\n"
        );
        Ok(())
    }

    #[test]
    fn test_quote_posix() -> Result<()> {
        assert_eq!(quote_posix("plain/path")?, "plain/path");
        assert_eq!(quote_posix("with space/x")?, "'with space/x'");
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn test_build_stdio_command() -> Result<()> {
        let mut connection = SshRemoteConnection {
            socket: SshSocket {
                connection_options: SshConnectionOptions {
                    host: SshConnectionHost::from("host"),
                    username: Some(String::from("user")),
                    port: Some(2222),
                    ..SshConnectionOptions::default()
                },
                socket_path: PathBuf::from("/tmp/zed-test.sock"),
                envs: HashMap::from_iter([(
                    String::from("SSH_ASKPASS_REQUIRE"),
                    String::from("force"),
                )]),
            },
            master_process: Mutex::new(None),
            killed: AtomicBool::new(false),
            remote_binary_path: None,
            ssh_platform: RemotePlatform {
                os: RemoteOs::Linux,
                arch: RemoteArch::X86_64,
            },
            ssh_os_version: None,
            ssh_path_style: PathStyle::Unix,
            ssh_shell: String::from("/bin/bash"),
            ssh_shell_kind: ShellKind::Posix,
            ssh_default_system_shell: String::from("/bin/sh"),
            ssh_home_dir: None,
            _temp_dir: TempDir::new()?,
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
        for (home_dir, working_dir, shell_kind, expected_exec) in [
            (
                None,
                Some("~/project"),
                ShellKind::Posix,
                "cd \"$HOME\"/project && exec \"$HOME\"/'.local/share/zed/remote server' exec",
            ),
            (
                None,
                Some("/srv/project!"),
                ShellKind::Tcsh,
                "cd '/srv/project'\\! && exec \"$HOME\"/'.local/share/zed/remote server' exec",
            ),
            (
                Some("/home/user/"),
                Some("~/project"),
                ShellKind::Posix,
                "cd \"$HOME\"/project && exec '/home/user/.local/share/zed/remote server' exec",
            ),
            (
                Some("/home/bang!user"),
                Some("/srv/project!"),
                ShellKind::Tcsh,
                "cd '/srv/project'\\! && exec '/home/bang'\\!'user/.local/share/zed/remote server' exec",
            ),
            (
                Some("/home/user/"),
                Some("/srv/project 'x'"),
                ShellKind::Fish,
                "cd \"/srv/project 'x'\" && exec '/home/user/.local/share/zed/remote server' exec",
            ),
            (
                Some("/home/user/"),
                Some("/srv/project"),
                ShellKind::Nushell,
                "cd /srv/project ; exec '/home/user/.local/share/zed/remote server' exec",
            ),
            (
                None,
                Some("~/project 'x'"),
                ShellKind::Nushell,
                "cd ($env.HOME | path join \"project 'x'\") ; exec ($env.HOME | path join '.local/share/zed/remote server') exec",
            ),
            (
                None,
                Some("~/"),
                ShellKind::Nushell,
                "cd $env.HOME ; exec ($env.HOME | path join '.local/share/zed/remote server') exec",
            ),
            (
                Some("/home/a^b"),
                Some("/srv/O'Brien $x"),
                ShellKind::Nushell,
                "cd \"/srv/O'Brien $x\" ; exec '/home/a^b/.local/share/zed/remote server' exec",
            ),
            (
                Some("/home/user/"),
                None,
                ShellKind::Posix,
                "cd && exec '/home/user/.local/share/zed/remote server' exec",
            ),
        ] {
            connection.ssh_home_dir = home_dir.map(String::from);
            connection.ssh_shell_kind = shell_kind;
            let expected_payload = command(valid_env.clone(), None).encode()?;
            let mut env = valid_env.clone();
            env.insert(String::from("NAME\0NUL"), String::from("dropped"));
            let (template, payload) = connection.build_stdio_command(command(env, working_dir))?;
            assert_eq!(template.program, "ssh");
            assert_eq!(
                template.args,
                [
                    "-p",
                    "2222",
                    "-o",
                    "ControlMaster=no",
                    "-o",
                    "ControlPath=/tmp/zed-test.sock",
                    "-o",
                    "LogLevel=ERROR",
                    "-T",
                    "-l",
                    "user",
                    "--",
                    "host",
                    expected_exec,
                ]
            );
            assert_eq!(template.env, connection.socket.envs);
            assert_eq!(payload, expected_payload);
        }

        connection.ssh_home_dir = Some(String::from("/home/user"));
        connection.ssh_shell_kind = ShellKind::Posix;
        let template = connection.build_staged_command(
            Some(String::from("~/work dir")),
            "/home/user/.local/share/zed/server_state/id 1/exec.sock",
            "0123abcd",
            Interactive::Yes,
        )?;
        assert_eq!(template.program, "ssh");
        assert_eq!(
            template.args,
            [
                "-p",
                "2222",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=/tmp/zed-test.sock",
                "-o",
                "LogLevel=ERROR",
                "-t",
                "-l",
                "user",
                "--",
                "host",
                "cd \"$HOME\"/'work dir' && exec '/home/user/.local/share/zed/remote server' exec --socket '/home/user/.local/share/zed/server_state/id 1/exec.sock' --token 0123abcd",
            ]
        );
        assert_eq!(template.env, connection.socket.envs);

        connection.ssh_platform.os = RemoteOs::Windows;
        connection.ssh_path_style = PathStyle::Windows;
        let command = RemoteCommand {
            program: String::from("agent"),
            args: vec![String::from("--acp")],
            env: HashMap::from_iter([(String::from("API_KEY"), String::from("agent-secret"))]),
            working_dir: Some(String::from(r"C:\project")),
        };
        let expected = connection.build_command(
            Some(command.program.clone()),
            &command.args,
            &HashMap::default(),
            command.working_dir.clone(),
            None,
            Interactive::No,
        )?;
        let (template, payload) = connection.build_stdio_command(command)?;
        assert_eq!(template.program, expected.program);
        assert_eq!(template.args, expected.args);
        assert_eq!(template.env, expected.env);
        assert_eq!(payload, Vec::<u8>::new());
        Ok(())
    }

    #[test]
    fn probe_returns_parseable_environment() -> Result<()> {
        #[cfg(windows)]
        {
            use base64::Engine as _;

            for powershell in [
                PathBuf::from("powershell.exe"),
                #[cfg(target_arch = "x86_64")]
                PathBuf::from(std::env::var("SystemRoot")?)
                    // The 32-bit PowerShell on 64-bit Windows
                    .join("SysWOW64/WindowsPowerShell/v1.0/powershell.exe"),
            ] {
                for language_mode in ["FullLanguage", "ConstrainedLanguage"] {
                    let script = format!(
                        "$ExecutionContext.SessionState.LanguageMode = '{language_mode}'; {}",
                        RemoteEnvironment::windows_script()
                    );
                    let encoded_script = base64::engine::general_purpose::STANDARD.encode(
                        script
                            .encode_utf16()
                            .flat_map(u16::to_le_bytes)
                            .collect::<Vec<_>>(),
                    );
                    let output = smol::block_on(
                        util::command::new_command(&powershell)
                            .args(["-E", &encoded_script])
                            .output(),
                    )?;
                    assert!(
                        output.status.success(),
                        "{} ({language_mode}): {}",
                        powershell.display(),
                        String::from_utf8_lossy(&output.stderr)
                    );

                    let environment =
                        RemoteEnvironment::parse_windows(&String::from_utf8_lossy(&output.stdout))?;
                    assert_eq!(environment.platform.os, RemoteOs::Windows);
                    assert_eq!(environment.platform.arch.as_str(), std::env::consts::ARCH);
                    assert!(!environment.shell.is_empty());
                    assert!(environment.os_version.is_some());
                }
            }
        }

        #[cfg(unix)]
        {
            let socket = smol::block_on(SshSocket::new(
                SshConnectionOptions::default(),
                PathBuf::from("/tmp/zed-test.sock"),
            ))?;
            let command = socket.environment_posix_command();
            let remote_command = command
                .get_args()
                .last()
                .context("Missing remote command")?;
            let mut shells = vec![(PathBuf::from("/bin/sh"), &["-c"][..])];
            if let Ok(powershell) = which::which("pwsh") {
                shells.push((powershell, &["-NoProfile", "-NonInteractive", "-Command"]));
            }
            for (shell, args) in shells {
                let mut command = util::command::new_command(&shell);
                command
                    .args(args)
                    .arg(remote_command)
                    .env("SHELL", "/usr/bin/pwsh")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let output = smol::block_on(command_output(
                    command,
                    Some(RemoteEnvironment::posix_script().as_bytes()),
                ))?;
                let environment = RemoteEnvironment::parse_posix(&output)?;
                assert_eq!(environment.shell, "/usr/bin/pwsh");
                assert_eq!(environment.platform.arch.as_str(), std::env::consts::ARCH);
                assert!(environment.os_version.is_some());
            }
            assert_eq!(remote_command, "cd; sh -s");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn command_output_drains_output_while_writing_input() -> Result<()> {
        let input = vec![b'x'; 1024 * 1024];
        let mut command = util::command::new_command("/bin/sh");
        command
            .args(["-c", "head -c 1048576 /dev/zero; cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = smol::block_on(command_output(command, Some(&input)))?;
        let mut expected = vec![0; 1024 * 1024];
        expected.extend_from_slice(&input);
        assert_eq!(output.as_bytes(), expected);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn command_output_preserves_stderr_when_input_fails() -> Result<()> {
        let input = vec![b'x'; 1024 * 1024];
        let mut command = util::command::new_command("/bin/sh");
        command
            .args(["-c", "exec 0<&-; printf 'probe failed' >&2; exit 7"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let expected = format!("failed to run command {command:?}: probe failed");
        let error = smol::block_on(command_output(command, Some(&input))).unwrap_err();
        assert_eq!(error.to_string(), expected);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn environment_posix_probe_retries_when_stdin_is_consumed() -> Result<()> {
        let socket = smol::block_on(SshSocket::new(
            SshConnectionOptions::default(),
            PathBuf::from("/tmp/zed-test.sock"),
        ))?;
        let script = RemoteEnvironment::posix_script();
        let stdin_command = stdin_consuming_remote_shell(&socket.environment_posix_command())?;
        let argument_command =
            stdin_consuming_remote_shell(&socket.environment_posix_argument_command(&script))?;
        let environment = smol::block_on(probe_environment_posix(
            stdin_command,
            move || argument_command,
            &script,
        ))?;
        assert_eq!(environment.shell, "/bin/bash");
        assert_eq!(environment.platform.arch.as_str(), std::env::consts::ARCH);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn version_query_failure_does_not_abort_probe() -> Result<()> {
        let command = if cfg!(target_os = "macos") {
            "sw_vers"
        } else {
            "cat"
        };
        let script = format!(
            "{command}() {{ return 7; }}; {}",
            RemoteEnvironment::posix_script()
        );
        let output = smol::block_on(
            util::command::new_command("/bin/bash")
                .args(["--posix", "-e", "-c", &script])
                .output(),
        )?;
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let environment = RemoteEnvironment::parse_posix(std::str::from_utf8(&output.stdout)?)?;
        assert_eq!(environment.os_version, None);
        Ok(())
    }

    #[test]
    fn parses_posix_environment_output() -> Result<()> {
        for (shell, platform, version, expected_os, expected_arch, expected_version) in [
            (
                "/usr/bin/fish",
                "Linux x86_64",
                "NAME=\"Ubuntu\"\nID=ubuntu\nVERSION_ID=\"24.04\"\n",
                RemoteOs::Linux,
                RemoteArch::X86_64,
                "ubuntu 24.04",
            ),
            (
                "/bin/zsh",
                "Darwin arm64",
                "15.6.1\n",
                RemoteOs::MacOs,
                RemoteArch::Aarch64,
                "15.6.1",
            ),
        ] {
            let output = [
                "Welcome\nShell startup output\n",
                shell,
                platform,
                version,
                "0",
            ]
            .join("\0");
            let environment = RemoteEnvironment::parse_posix(&output)?;

            assert_eq!(environment.shell, shell);
            assert_eq!(environment.platform.os, expected_os);
            assert_eq!(environment.platform.arch, expected_arch);
            assert_eq!(environment.os_version.as_deref(), Some(expected_version));
        }
        Ok(())
    }

    #[test]
    fn parses_windows_environment_output() -> Result<()> {
        for (shell, architecture, raw_version, expected_arch, expected_version) in [
            (
                "powershell.exe",
                "AMD64",
                "\r\nMicrosoft Windows [Version 10.0.19045.5011]\r\n",
                RemoteArch::X86_64,
                "10.0.19045",
            ),
            (
                "pwsh.exe",
                "ARM64",
                "\r\nMicrosoft Windows [Version 10.0.26100.2033]\r\n",
                RemoteArch::Aarch64,
                "10.0.26100",
            ),
        ] {
            let output = [
                "Shell startup output\r\n",
                shell,
                architecture,
                raw_version,
                "0",
            ]
            .join("\0");
            let environment = RemoteEnvironment::parse_windows(&output)?;

            assert_eq!(environment.shell, shell);
            assert_eq!(environment.platform.os, RemoteOs::Windows);
            assert_eq!(environment.platform.arch, expected_arch);
            assert_eq!(environment.os_version.as_deref(), Some(expected_version));
        }
        Ok(())
    }

    #[test]
    fn uses_default_shell_when_shell_is_empty() -> Result<()> {
        let output = [
            "",
            "",
            "Linux x86_64",
            "ID=ubuntu\nVERSION_ID=\"24.04\"\n",
            "0",
        ]
        .join("\0");
        assert_eq!(RemoteEnvironment::parse_posix(&output)?.shell, "sh");

        let output = [
            "",
            "",
            "AMD64",
            "Microsoft Windows [Version 10.0.19045.5011]",
            "0",
        ]
        .join("\0");
        assert_eq!(RemoteEnvironment::parse_windows(&output)?.shell, "cmd.exe");
        Ok(())
    }

    #[test]
    fn server_binary_must_print_its_version() {
        assert!(server_binary_responded(Ok("1.2.3\n".into())));
        assert!(server_binary_responded(Ok("0123abc\n".into())));
        assert!(!server_binary_responded(Ok(String::new())));
        assert!(!server_binary_responded(Ok("\n".into())));
        assert!(!server_binary_responded(Err(anyhow!("exit status 127"))));
    }

    #[test]
    fn rejects_output_without_environment_fields() {
        assert!(RemoteEnvironment::parse_posix("shell startup output\n").is_err());
        assert!(RemoteEnvironment::parse_windows("shell startup output\r\n").is_err());
    }

    #[test]
    fn rejects_unsupported_windows_architecture() {
        let output = [
            "",
            "cmd.exe",
            "x86",
            "Microsoft Windows [Version 10.0.19045.5011]",
            "0",
        ]
        .join("\0");
        assert!(RemoteEnvironment::parse_windows(&output).is_err());
    }

    #[test]
    fn ignores_os_version_when_query_fails() -> Result<()> {
        for (environment, expected_shell, expected_os) in [
            (
                RemoteEnvironment::parse_posix(
                    &[
                        "",
                        "/bin/sh",
                        "Linux x86_64",
                        "ID=ubuntu\nVERSION_ID=\"24.04\"\n",
                        "1",
                    ]
                    .join("\0"),
                )?,
                "/bin/sh",
                RemoteOs::Linux,
            ),
            (
                RemoteEnvironment::parse_windows(
                    &[
                        "",
                        "powershell.exe",
                        "AMD64",
                        "Microsoft Windows [Version 10.0.19045.5011]",
                        "1",
                    ]
                    .join("\0"),
                )?,
                "powershell.exe",
                RemoteOs::Windows,
            ),
        ] {
            assert_eq!(environment.shell, expected_shell);
            assert_eq!(environment.platform.os, expected_os);
            assert_eq!(environment.platform.arch, RemoteArch::X86_64);
            assert_eq!(environment.os_version, None);
        }
        Ok(())
    }

    #[test]
    fn test_build_command() -> Result<()> {
        let mut input_env = HashMap::default();
        input_env.insert("INPUT_VA".to_string(), "val".to_string());
        let mut env = HashMap::default();
        env.insert("SSH_VAR".to_string(), "ssh-val".to_string());

        // Test non-interactive command (interactive=false should use -T)
        let command = build_command_posix(
            Some("remote_program".to_string()),
            &["arg1".to_string(), "arg2".to_string()],
            &input_env,
            Some("~/work".to_string()),
            None,
            env.clone(),
            PathStyle::Unix,
            "/bin/bash",
            ShellKind::Posix,
            vec!["-o".to_string(), "ControlMaster=auto".to_string()],
            vec![
                "-l".to_string(),
                "user".to_string(),
                "--".to_string(),
                "host".to_string(),
            ],
            Interactive::No,
        )?;
        assert_eq!(command.program, "ssh");
        // Should contain -T for non-interactive
        assert!(command.args.iter().any(|arg| arg == "-T"));
        assert!(!command.args.iter().any(|arg| arg == "-t"));

        // Test interactive command (interactive=true should use -t)
        let command = build_command_posix(
            Some("remote_program".to_string()),
            &["arg1".to_string(), "arg2".to_string()],
            &input_env,
            Some("~/work".to_string()),
            None,
            env.clone(),
            PathStyle::Unix,
            "/bin/fish",
            ShellKind::Fish,
            vec!["-p".to_string(), "2222".to_string()],
            vec![
                "-l".to_string(),
                "user".to_string(),
                "--".to_string(),
                "host".to_string(),
            ],
            Interactive::Yes,
        )?;

        assert_eq!(command.program, "ssh");
        assert_eq!(
            command.args.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "-p",
                "2222",
                "-o",
                "LogLevel=ERROR",
                "-t",
                "-l",
                "user",
                "--",
                "host",
                "cd \"$HOME\"/work && exec env 'INPUT_VA=val' remote_program arg1 arg2"
            ]
        );
        assert_eq!(command.env, env);

        let mut input_env = HashMap::default();
        input_env.insert("INPUT_VA".to_string(), "val".to_string());
        let mut env = HashMap::default();
        env.insert("SSH_VAR".to_string(), "ssh-val".to_string());

        let command = build_command_posix(
            None,
            &[],
            &input_env,
            None,
            Some((1, "foo".to_owned(), 2)),
            env.clone(),
            PathStyle::Unix,
            "/bin/fish",
            ShellKind::Fish,
            vec!["-p".to_string(), "2222".to_string()],
            vec![
                "-l".to_string(),
                "user".to_string(),
                "--".to_string(),
                "host".to_string(),
            ],
            Interactive::Yes,
        )?;

        assert_eq!(command.program, "ssh");
        assert_eq!(
            command.args.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "-p",
                "2222",
                "-L",
                "1:foo:2",
                "-o",
                "LogLevel=ERROR",
                "-t",
                "-l",
                "user",
                "--",
                "host",
                "cd && exec env 'INPUT_VA=val' /bin/fish -l"
            ]
        );
        assert_eq!(command.env, env);

        Ok(())
    }

    #[test]
    fn test_build_command_windows() -> Result<()> {
        use base64::Engine as _;

        let encode_utf16_base64 = |script: &str| {
            let utf16_bytes: Vec<u16> = script.encode_utf16().collect();
            let byte_slice: Vec<u8> = utf16_bytes.iter().flat_map(|&u| u.to_le_bytes()).collect();
            base64::engine::general_purpose::STANDARD.encode(&byte_slice)
        };

        let mut input_env = HashMap::default();
        input_env.insert("INPUT_VAR".to_string(), "val".to_string());
        let mut env = HashMap::default();
        env.insert("SSH_VAR".to_string(), "ssh-val".to_string());

        // Non-interactive command (Interactive::No should use -T and keep the command unquoted,
        // because Windows OpenSSH already quotes the command in non-PTY mode)
        let command = build_command_windows(
            Some("remote_program".to_string()),
            &["arg1".to_string(), "arg2".to_string()],
            &input_env,
            Some(r"C:\work".to_string()),
            None,
            env.clone(),
            PathStyle::Windows,
            "nu.exe",
            ShellKind::Nushell,
            vec!["-p".to_string(), "2222".to_string()],
            vec![
                "-l".to_string(),
                "user".to_string(),
                "--".to_string(),
                "host".to_string(),
            ],
            Interactive::No,
        )?;

        let expected_non_interactive_exec = format!(
            "powershell.exe -E {}",
            encode_utf16_base64(r"Set-Location -Path C:\work ; &remote_program arg1 arg2")
        );
        assert_eq!(command.program, "ssh");
        assert_eq!(
            command.args.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "-p",
                "2222",
                "-o",
                "LogLevel=ERROR",
                "-T",
                "-l",
                "user",
                "--",
                "host",
                &expected_non_interactive_exec,
            ]
        );
        assert_eq!(command.env, env);

        // Interactive command (Interactive::Yes should use -t and wrap the command in quotes,
        // because Windows OpenSSH concatenates the command unquoted in PTY mode)
        let command = build_command_windows(
            None,
            &[],
            &input_env,
            Some(r"D:\code\test_python".to_string()),
            Some((1, "foo".to_owned(), 2)),
            env.clone(),
            PathStyle::Windows,
            "nu.exe",
            ShellKind::Nushell,
            vec!["-p".to_string(), "2222".to_string()],
            vec![
                "-l".to_string(),
                "user".to_string(),
                "--".to_string(),
                "host".to_string(),
            ],
            Interactive::Yes,
        )?;

        let expected_interactive_exec = format!(
            "\"powershell.exe -E {}\"",
            encode_utf16_base64(r"Set-Location -Path D:\code\test_python ; nu.exe")
        );
        assert_eq!(command.program, "ssh");
        assert_eq!(
            command.args.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "-p",
                "2222",
                "-L",
                "1:foo:2",
                "-o",
                "LogLevel=ERROR",
                "-t",
                "-l",
                "user",
                "--",
                "host",
                &expected_interactive_exec,
            ]
        );
        assert_eq!(command.env, env);

        Ok(())
    }

    #[test]
    fn test_build_command_quotes_env_assignment() -> Result<()> {
        let mut input_env = HashMap::default();
        input_env.insert("ZED$(echo foo)".to_string(), "value".to_string());

        let command = build_command_posix(
            Some("remote_program".to_string()),
            &[],
            &input_env,
            None,
            None,
            HashMap::default(),
            PathStyle::Unix,
            "/bin/bash",
            ShellKind::Posix,
            vec![],
            vec![
                "-l".to_string(),
                "user".to_string(),
                "--".to_string(),
                "host".to_string(),
            ],
            Interactive::No,
        )?;

        let remote_command = command
            .args
            .last()
            .context("missing remote command argument")?;
        assert!(
            remote_command.contains("exec env 'ZED$(echo foo)=value' remote_program"),
            "expected env assignment to be quoted, got: {remote_command}"
        );

        Ok(())
    }

    #[test]
    fn test_sftp_put_command_quotes_paths() {
        assert_eq!(
            sftp_put_command(
                "/tmp/Zed Repro/remote_server",
                ".zed_server/downloaded server",
            ),
            "put \"/tmp/Zed Repro/remote_server\" \".zed_server/downloaded server\"\n"
        );
    }

    #[test]
    fn test_sftp_put_command_escapes_quotes_in_paths() {
        assert_eq!(
            sftp_put_command(
                r#"/tmp/Zed "Nightly"/remote_server"#,
                ".zed_server/remote_server",
            ),
            "put \"/tmp/Zed \\\"Nightly\\\"/remote_server\" \".zed_server/remote_server\"\n"
        );
    }

    #[test]
    fn test_sftp_put_command_doubles_trailing_destination_backslash_before_closing_quote() {
        assert_eq!(
            sftp_put_command("/tmp/remote_server", r"C:\zed server\"),
            "put \"/tmp/remote_server\" \"C:\\\\zed server\\\\\"\n"
        );
    }

    #[test]
    fn test_sftp_put_command_doubles_source_backslashes_for_posix_glob() {
        assert_eq!(
            sftp_put_command(
                r"/tmp/zed\server/remote_server",
                ".zed_server/remote_server",
            ),
            "put \"/tmp/zed\\\\server/remote_server\" \".zed_server/remote_server\"\n"
        );
    }

    #[test]
    fn test_sftp_put_command_doubles_windows_source_backslashes_on_all_platforms() {
        assert_eq!(
            sftp_put_command(
                r"C:\Users\Smit\Zed Repro\remote_server",
                ".zed_server/remote_server",
            ),
            "put \"C:\\\\Users\\\\Smit\\\\Zed Repro\\\\remote_server\" \".zed_server/remote_server\"\n"
        );
    }

    #[test]
    fn scp_args_exclude_port_forward_flags() {
        let options = SshConnectionOptions {
            host: "example.com".into(),
            args: Some(vec![
                "-p".to_string(),
                "2222".to_string(),
                "-o".to_string(),
                "StrictHostKeyChecking=no".to_string(),
            ]),
            port_forwards: Some(vec![SshPortForwardOption {
                local_host: Some("127.0.0.1".to_string()),
                local_port: 8080,
                remote_host: Some("127.0.0.1".to_string()),
                remote_port: 80,
            }]),
            ..Default::default()
        };

        let ssh_args = options.additional_args();
        assert!(
            ssh_args.iter().any(|arg| arg.starts_with("-L")),
            "expected ssh args to include port-forward: {ssh_args:?}"
        );

        let scp_args = options.additional_args_for_scp();
        assert_eq!(
            scp_args,
            vec![
                "-p".to_string(),
                "2222".to_string(),
                "-o".to_string(),
                "StrictHostKeyChecking=no".to_string(),
            ]
        );
    }

    #[test]
    fn test_host_parsing() -> Result<()> {
        let opts = SshConnectionOptions::parse_command_line("user@2001:db8::1")?;
        assert_eq!(opts.host, "2001:db8::1".into());
        assert_eq!(opts.username, Some("user".to_string()));
        assert_eq!(opts.port, None);

        let opts = SshConnectionOptions::parse_command_line("user@[2001:db8::1]:2222")?;
        assert_eq!(opts.host, "2001:db8::1".into());
        assert_eq!(opts.username, Some("user".to_string()));
        assert_eq!(opts.port, Some(2222));

        let opts = SshConnectionOptions::parse_command_line("user@[2001:db8::1]")?;
        assert_eq!(opts.host, "2001:db8::1".into());
        assert_eq!(opts.username, Some("user".to_string()));
        assert_eq!(opts.port, None);

        let opts = SshConnectionOptions::parse_command_line("2001:db8::1")?;
        assert_eq!(opts.host, "2001:db8::1".into());
        assert_eq!(opts.username, None);
        assert_eq!(opts.port, None);

        let opts = SshConnectionOptions::parse_command_line("[2001:db8::1]:2222")?;
        assert_eq!(opts.host, "2001:db8::1".into());
        assert_eq!(opts.username, None);
        assert_eq!(opts.port, Some(2222));

        let opts = SshConnectionOptions::parse_command_line("user@example.com:2222")?;
        assert_eq!(opts.host, "example.com".into());
        assert_eq!(opts.username, Some("user".to_string()));
        assert_eq!(opts.port, Some(2222));

        let opts = SshConnectionOptions::parse_command_line("user@192.168.1.1:2222")?;
        assert_eq!(opts.host, "192.168.1.1".into());
        assert_eq!(opts.username, Some("user".to_string()));
        assert_eq!(opts.port, Some(2222));

        Ok(())
    }

    #[test]
    fn test_parse_command_line_with_ssh_executable() -> Result<()> {
        let opts = SshConnectionOptions::parse_command_line("ssh -p 2222 user@example.com")?;
        assert_eq!(opts.host, "example.com".into());
        assert_eq!(opts.username, Some("user".to_string()));
        assert_eq!(opts.port, Some(2222));

        let opts = SshConnectionOptions::parse_command_line(
            "'ssh' '-i' '/Users/test/Library/Application Support/key' '-p' '64042' '-o' 'ControlMaster=auto' 'user@127.0.0.1'",
        )?;
        assert_eq!(opts.host, "127.0.0.1".into());
        assert_eq!(opts.username, Some("user".to_string()));
        assert_eq!(opts.port, Some(64042));
        assert_eq!(
            opts.args,
            Some(vec![
                "-i".to_string(),
                "/Users/test/Library/Application Support/key".to_string(),
                "-o".to_string(),
                "ControlMaster=auto".to_string(),
            ])
        );

        let opts = SshConnectionOptions::parse_command_line("\"ssh\" user@example.com")?;
        assert_eq!(opts.host, "example.com".into());
        assert_eq!(opts.username, Some("user".to_string()));

        // A bare `ssh` is a hostname, not the executable.
        let opts = SshConnectionOptions::parse_command_line("ssh")?;
        assert_eq!(opts.host, "ssh".into());
        assert_eq!(opts.username, None);

        let opts = SshConnectionOptions::parse_command_line("ssh user@ssh")?;
        assert_eq!(opts.host, "ssh".into());
        assert_eq!(opts.username, Some("user".to_string()));

        Ok(())
    }

    #[test]
    fn test_parse_port_forward_spec_ipv6() -> Result<()> {
        let pf = parse_port_forward_spec("[::1]:8080:[::1]:80")?;
        assert_eq!(pf.local_host, Some("::1".to_string()));
        assert_eq!(pf.local_port, 8080);
        assert_eq!(pf.remote_host, Some("::1".to_string()));
        assert_eq!(pf.remote_port, 80);

        let pf = parse_port_forward_spec("8080:[::1]:80")?;
        assert_eq!(pf.local_host, None);
        assert_eq!(pf.local_port, 8080);
        assert_eq!(pf.remote_host, Some("::1".to_string()));
        assert_eq!(pf.remote_port, 80);

        let pf = parse_port_forward_spec("[2001:db8::1]:3000:[fe80::1]:4000")?;
        assert_eq!(pf.local_host, Some("2001:db8::1".to_string()));
        assert_eq!(pf.local_port, 3000);
        assert_eq!(pf.remote_host, Some("fe80::1".to_string()));
        assert_eq!(pf.remote_port, 4000);

        let pf = parse_port_forward_spec("127.0.0.1:8080:localhost:80")?;
        assert_eq!(pf.local_host, Some("127.0.0.1".to_string()));
        assert_eq!(pf.local_port, 8080);
        assert_eq!(pf.remote_host, Some("localhost".to_string()));
        assert_eq!(pf.remote_port, 80);

        Ok(())
    }

    #[test]
    fn test_port_forward_ipv6_formatting() {
        let options = SshConnectionOptions {
            host: "example.com".into(),
            port_forwards: Some(vec![SshPortForwardOption {
                local_host: Some("::1".to_string()),
                local_port: 8080,
                remote_host: Some("::1".to_string()),
                remote_port: 80,
            }]),
            ..Default::default()
        };

        let args = options.additional_args();
        assert!(
            args.iter().any(|arg| arg == "-L[::1]:8080:[::1]:80"),
            "expected bracketed IPv6 in -L flag: {args:?}"
        );
    }

    #[test]
    fn test_build_command_with_ipv6_port_forward() -> Result<()> {
        let command = build_command_posix(
            None,
            &[],
            &HashMap::default(),
            None,
            Some((8080, "::1".to_owned(), 80)),
            HashMap::default(),
            PathStyle::Unix,
            "/bin/bash",
            ShellKind::Posix,
            vec![],
            vec![
                "-l".to_string(),
                "user".to_string(),
                "--".to_string(),
                "host".to_string(),
            ],
            Interactive::No,
        )?;

        assert!(
            command.args.iter().any(|arg| arg == "8080:[::1]:80"),
            "expected bracketed IPv6 in port forward arg: {:?}",
            command.args
        );

        Ok(())
    }

    #[test]
    fn test_ssh_destination_args_pass_username_verbatim() {
        let args_for = |username: &str| {
            SshConnectionOptions {
                host: "192.168.1.50".into(),
                username: Some(username.to_string()),
                ..Default::default()
            }
            .ssh_destination_args()
        };

        assert_eq!(
            args_for(r"DOMAIN\user"),
            ["-l", r"DOMAIN\user", "--", "192.168.1.50"]
        );
        assert_eq!(
            args_for("DOMAIN/user"),
            ["-l", "DOMAIN/user", "--", "192.168.1.50"]
        );
        assert_eq!(
            args_for("user@jumphost"),
            ["-l", "user@jumphost", "--", "192.168.1.50"]
        );
        assert_eq!(
            args_for("-oProxyCommand=touch /tmp/pwned"),
            [
                "-l",
                "-oProxyCommand=touch /tmp/pwned",
                "--",
                "192.168.1.50"
            ]
        );

        let options = SshConnectionOptions {
            host: "-oProxyCommand=touch /tmp/pwned".into(),
            ..Default::default()
        };
        assert_eq!(
            options.ssh_destination_args(),
            ["--", "-oProxyCommand=touch /tmp/pwned"]
        );
    }

    #[cfg(unix)]
    fn stdin_consuming_remote_shell(ssh_command: &Command) -> Result<Command> {
        let remote_command = ssh_command
            .get_args()
            .last()
            .context("Missing remote command")?
            .to_string_lossy();
        let mut command = util::command::new_command("/bin/sh");
        command
            .arg("-c")
            .arg(format!("cat > /dev/null; {remote_command}"))
            .env("SHELL", "/bin/bash")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(command)
    }
}
