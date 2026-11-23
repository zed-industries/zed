use std::{path::Path, time::Duration};

use anyhow::{Context as _, Result};
use collections::HashMap;
use serde::Deserialize;

use crate::shell::ShellKind;

const DIAGNOSTIC_LIMIT: usize = 16 * 1024;

fn diagnostic_excerpt(output: &[u8]) -> String {
    let prefix = &output[..output.len().min(DIAGNOSTIC_LIMIT)];
    let suffix = if prefix.len() < output.len() {
        " [truncated]"
    } else {
        ""
    };
    format!("{:?}{suffix}", String::from_utf8_lossy(prefix))
}

fn parse_env_map_from_noisy_output(output: &str) -> Result<collections::HashMap<String, String>> {
    for (position, _) in output.match_indices('{') {
        let candidate = &output[position..];
        let mut deserializer = serde_json::Deserializer::from_str(candidate);
        if let Ok(env_map) = HashMap::<String, String>::deserialize(&mut deserializer) {
            return Ok(env_map);
        }
    }
    anyhow::bail!(
        "Failed to find JSON in shell output: {}",
        diagnostic_excerpt(output.as_bytes())
    )
}

pub fn print_env() {
    let env_vars: HashMap<String, String> = std::env::vars().collect();
    let json = serde_json::to_string_pretty(&env_vars).unwrap_or_else(|err| {
        eprintln!("Error serializing environment variables: {}", err);
        std::process::exit(1);
    });
    println!("{}", json);
}

/// The login shell did not exit before the capture deadline. Callers can retry this error.
#[derive(Debug)]
pub struct CaptureTimedOut(Duration);

impl std::fmt::Display for CaptureTimedOut {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Timed out loading environment variables from the login shell after {:?}",
            self.0
        )
    }
}

impl std::error::Error for CaptureTimedOut {}

/// Capture all environment variables from the login shell in the given directory.
///
/// On Unix, returns [`CaptureTimedOut`] if the shell does not exit in time. After the shell
/// exits, capture collects buffered output without waiting for descendants to close inherited
/// pipes.
pub async fn capture(
    shell_path: impl AsRef<Path>,
    args: &[String],
    directory: impl AsRef<Path>,
) -> Result<collections::HashMap<String, String>> {
    #[cfg(windows)]
    return capture_windows(shell_path.as_ref(), args, directory.as_ref()).await;
    #[cfg(unix)]
    {
        // Allow for slow but healthy startups, e.g. a direnv hook building a Nix environment on `cd`.
        const CAPTURE_TIMEOUT: Duration = Duration::from_secs(60);
        capture_with_timeout(
            shell_path.as_ref(),
            args,
            directory.as_ref(),
            CAPTURE_TIMEOUT,
        )
        .await
    }
}

#[cfg(unix)]
async fn capture_with_timeout(
    shell_path: &Path,
    args: &[String],
    directory: &Path,
    timeout: Duration,
) -> Result<HashMap<String, String>> {
    smol::future::or(capture_unix(shell_path, args, directory), async {
        delay(timeout).await;
        Err(CaptureTimedOut(timeout).into())
    })
    .await
}

#[cfg(unix)]
#[allow(
    clippy::disallowed_methods,
    reason = "util has no GPUI executor, and shell capture always runs a real process"
)]
async fn delay(duration: Duration) {
    smol::Timer::after(duration).await;
}

/// Try to parse the environment output before checking the exit status.
/// The user's shell rc files may contain commands that fail (e.g. editor
/// integrations that call posix_spawnp outside a real PTY), causing a
/// non-zero exit status even though `zed --printenv` ran successfully and
/// produced valid output on its separate fd.
fn parse_env_output(
    env_output: &str,
    status: &std::process::ExitStatus,
    successful_capture_warning: impl FnOnce() -> String,
    failed_capture_error: impl FnOnce() -> String,
) -> Result<collections::HashMap<String, String>> {
    match parse_env_map_from_noisy_output(env_output) {
        Ok(env_map) => {
            if !status.success() {
                log::warn!("{}", successful_capture_warning());
            }
            Ok(env_map)
        }
        Err(parse_error) => {
            if !status.success() {
                anyhow::bail!(
                    "{}. Failed to deserialize environment variables from json: {parse_error}",
                    failed_capture_error(),
                );
            }

            anyhow::bail!("Failed to deserialize environment variables from json: {parse_error}");
        }
    }
}

