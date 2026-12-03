use std::io::Write;

use crate::{
    RemoteArch, RemoteOs, RemotePlatform,
    json_log::LogRecord,
    protocol::{MESSAGE_LEN_SIZE, message_len_from_buffer, read_message_with_len, write_message},
};
use anyhow::{Context as _, Result};
use futures::{
    AsyncReadExt as _, FutureExt as _, StreamExt as _,
    channel::mpsc::{Sender, UnboundedReceiver, UnboundedSender},
};
use gpui::{AppContext as _, AsyncApp, Task};
use rpc::proto::Envelope;
use util::command::Child;

pub mod docker;
#[cfg(any(test, feature = "test-support"))]
pub mod mock;
pub mod ssh;
pub mod wsl;

/// Parses the output of `uname -sm` to determine the remote platform.
/// Takes the last line to skip possible shell initialization output.
fn parse_platform(output: &str) -> Result<RemotePlatform> {
    let output = output.trim();
    let uname = output.rsplit_once('\n').map_or(output, |(_, last)| last);
    let Some((os, arch)) = uname.split_once(" ") else {
        anyhow::bail!("unknown uname: {uname:?}")
    };

    let os = match os {
        "Darwin" => RemoteOs::MacOs,
        "Linux" => RemoteOs::Linux,
        "FreeBSD" => RemoteOs::FreeBsd,
        _ => anyhow::bail!(
            "Prebuilt remote servers are not yet available for {os:?}. See https://zed.dev/docs/remote-development"
        ),
    };

    anyhow::ensure!(
        os != RemoteOs::FreeBsd || matches!(arch, "amd64" | "x86_64"),
        "FreeBSD remote servers are only supported on x86_64 (amd64); received architecture {arch:?}"
    );

    // exclude armv5,6,7 as they are 32-bit.
    let arch = if arch.starts_with("armv8")
        || arch.starts_with("armv9")
        || arch.starts_with("arm64")
        || arch.starts_with("aarch64")
    {
        RemoteArch::Aarch64
    } else if arch.starts_with("x86") || arch == "amd64" {
        RemoteArch::X86_64
    } else {
        anyhow::bail!(
            "Prebuilt remote servers are not yet available for {arch:?}. See https://zed.dev/docs/remote-development"
        )
    };

    Ok(RemotePlatform { os, arch })
}

