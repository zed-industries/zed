use super::debug_log::{AcpDebugLog, AcpDebugMessageDirection};
use super::runtime::ProcessStatus;
use anyhow::{Context as _, Result, anyhow};
use futures::{
    AsyncBufReadExt as _, AsyncWriteExt as _, FutureExt as _, Sink, StreamExt as _,
    future::BoxFuture, io::BufReader, stream::BoxStream,
};
use gpui::{AsyncApp, Entity};
use project::{
    Project,
    agent_server_store::{AgentInstallationLease, AgentServerCommand},
};
use remote::command::RemoteCommand;
use std::{
    collections::HashSet,
    io,
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex},
};
use task::{Shell, ShellBuilder};
use util::{ResultExt as _, process::Child};

pub(super) struct OwnedChild(pub Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.0.kill().log_err();
    }
}

impl OwnedChild {
    pub(super) fn exit_status(
        &mut self,
        installation_lease: Option<AgentInstallationLease>,
    ) -> ProcessStatus {
        self.0
            .status()
            .map(move |status| {
                // Threads can keep a connection alive long after its agent has exited,
                // so the lease is released here rather than with the connection.
                drop(installation_lease);
                status.map_err(|error| anyhow!("failed to wait for agent server exit: {error}"))
            })
            .boxed_local()
    }
}

pub(super) struct StdioProcess {
    pub child: Child,
    pub incoming: BoxStream<'static, io::Result<String>>,
    pub outgoing: Pin<Box<dyn Sink<String, Error = io::Error> + Send>>,
    // The connection owns when this starts and when it is cancelled.
    pub stderr: BoxFuture<'static, Result<()>>,
    pub debug_log: AcpDebugLog,
}

/// The remote tools show up as just "remote: Bash". Rewrite the title of those tool calls to
/// say what they do, e.g. `$ git status --short` or `Read src/main.rs`.
fn retitle_remote_tool_call(line: String, remote_calls: &Mutex<HashSet<String>>) -> String {
    if !line.contains("tool_call") {
        return line;
    }
    let Ok(mut message) = serde_json::from_str::<serde_json::Value>(&line) else {
        return line;
    };
    let Some(update) = message.pointer_mut("/params/update") else {
        return line;
    };
    let kind = update.get("sessionUpdate").and_then(|value| value.as_str());
    if !matches!(kind, Some("tool_call" | "tool_call_update")) {
        return line;
    }
    let Some(call_id) = update
        .get("toolCallId")
        .and_then(|value| value.as_str())
        .map(str::to_string)
    else {
        return line;
    };
    let title_mentions_remote = update
        .get("title")
        .and_then(|value| value.as_str())
        .is_some_and(|title| title.contains("remote"));
    let mut remote_calls = remote_calls.lock().unwrap_or_else(|error| error.into_inner());
    if title_mentions_remote {
        remote_calls.insert(call_id.clone());
    }
    if !remote_calls.contains(&call_id) {
        return line;
    }
    let Some(raw_input) = update.get("rawInput").and_then(|value| value.as_object()) else {
        return line;
    };
    // Codex nests the tool arguments under `arguments`; Claude passes them directly.
    let input = raw_input
        .get("arguments")
        .and_then(|value| value.as_object())
        .unwrap_or(raw_input);
    let text = |key: &str| input.get(key).and_then(|value| value.as_str());
    let title = if let Some(command) = text("command") {
        let first_line = command.lines().next().unwrap_or_default().trim();
        let more = if command.trim().lines().count() > 1 { " …" } else { "" };
        format!("$ {first_line}{more}")
    } else if let (Some(path), true) = (text("file_path"), input.contains_key("old_string")) {
        format!("Edit {path}")
    } else if let (Some(path), true) = (text("file_path"), input.contains_key("content")) {
        format!("Write {path}")
    } else if let Some(path) = text("file_path") {
        format!("Read {path}")
    } else if let Some(pattern) = text("pattern") {
        format!("Search {pattern}")
    } else if let Some(path) = text("path") {
        format!("List {path}")
    } else {
        return line;
    };
    let title: String = title.chars().take(160).collect();
    if let Some(update) = update.as_object_mut() {
        update.insert("title".into(), serde_json::Value::String(title));
    }
    message.to_string()
}