#[cfg(unix)]
async fn capture_unix(
    shell_path: &Path,
    args: &[String],
    directory: &Path,
) -> Result<collections::HashMap<String, String>> {
    use std::os::unix::process::CommandExt;

    use crate::command::new_std_command;

    let shell_kind = ShellKind::new(shell_path, false);
    let quoted_zed_path = super::get_shell_safe_zed_path(shell_kind)?;

    let mut command_string = String::new();
    let mut command = new_std_command(shell_path);
    command.args(args);
    let (fd_num, redir) = capture_output_redirection(shell_kind);

    match shell_kind {
        ShellKind::Csh | ShellKind::Tcsh => {
            // For csh/tcsh, login shell requires passing `-` as 0th argument (instead of `-l`)
            command.arg0("-");
        }
        ShellKind::Fish => {
            // in fish, asdf, direnv attach to the `fish_prompt` event
            command_string.push_str("emit fish_prompt;");
            command.arg("-l");
        }
        _ => {
            command.arg("-l");
        }
    }

    match shell_kind {
        // Nushell does not allow non-interactive login shells.
        // Instead of doing "-l -i -c '<command>'"
        // use "-l -e '<command>; exit'" instead
        ShellKind::Nushell => command.arg("-e"),
        _ => command.args(["-i", "-c"]),
    };

    // Prefix with "./" if the path starts with "-" to prevent cd from interpreting it as a flag
    let dir_str = directory.to_string_lossy();
    let dir_str = if dir_str.starts_with('-') {
        format!("./{dir_str}").into()
    } else {
        dir_str
    };
    let quoted_dir = shell_kind
        .try_quote(&dir_str)
        .context("unexpected null in directory name")?;

    // cd into the directory, triggering directory specific side-effects (asdf, direnv, etc)
    command_string.push_str(&format!("cd {};", quoted_dir));
    if let Some(prefix) = shell_kind.command_prefix() {
        command_string.push(prefix);
    }
    command_string.push_str(&format!("{} --printenv {}", quoted_zed_path, redir));

    if let ShellKind::Nushell = shell_kind {
        command_string.push_str("; exit");
    }

    command.arg(&command_string);

    let (env_output, process_output) = spawn_and_read_fd(command, fd_num).await?;
    let env_output = String::from_utf8_lossy(&env_output);

    parse_env_output(
        &env_output,
        &process_output.status,
        || {
            format!(
                "login shell exited with {} but environment was captured successfully. stderr: {}",
                process_output.status,
                diagnostic_excerpt(&process_output.stderr),
            )
        },
        || {
            format!(
                "login shell exited with {}. stdout: {}, stderr: {}",
                process_output.status,
                diagnostic_excerpt(&process_output.stdout),
                diagnostic_excerpt(&process_output.stderr),
            )
        },
    )
}

#[cfg(unix)]
fn capture_output_redirection(shell_kind: ShellKind) -> (std::os::fd::RawFd, String) {
    // In some shells, file descriptors greater than 2 cannot be used in interactive mode,
    // so file descriptor 0 (stdin) is used instead. This impacts zsh, old bash; perhaps others.
    // See: https://github.com/zed-industries/zed/pull/32136#issuecomment-2999645482
    const FD_STDIN: std::os::fd::RawFd = 0;
    const FD_STDOUT: std::os::fd::RawFd = 1;
    const FD_STDERR: std::os::fd::RawFd = 2;

    match shell_kind {
        ShellKind::Rc => (FD_STDIN, format!(">[1={FD_STDIN}]")), // `[1=0]`
        ShellKind::Nushell | ShellKind::Tcsh => (FD_STDOUT, "".to_string()),
        // xonsh doesn't support redirecting to stdin, and control sequences are printed to
        // stdout on startup
        ShellKind::Xonsh => (FD_STDERR, "o>e".to_string()),
        ShellKind::PowerShell | ShellKind::Pwsh => (FD_STDIN, format!("> /dev/fd/{FD_STDIN}")),
        _ => (FD_STDIN, format!(">&{FD_STDIN}")), // `>&0`
    }
}