/// The command (program + args) used to read a remote host's OS version, given
/// its detected OS.
///
/// The output is parsed by [`parse_os_version`].
pub(crate) fn os_version_command(os: RemoteOs) -> (&'static str, &'static [&'static str]) {
    match os {
        // Matches the `/etc/os-release` parsing in `client::telemetry::os_version`.
        RemoteOs::Linux | RemoteOs::FreeBsd => ("cat", &["/etc/os-release"]),
        RemoteOs::MacOs => ("sw_vers", &["-productVersion"]),
        // Prints e.g. "Microsoft Windows [Version 10.0.19045.5011]".
        RemoteOs::Windows => ("cmd.exe", &["/c", "ver"]),
    }
}

/// Parses the output of [`os_version_command`] into a human-readable version
/// string, matching the conventions used by `client::telemetry::os_version`.
///
/// For systems with `os-release` this is `"{ID} {VERSION_ID}"` (e.g.
/// `"ubuntu 24.04"`); for macOS it is the product version (e.g. `"15.6.1"`); for
/// Windows it is the `major.minor.build` version (e.g. `"10.0.19045"`). Returns
/// `None` if nothing usable could be parsed.
pub(crate) fn parse_os_version(os: RemoteOs, output: &str) -> Option<String> {
    let output = output.trim();
    if output.is_empty() {
        return None;
    }
    match os {
        RemoteOs::Linux | RemoteOs::FreeBsd => util::parse_os_release(output),
        RemoteOs::MacOs => {
            // `sw_vers -productVersion` prints a single version line.
            output
                .lines()
                .next_back()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
        }
        RemoteOs::Windows => parse_windows_version(output),
    }
}

/// Extracts a `major.minor.build` version from the output of `cmd.exe /c ver`,
/// e.g. `"Microsoft Windows [Version 10.0.19045.5011]"` -> `"10.0.19045"`.
///
/// Scans for the first dotted run of integers (rather than relying on the
/// surrounding, potentially localized, text) and drops the trailing revision so
/// the format matches `client::telemetry::os_version` on Windows.
fn parse_windows_version(output: &str) -> Option<String> {
    output
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .filter_map(|token| {
            let parts: Vec<&str> = token.split('.').filter(|part| !part.is_empty()).collect();
            (parts.len() >= 3 && parts.iter().all(|part| part.parse::<u32>().is_ok()))
                .then(|| parts[..3].join("."))
        })
        .next()
}

/// Parses the output of `echo $SHELL` to determine the remote shell.
/// Takes the last line to skip possible shell initialization output.
fn parse_shell(output: &str, fallback_shell: &str) -> String {
    let output = output.trim();
    let shell = output.rsplit_once('\n').map_or(output, |(_, last)| last);
    if shell.is_empty() {
        log::error!("$SHELL is not set, falling back to {fallback_shell}");
        fallback_shell.to_owned()
    } else {
        shell.to_owned()
    }
}

const HOME_DIR_PROGRAM: &str = "/bin/sh";
const HOME_DIR_ARGS: [&str; 2] = [
    "-c",
    "printf ZED_HOME_BEGIN; echo; pwd; printf ZED_HOME_END",
];

fn parse_home_dir(output: &str) -> Option<String> {
    let (_, output) = output.split_once("ZED_HOME_BEGIN")?;
    let (home_dir, _) = output.rsplit_once("ZED_HOME_END")?;
    let line_ending = if home_dir.starts_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let home_dir = home_dir
        .strip_prefix(line_ending)?
        .strip_suffix(line_ending)?;
    (home_dir.starts_with('/') && !home_dir.contains('\u{FFFD}')).then(|| home_dir.to_owned())
}

fn handle_rpc_messages_over_child_process_stdio(
    mut remote_proxy_process: Child,
    incoming_tx: UnboundedSender<Envelope>,
    mut outgoing_rx: UnboundedReceiver<Envelope>,
    mut connection_activity_tx: Sender<()>,
    cx: &AsyncApp,
) -> Task<Result<i32>> {
    let mut child_stderr = remote_proxy_process.stderr.take().unwrap();
    let mut child_stdout = remote_proxy_process.stdout.take().unwrap();
    let mut child_stdin = remote_proxy_process.stdin.take().unwrap();

    let mut stdin_buffer = Vec::new();
    let mut stdout_buffer = Vec::new();
    let mut stderr_buffer = Vec::new();
    let mut stderr_offset = 0;

    let stdin_task = cx.background_spawn(async move {
        while let Some(outgoing) = outgoing_rx.next().await {
            write_message(&mut child_stdin, &mut stdin_buffer, outgoing).await?;
        }
        anyhow::Ok(())
    });

    let stdout_task = cx.background_spawn({
        let mut connection_activity_tx = connection_activity_tx.clone();
        async move {
            loop {
                stdout_buffer.resize(MESSAGE_LEN_SIZE, 0);
                let len = child_stdout.read(&mut stdout_buffer).await?;

                if len == 0 {
                    return anyhow::Ok(());
                }

                if len < MESSAGE_LEN_SIZE {
                    child_stdout.read_exact(&mut stdout_buffer[len..]).await?;
                }

                let message_len = message_len_from_buffer(&stdout_buffer);
                let envelope =
                    read_message_with_len(&mut child_stdout, &mut stdout_buffer, message_len)
                        .await?;
                connection_activity_tx.try_send(()).ok();
                incoming_tx.unbounded_send(envelope).ok();
            }
        }
    });

    let stderr_task: Task<anyhow::Result<()>> = cx.background_spawn(async move {
        loop {
            stderr_buffer.resize(stderr_offset + 1024, 0);

            let len = child_stderr
                .read(&mut stderr_buffer[stderr_offset..])
                .await?;
            if len == 0 {
                return anyhow::Ok(());
            }

            stderr_offset += len;
            let mut start_ix = 0;
            while let Some(ix) = stderr_buffer[start_ix..stderr_offset]
                .iter()
                .position(|b| b == &b'\n')
            {
                let line_ix = start_ix + ix;
                let content = &stderr_buffer[start_ix..line_ix];
                start_ix = line_ix + 1;
                if let Ok(record) = serde_json::from_slice::<LogRecord>(content) {
                    record.log(log::logger())
                } else {
                    std::io::stderr()
                        .write_fmt(format_args!(
                            "(remote) {}\n",
                            String::from_utf8_lossy(content)
                        ))
                        .ok();
                }
            }
            stderr_buffer.drain(0..start_ix);
            stderr_offset -= start_ix;

            connection_activity_tx.try_send(()).ok();
        }
    });

    cx.background_spawn(async move {
        let result = futures::select! {
            result = stdin_task.fuse() => {
                result.context("stdin")
            }
            result = stdout_task.fuse() => {
                result.context("stdout")
            }
            result = stderr_task.fuse() => {
                result.context("stderr")
            }
        };
        let exit_status = remote_proxy_process.status().await?;
        let status = exit_status.code().unwrap_or_else(|| {
            #[cfg(unix)]
            let status = std::os::unix::process::ExitStatusExt::signal(&exit_status).unwrap_or(1);
            #[cfg(not(unix))]
            let status = 1;
            status
        });
        match result {
            Ok(_) => Ok(status),
            Err(error) => Err(error),
        }
    })
}

#[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
async fn build_remote_server_from_source(
    platform: &crate::RemotePlatform,
    delegate: &dyn crate::RemoteClientDelegate,
    binary_exists_on_server: bool,
    cx: &mut AsyncApp,
) -> Result<Option<std::path::PathBuf>> {
    use std::env::VarError;
    use util::command::{Command, Stdio, new_command};

    if let Ok(path) = std::env::var("ZED_COPY_REMOTE_SERVER") {
        let path = std::path::PathBuf::from(path);
        if path.exists() {
            return Ok(Some(path));
        } else {
            log::warn!(
                "ZED_COPY_REMOTE_SERVER path does not exist, falling back to ZED_BUILD_REMOTE_SERVER: {}",
                path.display()
            );
        }
    }

    // By default, we make building remote server from source opt-out and we do not force artifact compression
    // for quicker builds.
    let build_remote_server =
        std::env::var("ZED_BUILD_REMOTE_SERVER").unwrap_or("nocompress".into());

    if let "never" = &*build_remote_server {
        return Ok(None);
    } else if let "false" | "no" | "off" | "0" = &*build_remote_server {
        if binary_exists_on_server {
            return Ok(None);
        }
        log::warn!("ZED_BUILD_REMOTE_SERVER is disabled, but no server binary exists on the server")
    }

    async fn run_cmd(command: &mut Command) -> Result<()> {
        let output = command
            .kill_on_drop(true)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()
            .await?;
        anyhow::ensure!(
            output.status.success(),
            "Failed to run command: {command:?}: output: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    async fn ensure_rustup_target(
        triple: &str,
        delegate: &dyn crate::RemoteClientDelegate,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let rustup = which("rustup", cx)
            .await?
            .context("rustup not found on $PATH, install rustup (see https://rustup.rs/)")?;
        delegate.set_status(Some("Adding rustup target for cross-compilation"), cx);
        log::info!("adding rustup target");
        run_cmd(
            new_command(rustup)
                .current_dir(
                    util::dev_repo_root()
                        .context("locating the zed checkout to add the rustup target")?,
                )
                .args(["target", "add"])
                .arg(&triple),
        )
        .await?;
        Ok(())
    }

    enum RemoteServerBuildMode {
        Native,
        Xwin,
        Zig,
    }

    impl RemoteServerBuildMode {
        fn build_command(&self) -> &[&'static str] {
            match self {
                RemoteServerBuildMode::Native => &["build"],
                RemoteServerBuildMode::Xwin => &["xwin", "build"],
                RemoteServerBuildMode::Zig => &["zigbuild"],
            }
        }
    }

    let use_musl = !build_remote_server.contains("nomusl");
    let triple = format!(
        "{}-{}",
        platform.arch,
        match platform.os {
            RemoteOs::Linux =>
                if use_musl {
                    "unknown-linux-musl"
                } else {
                    "unknown-linux-gnu"
                },
            RemoteOs::FreeBsd => "unknown-freebsd",
            RemoteOs::MacOs => "apple-darwin",
            RemoteOs::Windows => "pc-windows-msvc",
        }
    );
    let mut rust_flags = match std::env::var("RUSTFLAGS") {
        Ok(val) => val,
        Err(VarError::NotPresent) => String::new(),
        Err(e) => {
            log::error!("Failed to get env var `RUSTFLAGS` value: {e}");
            String::new()
        }
    };
    if platform.os == RemoteOs::Linux && use_musl {
        rust_flags.push_str(" -C target-feature=+crt-static");

        if let Ok(path) = std::env::var("ZED_ZSTD_MUSL_LIB") {
            rust_flags.push_str(&format!(" -C link-arg=-L{path}"));
        }
    }
    let remote_build_mode = if platform.arch.as_str() == std::env::consts::ARCH
        && platform.os.as_str() == std::env::consts::OS
    {
        RemoteServerBuildMode::Native
    } else if platform.os.as_str() == "windows" {
        RemoteServerBuildMode::Xwin
    } else {
        RemoteServerBuildMode::Zig
    };

    match remote_build_mode {
        RemoteServerBuildMode::Native => {
            delegate.set_status(Some("Building remote server binary from source"), cx);
            log::info!("building remote server binary from source");
        }
        RemoteServerBuildMode::Zig => {
            anyhow::ensure!(
                platform.os != RemoteOs::FreeBsd
                    || cfg!(any(target_os = "linux", target_os = "macos")),
                "Cross-compilation of the FreeBSD remote server is supported from Linux and macOS. \
                 Set ZED_COPY_REMOTE_SERVER to a prebuilt binary on other platforms."
            );
            if which("zig", cx).await?.is_none() {
                anyhow::bail!(if cfg!(not(windows)) {
                    "zig not found on $PATH, install zig (see https://ziglang.org/learn/getting-started or use zigup)"
                } else {
                    "zig not found on $PATH, install zig (use `winget install -e --id zig.zig` or see https://ziglang.org/learn/getting-started or use zigup)"
                });
            }

            ensure_rustup_target(&triple, delegate, cx).await?;

            if which("cargo-zigbuild", cx).await?.is_none() {
                delegate.set_status(Some("Installing cargo-zigbuild for cross-compilation"), cx);
                log::info!("installing cargo-zigbuild");
                run_cmd(new_command("cargo").args(["install", "--locked", "cargo-zigbuild"]))
                    .await?;
            }

            delegate.set_status(
                Some(&format!(
                    "Building remote binary from source for {triple} with Zig"
                )),
                cx,
            );
            log::info!("building remote binary from source for {triple} with Zig");
        }
        RemoteServerBuildMode::Xwin => {
            if which("clang", cx).await?.is_none() {
                anyhow::bail!(
                    "clang not found on $PATH, install clang to cross-compile the Windows remote server (see https://clang.llvm.org/)"
                );
            }

            if which("cargo-xwin", cx).await?.is_none() {
                anyhow::bail!(
                    "cargo-xwin not found on $PATH. Install it with `cargo install --locked cargo-xwin`.\n\n\
                     Note that cargo-xwin downloads Microsoft's CRT and Windows SDK; by using it you \
                     accept Microsoft's license (see https://go.microsoft.com/fwlink/?LinkId=2086102)"
                );
            }

            ensure_rustup_target(&triple, delegate, cx).await?;

            delegate.set_status(Some("Adding llvm-tools for cross-compilation"), cx);
            log::info!("adding llvm-tools component");
            run_cmd(
                new_command("rustup")
                    .current_dir(
                        util::dev_repo_root()
                            .context("locating the zed checkout to add the llvm-tools component")?,
                    )
                    .args(["component", "add", "llvm-tools"]),
            )
            .await?;

            delegate.set_status(
                Some(&format!(
                    "Building remote binary from source for {triple} with xwin"
                )),
                cx,
            );
            log::info!("building remote binary from source for {triple} with xwin");
        }
    };
    let mut command = if platform.os == RemoteOs::FreeBsd
        && matches!(remote_build_mode, RemoteServerBuildMode::Zig)
    {
        let mut command = new_command("bash");
        command.args(["script/build-remote-server-freebsd", "--"]);
        command
    } else {
        let mut command = new_command("cargo");
        command.args(remote_build_mode.build_command()).args([
            "--package",
            "remote_server",
            "--target",
            &triple,
        ]);
        command
    };
    run_cmd(
        command
            .current_dir(
                util::dev_repo_root()
                    .context("locating the zed checkout to build remote_server from source")?,
            )
            .args([
                "--features",
                "debug-embed",
                "--target-dir",
                "target/remote_server",
            ])
            .env("RUSTFLAGS", &rust_flags),
    )
    .await?;

    let bin_path = util::dev_repo_root()
        .context("locating the zed checkout that built remote_server from source")?
        .join("target")
        .join("remote_server")
        .join(&triple)
        .join("debug")
        .join("remote-server")
        .with_extension(if platform.os.is_windows() { "exe" } else { "" });

    let path = if !build_remote_server.contains("nocompress") {
        delegate.set_status(Some("Compressing binary"), cx);

        #[cfg(not(target_os = "windows"))]
        let archive_path = {
            run_cmd(new_command("gzip").arg("-f").arg(&bin_path)).await?;
            bin_path.with_extension("gz")
        };

        #[cfg(target_os = "windows")]
        let archive_path = {
            let zip_path = bin_path.with_extension("zip");
            if smol::fs::metadata(&zip_path).await.is_ok() {
                smol::fs::remove_file(&zip_path).await?;
            }
            // SSH clients expect the underscore name inside the archive.
            let archive_bin_path = bin_path.with_file_name(if platform.os.is_windows() {
                "remote_server.exe"
            } else {
                "remote_server"
            });
            smol::fs::copy(&bin_path, &archive_bin_path).await?;
            let compress_command = format!(
                "Compress-Archive -Path '{}' -DestinationPath '{}' -Force",
                archive_bin_path.display(),
                zip_path.display(),
            );
            run_cmd(new_command("powershell.exe").args([
                "-NoProfile",
                "-Command",
                &compress_command,
            ]))
            .await?;
            smol::fs::remove_file(&archive_bin_path).await?;
            zip_path
        };

        std::env::current_dir()?.join(archive_path)
    } else {
        bin_path
    };

    Ok(Some(path))
}

#[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
async fn which(
    binary_name: impl AsRef<str>,
    cx: &mut AsyncApp,
) -> Result<Option<std::path::PathBuf>> {
    let binary_name = binary_name.as_ref().to_string();
    let binary_name_cloned = binary_name.clone();
    let res = cx
        .background_spawn(async move { which::which(binary_name_cloned) })
        .await;
    match res {
        Ok(path) => Ok(Some(path)),
        Err(which::Error::CannotFindBinaryPath) => Ok(None),
        Err(err) => Err(anyhow::anyhow!(
            "Failed to run 'which' to find the binary '{binary_name}': {err}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_platform() {
        let result = parse_platform("Linux x86_64\n").unwrap();
        assert_eq!(result.os, RemoteOs::Linux);
        assert_eq!(result.arch, RemoteArch::X86_64);

        let result = parse_platform("Darwin arm64\n").unwrap();
        assert_eq!(result.os, RemoteOs::MacOs);
        assert_eq!(result.arch, RemoteArch::Aarch64);

        let result = parse_platform("FreeBSD amd64\n").unwrap();
        assert_eq!(result.os, RemoteOs::FreeBsd);
        assert_eq!(result.arch, RemoteArch::X86_64);

        let result = parse_platform("Linux x86_64").unwrap();
        assert_eq!(result.os, RemoteOs::Linux);
        assert_eq!(result.arch, RemoteArch::X86_64);

        let result = parse_platform("some shell init output\nLinux aarch64\n").unwrap();
        assert_eq!(result.os, RemoteOs::Linux);
        assert_eq!(result.arch, RemoteArch::Aarch64);

        let result = parse_platform("some shell init output\nLinux aarch64").unwrap();
        assert_eq!(result.os, RemoteOs::Linux);
        assert_eq!(result.arch, RemoteArch::Aarch64);

        assert_eq!(
            parse_platform("Linux armv8l\n").unwrap().arch,
            RemoteArch::Aarch64
        );
        assert_eq!(
            parse_platform("Linux aarch64\n").unwrap().arch,
            RemoteArch::Aarch64
        );
        assert_eq!(
            parse_platform("Linux x86_64\n").unwrap().arch,
            RemoteArch::X86_64
        );

        let result = parse_platform(
            r#"Linux x86_64 - What you're referring to as Linux, is in fact, GNU/Linux...\n"#,
        )
        .unwrap();
        assert_eq!(result.os, RemoteOs::Linux);
        assert_eq!(result.arch, RemoteArch::X86_64);

        assert!(parse_platform("Windows x86_64\n").is_err());
        assert!(parse_platform("Linux armv7l\n").is_err());
    }

    #[test]
    fn test_freebsd_platform_architectures() -> Result<()> {
        for architecture in ["amd64", "x86_64"] {
            let platform = parse_platform(&format!("FreeBSD {architecture}\n"))?;
            assert_eq!(platform.os, RemoteOs::FreeBsd);
            assert_eq!(platform.arch, RemoteArch::X86_64);
        }

        for architecture in ["arm64", "aarch64", "armv8", "i386", "x86"] {
            let Err(error) = parse_platform(&format!("FreeBSD {architecture}\n")) else {
                anyhow::bail!("unexpectedly accepted FreeBSD {architecture}");
            };
            assert!(
                error
                    .to_string()
                    .contains("only supported on x86_64 (amd64)"),
                "{error}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_parse_os_version() {
        // Linux delegates to `util::parse_os_release` (tested there); confirm
        // the dispatch is wired up.
        let os_release = "ID=ubuntu\nVERSION_ID=\"24.04\"\n";
        assert_eq!(
            parse_os_version(RemoteOs::Linux, os_release),
            Some("ubuntu 24.04".to_string())
        );
        assert_eq!(
            parse_os_version(RemoteOs::FreeBsd, "ID=freebsd\nVERSION_ID=14.3\n"),
            Some("freebsd 14.3".to_string())
        );

        // macOS `sw_vers -productVersion` prints a bare version, possibly after
        // shell initialization noise.
        assert_eq!(
            parse_os_version(RemoteOs::MacOs, "15.6.1\n"),
            Some("15.6.1".to_string())
        );
        assert_eq!(
            parse_os_version(RemoteOs::MacOs, "shell noise\n26.0\n"),
            Some("26.0".to_string())
        );
        assert_eq!(parse_os_version(RemoteOs::MacOs, ""), None);

        // Windows `cmd.exe /c ver`, with the trailing revision dropped to match
        // the `major.minor.build` format used by local Windows telemetry.
        assert_eq!(
            parse_os_version(
                RemoteOs::Windows,
                "Microsoft Windows [Version 10.0.19045.5011]\n"
            ),
            Some("10.0.19045".to_string())
        );
        // Localized output: only the version number is relied upon.
        assert_eq!(
            parse_os_version(
                RemoteOs::Windows,
                "Microsoft Windows [Versione 10.0.22631.1]"
            ),
            Some("10.0.22631".to_string())
        );
        assert_eq!(parse_os_version(RemoteOs::Windows, "no version here"), None);
    }

    #[test]
    fn test_parse_shell() {
        assert_eq!(parse_shell("/bin/bash\n", "sh"), "/bin/bash");
        assert_eq!(parse_shell("/bin/zsh\n", "sh"), "/bin/zsh");

        assert_eq!(parse_shell("/bin/bash", "sh"), "/bin/bash");
        assert_eq!(
            parse_shell("some shell init output\n/bin/bash\n", "sh"),
            "/bin/bash"
        );
        assert_eq!(
            parse_shell("some shell init output\n/bin/bash", "sh"),
            "/bin/bash"
        );
        assert_eq!(parse_shell("", "sh"), "sh");
        assert_eq!(parse_shell("\n", "sh"), "sh");
    }

    #[test]
    fn test_parse_home_dir() {
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\n/home/user\nZED_HOME_END"),
            Some(String::from("/home/user"))
        );
        assert_eq!(
            parse_home_dir(
                "some shell init output\r\nZED_HOME_BEGIN\r\n/home/user\r\nZED_HOME_END\r\n"
            ),
            Some(String::from("/home/user"))
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\n/home/user\r\nZED_HOME_END"),
            Some(String::from("/home/user\r"))
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\r\n/home/user\r\r\nZED_HOME_END"),
            Some(String::from("/home/user\r"))
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\n/home/user \nZED_HOME_END"),
            Some(String::from("/home/user "))
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\n/home/user\n\nZED_HOME_END"),
            Some(String::from("/home/user\n"))
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\n/home/ZED_HOME_BEGIN/user\nZED_HOME_END"),
            Some(String::from("/home/ZED_HOME_BEGIN/user"))
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\n/home/ZED_HOME_END/user\nZED_HOME_END"),
            Some(String::from("/home/ZED_HOME_END/user"))
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\n/ZED_HOME_ENDZED_HOME_BEGIN\nZED_HOME_END\n"),
            Some(String::from("/ZED_HOME_ENDZED_HOME_BEGIN"))
        );
        assert_eq!(parse_home_dir(""), None);
        assert_eq!(parse_home_dir("/home/user\n"), None);
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN/home/user\nZED_HOME_END"),
            None
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\n/home/userZED_HOME_END"),
            None
        );
        assert_eq!(
            parse_home_dir("ZED_HOME_BEGIN\nrelative/output\nZED_HOME_END"),
            None
        );
        assert_eq!(
            parse_home_dir(&format!(
                "ZED_HOME_BEGIN\n{}\nZED_HOME_END",
                String::from_utf8_lossy(b"/home/user-\xff")
            )),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_home_dir_probe_without_path_lookup() {
        let temp_dir = tempfile::tempdir().unwrap();
        for home_name in [
            "ZED_HOME_BEGIN/ZED_HOME_END dir",
            "carriage return\r",
            "trailing\n",
        ] {
            let home = temp_dir.path().join(home_name);
            std::fs::create_dir_all(&home).unwrap();
            let mut args = vec![
                String::from("-c"),
                String::from("cd; exec \"$0\" \"$@\""),
                String::from(HOME_DIR_PROGRAM),
            ];
            args.extend(HOME_DIR_ARGS.map(str::to_owned));
            let output = smol::block_on(
                smol::process::Command::new("/bin/sh")
                    .args(args)
                    .env_clear()
                    .env("HOME", &home)
                    .env("PATH", "/nonexistent")
                    .output(),
            )
            .unwrap();
            assert!(
                output.status.success(),
                "{home_name:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                parse_home_dir(&String::from_utf8(output.stdout).unwrap()),
                Some(home.display().to_string()),
                "{home_name:?}"
            );
        }
    }
}