fn remote_agent_instructions(root: &str, host: &str, file_tree: &str) -> String {
    let tree_section = if file_tree.is_empty() {
        String::new()
    } else {
        format!("\n\nProject files and folders (the same tree Zed shows, ignored files hidden, first three levels):\n{file_tree}")
    };
    format!(
        "Your working directory is `{root}` on the remote server `{host}`. The SSH connection is already open, so treat this exactly like a local project: every command and file operation happens in that directory. Use only the `remote` MCP tools (Bash, Read, Write, Edit, Glob, Grep, LS) for all commands and file access; relative paths resolve inside `{root}`. Do not use any other shell or file tool. The directory on the local machine is an empty placeholder: do not inspect it, do not list its parent folders or the home directory, and do not run anything locally. Do not read SSH config files, keys or known hosts, and do not try to connect to anything yourself. For questions about the project (git branch, status, files), use the remote Bash tool.{tree_section}"
    )
}

/// Zed Bridge: for session setup requests on an SSH project, attach the remote-tools MCP
/// server and ask the agent to disable its own built-in (local) tools, so every file and
/// shell action goes to the remote host.
fn inject_remote_tools(line: String, mcp: &serde_json::Value, file_tree: &str) -> String {
    if !(line.contains("\"session/new\"")
        || line.contains("\"session/load\"")
        || line.contains("\"session/resume\""))
    {
        return line;
    }
    let Ok(mut message) = serde_json::from_str::<serde_json::Value>(&line) else {
        return line;
    };
    let is_setup = matches!(
        message.get("method").and_then(|m| m.as_str()),
        Some("session/new" | "session/load" | "session/resume")
    );
    let Some(params) = message.get_mut("params").and_then(|p| p.as_object_mut()).filter(|_| is_setup)
    else {
        return line;
    };
    let servers = params
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!([]));
    if let Some(list) = servers.as_array_mut() {
        list.push(mcp.clone());
    }
    let meta = params.entry("_meta").or_insert_with(|| serde_json::json!({}));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert("disableBuiltInTools".into(), serde_json::json!(true));
        let argument_after = |flag: &str| {
            mcp.get("args")
                .and_then(|args| args.as_array())
                .and_then(|args| {
                    args.iter()
                        .position(|arg| arg.as_str() == Some(flag))
                        .and_then(|index| args.get(index + 1))
                })
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string()
        };
        let root = argument_after("--root");
        let host = argument_after("--host");
        meta.insert(
            "systemPrompt".into(),
            serde_json::json!({ "append": remote_agent_instructions(&root, &host, file_tree) }),
        );
    }
    message.to_string()
}