#[cfg(unix)]
async fn spawn_and_read_fd(
    mut command: std::process::Command,
    child_fd: std::os::fd::RawFd,
) -> anyhow::Result<(Vec<u8>, std::process::Output)> {
    use crate::ResultExt as _;
    use command_fds::{CommandFdExt, FdMapping};
    use futures::future::Either;
    use std::{os::fd::AsFd, process::Stdio};

    let (reader, writer) = std::io::pipe()?;
    let mut reader = smol::Async::new(reader)?;

    command.fd_mappings(vec![FdMapping {
        parent_fd: writer.into(),
        child_fd,
    }])?;

    let mut process =
        crate::process::Child::spawn(command, Stdio::null(), Stdio::piped(), Stdio::piped())?;
    let mut stdout = process.stdout.take().context("missing shell stdout pipe")?;
    let mut stderr = process.stderr.take().context("missing shell stderr pipe")?;
    let exit = process.status();
    // Kill the group only while the shell is unreaped. Until then its PID, and so the
    // group ID, cannot be reused.
    //
    // This only reaches processes that stayed in the shell's group. A shell that keeps job
    // control without a terminal, as macOS's bash 3.2 does, runs each command in its own.
    let kill_on_cancel = crate::defer(|| {
        process.kill().log_err();
    });

    // Keep one extra byte per diagnostic stream to detect truncation when formatting.
    let diagnostic_retention = DIAGNOSTIC_LIMIT + 1;
    let mut env = Vec::new();
    let mut stdout_buffer = Vec::new();
    let mut stderr_buffer = Vec::new();
    let (status, pipes_done) = {
        let pipes = std::pin::pin!(futures::future::try_join3(
            read_pipe(&mut reader, &mut env, usize::MAX),
            read_pipe(&mut stdout, &mut stdout_buffer, diagnostic_retention),
            read_pipe(&mut stderr, &mut stderr_buffer, diagnostic_retention),
        ));
        let exit = std::pin::pin!(exit);
        match futures::future::select(pipes, exit).await {
            Either::Left((pipes, exit)) => {
                pipes?;
                (exit.await?, true)
            }
            Either::Right((status, _)) => (status?, false),
        }
    };
    kill_on_cancel.abort();

    if !pipes_done {
        let env_open = drain_pipe_after_exit(reader.as_fd(), &mut env, usize::MAX)
            .context("failed to drain the shell environment pipe")?;
        let stdout_open =
            drain_pipe_after_exit(stdout.as_fd(), &mut stdout_buffer, diagnostic_retention)
                .context("failed to drain shell stdout")?;
        let stderr_open =
            drain_pipe_after_exit(stderr.as_fd(), &mut stderr_buffer, diagnostic_retention)
                .context("failed to drain shell stderr")?;
        if env_open || stdout_open || stderr_open {
            log::warn!(
                "login shell exited, but a descendant kept one of its pipes open; using the buffered output"
            );
        }
    }
    Ok((
        env,
        std::process::Output {
            status,
            stdout: stdout_buffer,
            stderr: stderr_buffer,
        },
    ))
}

#[cfg(unix)]
const PIPE_CHUNK_SIZE: usize = 8192;
#[cfg(unix)]
const PIPE_READS_PER_POLL: usize = 8;

#[cfg(unix)]
async fn read_pipe(
    mut reader: impl smol::io::AsyncRead + Unpin,
    buffer: &mut Vec<u8>,
    retention: usize,
) -> std::io::Result<()> {
    use smol::io::AsyncReadExt as _;

    let mut chunk = [0; PIPE_CHUNK_SIZE];
    loop {
        for _ in 0..PIPE_READS_PER_POLL {
            let read = reader.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            retain_pipe_output(buffer, &chunk[..read], retention);
        }
        // A continuously readable pipe must not starve the other pipes, exit check, or timer.
        smol::future::yield_now().await;
    }
}

