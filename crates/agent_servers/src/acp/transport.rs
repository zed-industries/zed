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
use std::{io, pin::Pin, process::Stdio};
use task::{Shell, ShellBuilder};
use util::{ResultExt as _, path_list::PathList, process::Child};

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

pub(super) fn spawn_stdio(
    project: &Entity<Project>,
    command: AgentServerCommand,
    work_dirs: Option<PathList>,
    cx: &AsyncApp,
) -> Result<StdioProcess> {
    let root_dir = work_dirs
        .map(|work_dirs| work_dirs.ordered_paths().next().cloned())
        .unwrap_or_else(|| {
            project.read_with(cx, |project, cx| {
                project
                    .default_path_list(cx)
                    .ordered_paths()
                    .next()
                    .cloned()
            })
        });
    let root_dir = root_dir.ok_or_else(|| {
        anyhow!("Cannot start an external agent without a project working directory")
    })?;
    let remote_command = project.read_with(cx, |project, cx| {
        project
            .remote_client()
            .map(|client| {
                client.read(cx).build_stdio_command(RemoteCommand {
                    program: command.path.display().to_string(),
                    args: command.args.clone(),
                    env: command.env.clone().unwrap_or_default(),
                    working_dir: Some(root_dir.display().to_string()),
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
            Some(&root_dir)
        } else {
            None
        }
    }) {
        child.current_dir(cwd);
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
    let incoming = BufReader::new(stdout)
        .lines()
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
        (Box::pin(stdin), debug_log.clone(), command_input),
        async move |(mut writer, debug_log, mut command_input), line: String| {
            if let Some(input) = command_input.take() {
                writer.write_all(&input).await?;
            }
            debug_log.record_line(AcpDebugMessageDirection::Outgoing, &line);
            let mut bytes = line.into_bytes();
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            Ok::<_, io::Error>((writer, debug_log, command_input))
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
    use std::path::Path;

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
            } = spawn_stdio(&project, command.clone(), None, &cx.to_async())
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

    #[gpui::test]
    async fn standalone_file_spawn_and_retry_use_the_retained_parent_directory(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        cx.executor().allow_parking();
        let expected_directory = Path::new("/tmp").canonicalize().expect("resolve directory");
        let alternate_directory = Path::new("/tmp/later-project");
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/tmp",
            serde_json::json!({ "notes.txt": "", "later-project": {} }),
        )
        .await;
        let project = Project::test(fs, std::iter::empty::<&Path>(), cx).await;
        let (_single_file_worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/tmp/notes.txt", false, cx)
            })
            .await
            .expect("open standalone file");
        let default_work_dirs = project.read_with(cx, |project, cx| {
            project
                .default_path_list(cx)
                .ordered_paths()
                .cloned()
                .collect::<Vec<_>>()
        });
        assert_eq!(default_work_dirs, vec![expected_directory.clone()]);
        let command = AgentServerCommand {
            path: "/bin/sh".into(),
            args: vec!["-c".into(), "pwd -P; IFS= read -r line".into()],
            env: None,
        };

        for attempt in 0..2 {
            let work_dirs = (attempt == 1).then(|| PathList::new(&[expected_directory.as_path()]));
            let StdioProcess {
                mut child,
                mut incoming,
                mut outgoing,
                stderr,
                ..
            } = spawn_stdio(&project, command.clone(), work_dirs, &cx.to_async())
                .expect("spawn agent process");
            let stderr_task = cx.background_executor.spawn(stderr);
            let working_directory = incoming
                .next()
                .await
                .expect("agent emitted cwd")
                .expect("read agent cwd");
            assert_eq!(working_directory, expected_directory.to_string_lossy());
            outgoing.send("done".into()).await.expect("finish command");
            drop(outgoing);
            assert!(child.status().await.expect("wait for process").success());
            stderr_task.await.expect("read stderr");

            if attempt == 0 {
                project
                    .update(cx, |project, cx| {
                        project.find_or_create_worktree(alternate_directory, true, cx)
                    })
                    .await
                    .expect("open later folder project");
            }
        }
    }

    #[gpui::test]
    async fn root_level_file_rejects_external_spawn_before_process_creation(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_file("/notes.txt", Vec::new()).await;
        let project = Project::test(fs, std::iter::empty::<&Path>(), cx).await;
        let (_worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/notes.txt", false, cx)
            })
            .await
            .expect("open root-level file");
        let marker_directory = tempfile::tempdir().expect("create marker directory");
        let marker = marker_directory.path().join("spawned");
        let command = AgentServerCommand {
            path: "/bin/sh".into(),
            args: vec!["-c".into(), format!("touch '{}'", marker.display())],
            env: None,
        };

        let result = spawn_stdio(&project, command.clone(), None, &cx.to_async());
        assert!(result.is_err(), "root-level file must not start an agent");
        assert!(
            spawn_stdio(&project, command, Some(PathList::default()), &cx.to_async()).is_err(),
            "an empty retained path list must not fall back to a project or home directory"
        );
        assert!(!marker.exists(), "agent command ran before cwd validation");
    }
}