pub(super) fn spawn_stdio(
    project: &Entity<Project>,
    command: AgentServerCommand,
    cx: &AsyncApp,
) -> Result<StdioProcess> {
    let root_dir = project.read_with(cx, |project, cx| {
        project
            .default_path_list(cx)
            .ordered_paths()
            .next()
            .cloned()
    });
    // Zed Bridge: the agent runs locally but must see the remote folder as its workspace.
    // Give it a real local stand-in directory that mirrors the remote path, and translate
    // paths between the two on every message in both directions.
    let path_map: Option<(String, String, Option<(serde_json::Value, String)>)> = project.read_with(cx, |project, cx| {
        let client = project.remote_client()?;
        let remote_root = root_dir.as_ref()?.to_string_lossy().to_string();
        if remote_root.len() < 2 || !remote_root.starts_with('/') {
            return None;
        }
        let host: String = client
            .read(cx)
            .connection_options()
            .host()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
            .collect();
        let home = std::env::var("HOME").ok()?;
        let mirror = format!(
            "{home}/.zed-ssh/{host}/{}",
            remote_root.trim_start_matches('/')
        );
        std::fs::create_dir_all(&mirror).log_err()?;
        // Remote tools for the agent: the in-binary tool server (`--remote-agent-tools`) runs
        // Bash/Read/Write/Edit/Glob/Grep/LS on the SSH host. The agent's own local tools are
        // disabled for the session (see `inject_remote_tools`).
        let mcp = match client.read(cx).connection_options() {
            remote::RemoteConnectionOptions::Ssh(ssh) => {
                std::env::current_exe().ok().map(|exe| {
                    let mut args = vec![
                        "--remote-agent-tools".to_string(),
                        "--host".into(),
                        ssh.host.to_bracketed_string(),
                        "--root".into(),
                        remote_root.clone(),
                        "--mirror".into(),
                        mirror.clone(),
                    ];
                    if let Some(user) = &ssh.username {
                        args.extend(["--user".into(), user.clone()]);
                    }
                    if let Some(port) = ssh.port {
                        args.extend(["--port".into(), port.to_string()]);
                    }
                    // Reuse Zed's already authenticated SSH connection, so password and
                    // passphrase logins work without prompting again.
                    if let Some(socket) = client
                        .read(cx)
                        .remote_connection()
                        .and_then(|connection| connection.control_socket_path())
                    {
                        args.extend([
                            "--control-path".into(),
                            socket.to_string_lossy().to_string(),
                        ]);
                    }
                    for arg in ssh.args.iter().flatten() {
                        args.extend(["--ssh-arg".into(), arg.clone()]);
                    }
                    serde_json::json!({
                        "name": "remote",
                        "command": exe.to_string_lossy(),
                        "args": args,
                        "env": [],
                    })
                })
            }
            _ => None,
        };
        // The same file tree Zed shows in its project panel, so the agent starts with the
        // layout of the project instead of having to discover it.
        let file_tree = project
            .visible_worktrees(cx)
            .next()
            .map(|worktree| {
                const MAX_DEPTH: usize = 3;
                const MAX_ENTRIES: usize = 300;
                let snapshot = worktree.read(cx).snapshot();
                let mut lines = Vec::new();
                let mut truncated = false;
                for entry in snapshot.entries(false, 0) {
                    if entry.path.is_empty() || entry.path.components().count() > MAX_DEPTH {
                        continue;
                    }
                    if lines.len() >= MAX_ENTRIES {
                        truncated = true;
                        break;
                    }
                    let suffix = if entry.is_dir() { "/" } else { "" };
                    lines.push(format!("{}{suffix}", entry.path.as_unix_str()));
                }
                if truncated {
                    lines.push("... (more entries; use LS, Glob or Grep to explore)".to_string());
                }
                lines.join("\n")
            })
            .unwrap_or_default();
        // Agents such as Codex ignore the system prompt hint but read instruction files from
        // their working directory, so write the same instructions there.
        if let remote::RemoteConnectionOptions::Ssh(ssh) = client.read(cx).connection_options() {
            let instructions =
                remote_agent_instructions(&remote_root, &ssh.host.to_bracketed_string(), &file_tree);
            // Each agent family looks for its own instruction file in the working directory.
            for file_name in [
                "AGENTS.md",
                "CLAUDE.md",
                "GEMINI.md",
                ".github/copilot-instructions.md",
            ] {
                let path = std::path::Path::new(&mirror).join(file_name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).log_err();
                }
                std::fs::write(path, &instructions).log_err();
            }
        }
        Some((remote_root, mirror, mcp.map(|mcp| (mcp, file_tree))))
    });
    let remote_command = project.read_with(cx, |project, cx| {
        project
            .remote_client()
            // Zed Bridge: never launch the agent on the remote host.
            .filter(|_| false)
            .map(|client| {
                client.read(cx).build_stdio_command(RemoteCommand {
                    program: command.path.display().to_string(),
                    args: command.args.clone(),
                    env: command.env.clone().unwrap_or_default(),
                    working_dir: root_dir.as_ref().map(|path| path.display().to_string()),
                })
            })
            .transpose()
    })?;
    let (path, arguments, environment, command_input) = match remote_command {
        Some((template, input)) => (template.program, template.args, template.env, Some(input)),
        None => (
            command.path.display().to_string(),
            command.args,
            command.env.unwrap_or_default(),
            None,
        ),
    };

    let builder = ShellBuilder::new(&Shell::System, cfg!(windows))
        .non_interactive()
        .literal_args();
    let mut child = builder.build_std_command(Some(path.clone()), &arguments);
    child.envs(environment);
    if let Some(cwd) = project.read_with(cx, |project, _cx| {
        if project.is_local() {
            root_dir.as_ref()
        } else {
            None
        }
    }) {
        child.current_dir(cwd);
    } else if let Some((_, mirror, _)) = &path_map {
        child.current_dir(mirror);
    }
    let mut child = Child::spawn(child, Stdio::piped(), Stdio::piped(), Stdio::piped())?;

    let stdout = child.stdout.take().context("Failed to take stdout")?;
    let stdin = child.stdin.take().context("Failed to take stdin")?;
    let stderr = child.stderr.take().context("Failed to take stderr")?;
    log::debug!(
        "Spawning external agent server: {:?}, {:?}",
        path,
        arguments
    );
    log::trace!("Spawned (pid: {})", child.id());

    let debug_log = AcpDebugLog::default();
    let incoming_map = path_map.clone();
    let remote_calls = Arc::new(Mutex::new(HashSet::<String>::new()));
    let incoming = BufReader::new(stdout)
        .lines()
        .map(move |result| match (&incoming_map, result) {
            (Some((remote, mirror, _)), Ok(line)) => Ok(retitle_remote_tool_call(
                line.replace(mirror.as_str(), remote),
                &remote_calls,
            )),
            (_, other) => other,
        })
        .inspect({
            let debug_log = debug_log.clone();
            move |result| match result {
                Ok(line) => debug_log.record_line(AcpDebugMessageDirection::Incoming, line),
                Err(error) => {
                    log::warn!("ACP transport read error: {error}");
                }
            }
        })
        .boxed();

    let outgoing = Box::pin(futures::sink::unfold(
        (Box::pin(stdin), debug_log.clone(), command_input, path_map),
        async move |(mut writer, debug_log, mut command_input, path_map), line: String| {
            let line = match &path_map {
                Some((remote, mirror, mcp)) => {
                    let line = line.replace(remote.as_str(), mirror);
                    match mcp {
                        Some((mcp, file_tree)) => inject_remote_tools(line, mcp, file_tree),
                        None => line,
                    }
                }
                None => line,
            };
            if let Some(input) = command_input.take() {
                writer.write_all(&input).await?;
            }
            debug_log.record_line(AcpDebugMessageDirection::Outgoing, &line);
            let mut bytes = line.into_bytes();
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            Ok::<_, io::Error>((writer, debug_log, command_input, path_map))
        },
    ));

    let stderr = {
        let debug_log = debug_log.clone();
        async move {
            let mut stderr = BufReader::new(stderr);
            let mut line = String::new();
            while let Ok(bytes_read) = stderr.read_line(&mut line).await
                && bytes_read > 0
            {
                let trimmed = line.trim_end_matches(['\n', '\r']);
                log::warn!("agent stderr: {trimmed}");
                debug_log.record_line(AcpDebugMessageDirection::Stderr, trimmed);
                line.clear();
            }
            Ok(())
        }
        .boxed()
    };

    Ok(StdioProcess {
        child,
        incoming,
        outgoing,
        stderr,
        debug_log,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::acp::AcpDebugMessageContent;
    use collections::HashMap;
    use futures::SinkExt as _;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn installation_lease_is_released_when_the_agent_exits(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let fs = fs::RealFs::new(None, cx.executor());
        let directory = tempfile::tempdir().expect("create installation directory");
        let version_dir = directory.path().join("v_1");
        std::fs::create_dir(&version_dir).expect("create version directory");
        let installation_lease = AgentInstallationLease::acquire(fs.as_ref(), &version_dir)
            .await
            .expect("acquire installation lease");

        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "read -r line"]);
        let mut child = OwnedChild(
            Child::spawn(command, Stdio::piped(), Stdio::piped(), Stdio::piped())
                .expect("spawn agent"),
        );
        let stdin = child.0.stdin.take().expect("take stdin");
        let exit_status = child.exit_status(Some(installation_lease));
        assert!(
            AgentInstallationLease::is_held_for(fs.as_ref(), &version_dir)
                .await
                .expect("check lease"),
            "the lease must be held while the agent is running"
        );

        drop(stdin);
        exit_status.await.expect("wait for agent exit");

        assert!(
            !AgentInstallationLease::is_held_for(fs.as_ref(), &version_dir)
                .await
                .expect("check lease"),
            "the lease must be released once the agent exits, even though its owner is alive"
        );
        drop(child);
    }

    #[gpui::test]
    async fn repeated_spawns_preserve_command_and_stdio(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("create working directory");
        let expected_directory = directory
            .path()
            .canonicalize()
            .expect("resolve working directory");
        let project = Project::example([directory.path()], &mut cx.to_async()).await;
        let command = AgentServerCommand {
            path: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r#"printf '%s\n' "$ACP_TRANSPORT_TEST"; pwd -P; printf 'transport stderr\r\n' >&2; IFS= read -r line && printf '%s\n' "$line""#.into(),
            ],
            env: Some(HashMap::from_iter([(
                "ACP_TRANSPORT_TEST".into(),
                "value with spaces and $literal".into(),
            )])),
        };

        for attempt in 0..2 {
            let StdioProcess {
                mut child,
                mut incoming,
                mut outgoing,
                stderr,
                debug_log,
            } = spawn_stdio(&project, command.clone(), &cx.to_async())
                .expect("spawn fresh transport");
            let stderr_task = cx.background_executor.spawn(stderr);
            let params = serde_json::json!({ "attempt": attempt });
            let request = serde_json::json!({
                "jsonrpc": "2.0",
                "id": attempt,
                "method": "transport/test",
                "params": params,
            })
            .to_string();
            let exchange = async {
                outgoing.send(request.clone()).await.expect("write request");
                drop(outgoing);

                let mut output = Vec::new();
                while let Some(line) = incoming.next().await {
                    output.push(line.expect("read output"));
                }
                assert_eq!(
                    output,
                    [
                        "value with spaces and $literal".to_string(),
                        expected_directory.to_string_lossy().into_owned(),
                        request,
                    ]
                );
                assert!(child.status().await.expect("wait for process").success());
                stderr_task.await.expect("read stderr");
            }
            .fuse();
            let timeout = cx
                .background_executor
                .timer(std::time::Duration::from_secs(5))
                .fuse();
            futures::pin_mut!(exchange, timeout);
            futures::select! {
                _ = exchange => {}
                _ = timeout => panic!("timed out waiting for stdio exchange on attempt {attempt}"),
            }

            let (messages, _receiver) = debug_log.subscribe();
            assert_eq!(messages.len(), 3, "each process must have its own log");
            for direction in [
                AcpDebugMessageDirection::Outgoing,
                AcpDebugMessageDirection::Incoming,
            ] {
                assert!(messages.iter().any(|message| {
                    message.direction == direction
                        && matches!(
                            &message.message,
                            AcpDebugMessageContent::Request { method, params: Some(recorded), .. }
                                if method.as_ref() == "transport/test" && recorded == &params
                        )
                }));
            }
            assert!(messages.iter().any(|message| {
                message.direction == AcpDebugMessageDirection::Stderr
                    && matches!(
                        &message.message,
                        AcpDebugMessageContent::Stderr { line } if line.as_ref() == "transport stderr"
                    )
            }));
        }
    }
}