#[cfg(unix)]
fn drain_pipe_after_exit(
    reader: std::os::fd::BorrowedFd<'_>,
    buffer: &mut Vec<u8>,
    retention: usize,
) -> std::io::Result<bool> {
    use std::{io, os::fd::AsRawFd as _};
    let mut pending: libc::c_int = 0;
    // SAFETY: FIONREAD writes a c_int to `pending`, and `reader` is a live pipe descriptor.
    if unsafe { libc::ioctl(reader.as_raw_fd(), libc::FIONREAD, &raw mut pending) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut pending = usize::try_from(pending).map_err(io::Error::other)?;

    // All writes from the reaped shell are already queued. Drain that snapshot rather than
    // reading to EOF or EAGAIN: a descendant can keep refilling the pipe as we read it.
    let mut chunk = [0; PIPE_CHUNK_SIZE];
    while pending > 0 {
        let read = nix::unistd::read(reader, &mut chunk[..pending.min(PIPE_CHUNK_SIZE)])?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        retain_pipe_output(buffer, &chunk[..read], retention);
        pending -= read;
    }

    // Probe only for EOF. Any new data is from a descendant, not part of the snapshot.
    match nix::unistd::read(reader, &mut chunk[..1]).map_err(io::Error::from) {
        Ok(read) => Ok(read != 0),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn retain_pipe_output(buffer: &mut Vec<u8>, chunk: &[u8], retention: usize) {
    let retained = chunk.len().min(retention.saturating_sub(buffer.len()));
    buffer.extend_from_slice(&chunk[..retained]);
}

#[cfg(windows)]
async fn capture_windows(
    shell_path: &Path,
    args: &[String],
    directory: &Path,
) -> Result<collections::HashMap<String, String>> {
    use std::process::Stdio;

    let zed_path =
        std::env::current_exe().context("Failed to determine current zed executable path.")?;

    let shell_kind = ShellKind::new(shell_path, true);
    // Prefix with "./" if the path starts with "-" to prevent cd from interpreting it as a flag
    let directory_string = directory.display().to_string();
    let directory_string = if directory_string.starts_with('-') {
        format!("./{directory_string}")
    } else {
        directory_string
    };
    let zed_path_string = zed_path.display().to_string();
    let quote_for_shell = |value: &str| {
        shell_kind
            .try_quote(value)
            .map(|quoted| quoted.into_owned())
            .context("unexpected null in directory name")
    };
    let mut cmd = crate::command::new_command(shell_path);
    cmd.args(args);
    let quoted_directory = quote_for_shell(&directory_string)?;
    let quoted_zed_path = quote_for_shell(&zed_path_string)?;
    let cmd = match shell_kind {
        ShellKind::Csh
        | ShellKind::Tcsh
        | ShellKind::Rc
        | ShellKind::Fish
        | ShellKind::Xonsh
        | ShellKind::Posix => cmd.args([
            "-l",
            "-i",
            "-c",
            &format!("cd {}; {} --printenv", quoted_directory, quoted_zed_path),
        ]),
        ShellKind::PowerShell | ShellKind::Pwsh => cmd.args([
            "-NonInteractive",
            "-NoProfile",
            "-Command",
            &format!(
                "Set-Location {}; & {} --printenv",
                quoted_directory, quoted_zed_path
            ),
        ]),
        ShellKind::Elvish => cmd.args([
            "-c",
            &format!("cd {}; {} --printenv", quoted_directory, quoted_zed_path),
        ]),
        ShellKind::Nushell => {
            let zed_command = shell_kind
                .prepend_command_prefix(&quoted_zed_path)
                .into_owned();
            cmd.args([
                "-c",
                &format!("cd {}; {} --printenv", quoted_directory, zed_command),
            ])
        }
        ShellKind::Cmd => {
            let dir = directory_string.trim_end_matches('\\');
            cmd.args(["/d", "/c", "cd", dir, "&&", &zed_path_string, "--printenv"])
        }
    }
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let output = cmd
        .output()
        .await
        .with_context(|| format!("command {cmd:?}"))?;
    let env_output = String::from_utf8_lossy(&output.stdout);

    parse_env_output(
        &env_output,
        &output.status,
        || {
            format!(
                "Command {cmd:?} exited with {} but environment was captured successfully. stderr: {}",
                output.status,
                diagnostic_excerpt(&output.stderr),
            )
        },
        || {
            format!(
                "Command {cmd:?} failed with {}. stdout: {}, stderr: {}",
                output.status,
                diagnostic_excerpt(&output.stdout),
                diagnostic_excerpt(&output.stderr),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use std::process::ExitStatus;

    use super::*;
    use crate::path;

    #[cfg(unix)]
    fn exit_status(code: i32) -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;

        ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn exit_status(code: u32) -> ExitStatus {
        use std::os::windows::process::ExitStatusExt;

        ExitStatus::from_raw(code)
    }

    #[cfg(unix)]
    fn capture_test_output(
        command: std::process::Command,
        descriptor: std::os::fd::RawFd,
    ) -> Result<(Vec<u8>, std::process::Output)> {
        smol::block_on(smol::future::or(
            spawn_and_read_fd(command, descriptor),
            async {
                delay(Duration::from_secs(10)).await;
                anyhow::bail!("test shell output did not finish draining")
            },
        ))
    }

    #[cfg(unix)]
    #[test]
    fn capture_powershell_environment_without_startup_output() -> Result<()> {
        for shell in ["pwsh", "powershell"] {
            let (descriptor, redirection) =
                capture_output_redirection(ShellKind::new(shell, false));
            if let Ok(shell_path) = which::which(shell) {
                let directory = tempfile::tempdir()?;
                let script =
                    format!("Write-Output '{{}}'; /bin/echo '{{\"PROBE\":\"ok\"}}' {redirection}");
                let mut command = crate::command::new_std_command(shell_path);
                command
                    .args(["-NoProfile", "-l", "-i", "-c", &script])
                    .current_dir(directory.path());
                let (output, process_output) = capture_test_output(command, descriptor)?;
                assert!(process_output.status.success(), "{process_output:?}");
                assert_eq!(output, b"{\"PROBE\":\"ok\"}\n");
                assert_eq!(process_output.stdout, b"{}\n");
                assert!(!directory.path().join("0").exists());
            }
            assert_eq!((descriptor, redirection), (0, String::from("> /dev/fd/0")));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn busy_pipe_yields_before_draining_all_ready_data() -> Result<()> {
        let input = vec![b'x'; (PIPE_READS_PER_POLL + 1) * PIPE_CHUNK_SIZE];
        let mut output = Vec::new();
        let sibling_won = smol::block_on(smol::future::or(
            async {
                read_pipe(input.as_slice(), &mut output, usize::MAX).await?;
                Ok::<_, std::io::Error>(false)
            },
            async { Ok(true) },
        ))?;
        assert!(sibling_won);
        assert_eq!(output.len(), PIPE_READS_PER_POLL * PIPE_CHUNK_SIZE);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn capture_drains_and_caps_startup_output_without_limiting_environment() -> Result<()> {
        let script = r#"
            set -e
            dd if=/dev/zero bs=1048576 count=1 2>/dev/null
            dd if=/dev/zero bs=1048576 count=1 >&2 2>/dev/null
            printf '{"PROBE":"%1048576s"}' ok >&0
        "#;
        let mut command = crate::command::new_std_command("/bin/sh");
        command.args(["-c", script]);
        let (env, output) = capture_test_output(command, 0)?;
        assert!(output.status.success(), "{}", output.status);
        for diagnostic in [&output.stdout, &output.stderr] {
            assert_eq!(diagnostic.len(), DIAGNOSTIC_LIMIT + 1);
            assert!(diagnostic_excerpt(diagnostic).ends_with(" [truncated]"));
        }
        let env = parse_env_map_from_noisy_output(std::str::from_utf8(&env)?)?;
        let value = env.get("PROBE").context("missing PROBE")?;
        assert_eq!(value.len(), 1048576);
        assert!(value.ends_with("ok"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn post_exit_drain_keeps_pending_bytes_without_waiting_for_eof() -> Result<()> {
        use std::{io::Write as _, os::fd::AsFd as _};

        let (reader, mut writer) = std::io::pipe()?;
        let reader = smol::Async::new(reader)?;
        let mut output = b"{\"PROBE\":".to_vec();
        writer.write_all(b"\"ok\"}")?;
        assert!(drain_pipe_after_exit(
            reader.as_fd(),
            &mut output,
            usize::MAX
        )?);
        assert_eq!(output, br#"{"PROBE":"ok"}"#);
        drop(writer);
        // A child that another test forks can briefly inherit the writer until it execs.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while drain_pipe_after_exit(reader.as_fd(), &mut output, usize::MAX)? {
            assert!(
                std::time::Instant::now() < deadline,
                "pipe stayed open after its only writer was dropped"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(output, br#"{"PROBE":"ok"}"#);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn capture_returns_after_shell_exits_while_descendant_holds_environment_pipe() -> Result<()> {
        use command_fds::CommandFdExt as _;
        use std::{io::Write as _, os::fd::AsRawFd as _};

        let (release_reader, mut release_writer) = std::io::pipe()?;
        let release_path = format!("/dev/fd/{}", release_reader.as_raw_fd());
        let script = r#"
            (IFS= read -r release <"$1") &
            printf '{"PROBE":"ok"}'
        "#;
        let mut command = crate::command::new_std_command("/bin/sh");
        command
            .args(["-c", script, "sh", &release_path])
            .preserved_fds(vec![release_reader.into()]);

        // A background shell may reopen stdin as /dev/null, so capture on stdout here.
        let (env, output) = capture_test_output(command, 1)?;
        assert!(output.status.success(), "{}", output.status);
        assert_eq!(env, br#"{"PROBE":"ok"}"#);
        // Only the descendant still has the read end. Closing the writer also releases it on error.
        release_writer
            .write_all(b"\n")
            .context("descendant should still hold the environment pipe")?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods, reason = "blocking is fine in a test")]
    fn capture_times_out_and_kills_shell_that_does_not_exit() -> Result<()> {
        use std::time::Instant;

        let directory = tempfile::tempdir()?;
        let pid_file = directory.path().join("child.pid");
        let script = r#"
            sleep 30 </dev/null >/dev/null 2>&1 &
            echo $! > "$1"
            printf '{}' >&0
            wait
        "#;
        let args = [
            "-c".into(),
            script.into(),
            "sh".into(),
            pid_file.to_string_lossy().into_owned(),
        ];
        let start = Instant::now();
        let error = smol::block_on(capture_with_timeout(
            Path::new("/bin/sh"),
            &args,
            directory.path(),
            Duration::from_secs(1),
        ))
        .expect_err("the shell should still be waiting for its child");
        assert!(
            error.downcast_ref::<CaptureTimedOut>().is_some(),
            "{error:#}"
        );
        assert!(start.elapsed() < Duration::from_secs(10));

        let pid = std::fs::read_to_string(pid_file)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            // An orphan can remain a zombie until PID 1 reaps it, especially in containers.
            let output = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()?;
            assert!(
                output.stderr.is_empty(),
                "ps failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let state = String::from_utf8_lossy(&output.stdout);
            if state.trim().is_empty() || state.trim().starts_with('Z') {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "capture left process {} running ({state})",
                pid.trim()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    #[test]
    fn parse_env_error_only_includes_a_bounded_output_excerpt() {
        let output = "x".repeat(DIAGNOSTIC_LIMIT) + "hidden tail";
        let error = parse_env_output(&output, &exit_status(0), String::new, String::new)
            .expect_err("invalid output should not parse")
            .to_string();
        assert!(error.contains("Failed to find JSON"));
        assert!(error.ends_with(" [truncated]"));
        assert!(!error.contains("hidden tail"));
    }

    #[test]
    fn parse_env_output_accepts_valid_env_when_shell_exits_nonzero() {
        let env_json = serde_json::json!({
            "PATH": path!("/usr/bin"),
            "SHELL": path!("/bin/zsh"),
        });
        let env_output = format!("shell startup noise\n{env_json}\nshell shutdown noise");

        let env_map = parse_env_output(
            &env_output,
            &exit_status(1),
            || "shell exited with 1 but environment was captured successfully".to_string(),
            || panic!("failed capture error should not be evaluated for valid environment output"),
        )
        .expect("valid environment output should be returned despite non-zero shell exit");
        assert_eq!(
            env_map.get("PATH").map(String::as_str),
            Some(path!("/usr/bin"))
        );
        assert_eq!(
            env_map.get("SHELL").map(String::as_str),
            Some(path!("/bin/zsh"))
        );
    }
}
