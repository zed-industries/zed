use crate::HeadlessProject;
use anyhow::{Context as _, Result, anyhow};
use collections::{HashMap, IndexSet};
use futures::{
    AsyncWriteExt as _, FutureExt as _,
    future::{Fuse, FusedFuture as _},
    select,
    stream::FuturesUnordered,
};
use gpui::{BackgroundExecutor, Entity};
use net::async_net::{UnixListener, UnixStream};
use remote::command::RemoteCommand;
use rpc::{AnyProtoClient, TypedEnvelope, proto};
use smol::io::AsyncReadExt as _;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::Write as _,
    os::{
        fd::AsFd,
        unix::{
            ffi::{OsStrExt as _, OsStringExt as _},
            fs::{DirBuilderExt as _, FileTypeExt as _},
            process::CommandExt as _,
        },
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use thiserror::Error;

#[derive(Default)]
pub struct StagedCommands {
    commands: parking_lot::Mutex<StagedCommandsState>,
}

impl StagedCommands {
    pub fn stage(&self, token: &str, command: &RemoteCommand) -> Result<()> {
        anyhow::ensure!(
            !token.is_empty()
                && token.len() <= STAGED_COMMAND_TOKEN_MAX_LEN
                && !token.contains('\n'),
            "invalid staged command token"
        );
        let frame = command.encode()?;
        let mut state = self.commands.lock();
        if state.consumed.contains(token) || state.entries.contains_key(token) {
            return Ok(());
        }
        let pending_bytes = state.entries.values().map(Vec::len).sum::<usize>();
        anyhow::ensure!(
            state.entries.len() < STAGED_COMMANDS_MAX_COUNT
                && pending_bytes
                    .saturating_add(state.in_flight_bytes)
                    .saturating_add(frame.len())
                    <= STAGED_COMMANDS_MAX_BYTES,
            "Too many remote commands are waiting to start"
        );
        state.entries.insert(token.to_owned(), frame);
        Ok(())
    }

    pub fn take(&self, token: &str) -> Option<Vec<u8>> {
        let mut state = self.commands.lock();
        Self::take_locked(&mut state, token)
    }

    fn take_in_flight(&self, token: &str) -> Option<TakenCommand<'_>> {
        let mut state = self.commands.lock();
        let frame = Self::take_locked(&mut state, token)?;
        state.in_flight_bytes = state.in_flight_bytes.saturating_add(frame.len());
        Some(TakenCommand {
            staged_commands: self,
            frame,
        })
    }

    fn take_locked(state: &mut StagedCommandsState, token: &str) -> Option<Vec<u8>> {
        let frame = state.entries.remove(token)?;
        state.consumed.insert(token.to_owned());
        if state.consumed.len() > STAGED_COMMANDS_MAX_CONSUMED {
            state.consumed.shift_remove_index(0);
        }
        Some(frame)
    }

    pub fn release(&self, token: &str) {
        let mut state = self.commands.lock();
        state.entries.remove(token);
        state.consumed.shift_remove(token);
    }

    pub async fn serve(&self, listener: UnixListener, executor: &BackgroundExecutor) {
        let mut connections = FuturesUnordered::new();
        let mut accept_pause = Fuse::<gpui::Timer>::terminated();
        loop {
            let can_accept =
                connections.len() < STAGED_COMMAND_MAX_CONNECTIONS && accept_pause.is_terminated();
            let mut accept = std::pin::pin!(if can_accept {
                listener.accept().fuse()
            } else {
                Fuse::terminated()
            });
            select! {
                accepted = accept => match accepted {
                    Ok((stream, _)) => connections.push(self.serve_connection(stream, executor)),
                    Err(error) => {
                        log::error!("failed to accept a staged command connection: {error:?}");
                        accept_pause = executor.timer(STAGED_COMMAND_ACCEPT_RETRY_DELAY).fuse();
                    }
                },
                () = accept_pause => {}
                () = futures::StreamExt::select_next_some(&mut connections) => {}
            }
        }
    }

    async fn serve_connection(&self, stream: UnixStream, executor: &BackgroundExecutor) {
        let result = smol::future::or(self.answer(stream), async {
            executor.timer(STAGED_COMMAND_SERVE_TIMEOUT).await;
            Err(anyhow!("timed out"))
        })
        .await;
        if let Err(error) = result {
            log::warn!("failed to serve a staged command: {error:#}");
        }
    }

    async fn answer(&self, mut stream: UnixStream) -> Result<()> {
        ensure_same_user(&stream)?;
        let mut token = Vec::new();
        let mut byte = [0];
        loop {
            stream
                .read_exact(&mut byte)
                .await
                .context("reading staged command token")?;
            if byte[0] == b'\n' {
                break;
            }
            token.push(byte[0]);
            anyhow::ensure!(
                token.len() <= STAGED_COMMAND_TOKEN_MAX_LEN,
                "staged command token is too long"
            );
        }
        let token = String::from_utf8(token).context("invalid staged command token")?;
        let taken = self
            .take_in_flight(&token)
            .context("unknown staged command token")?;
        stream.write_all(&taken.frame).await?;
        Ok(())
    }
}

#[derive(Debug, Error)]
#[error("Failed to execute {program}")]
pub struct ExecuteCommandError {
    program: String,
    #[source]
    source: std::io::Error,
}

impl ExecuteCommandError {
    pub fn to_exit_code(&self) -> i32 {
        if self.source.kind() == std::io::ErrorKind::NotFound {
            127
        } else {
            126
        }
    }
}

pub fn capture_inherited_signals() {
    let mut sigpipe = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    let sigpipe_ignored =
        unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), sigpipe.as_mut_ptr()) } == 0
            && unsafe { sigpipe.assume_init() }.sa_sigaction == libc::SIG_IGN;
    if let Ok(mask) = nix::sys::signal::SigSet::thread_get_mask() {
        INHERITED_SIGNALS
            .set(InheritedSignals {
                sigpipe_ignored,
                mask,
            })
            .ok();
    }
}

pub(crate) fn execute_command(staged: Option<(String, String)>) -> Result<()> {
    let descriptor = match staged {
        Some((socket, token)) => fetch_staged_command(decode_exec_socket(&socket)?, token)?,
        None => {
            let mut stdin = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
            RemoteCommand::read(&mut stdin)?
        }
    };
    Err(exec_in_place(descriptor))
}

pub(crate) fn handle_staged_command_requests(
    project: &Entity<HeadlessProject>,
    client: &AnyProtoClient,
    exec_socket: Result<(UnixListener, PathBuf), String>,
    executor: &BackgroundExecutor,
) {
    let staged_commands = Arc::new(StagedCommands::default());
    let encoded_socket = exec_socket.map(|(listener, socket_path)| {
        let encoded_path = encode_exec_socket(&socket_path);
        let staged_commands = staged_commands.clone();
        let serve_executor = executor.clone();
        executor
            .spawn(async move { staged_commands.serve(listener, &serve_executor).await })
            .detach();
        encoded_path
    });
    client.add_entity_message_handler({
        let staged_commands = staged_commands.clone();
        move |_: Entity<HeadlessProject>,
              envelope: TypedEnvelope<proto::ReleaseStagedCommand>,
              _| {
            staged_commands.release(&envelope.payload.token);
            async { Ok(()) }
        }
    });
    client.add_request_handler(
        project.downgrade(),
        move |_, envelope: TypedEnvelope<proto::StageRemoteCommand>, _| {
            let result = match &encoded_socket {
                Ok(encoded_path) => {
                    let command = RemoteCommand {
                        program: envelope.payload.program,
                        args: envelope.payload.args,
                        env: envelope.payload.env.into_iter().collect(),
                        working_dir: None,
                    };
                    staged_commands
                        .stage(&envelope.payload.token, &command)
                        .map(|()| proto::StageRemoteCommandResponse {
                            socket_path: encoded_path.clone(),
                        })
                }
                Err(error) => Err(anyhow!(
                    "Remote command staging is unavailable on the server: {error}"
                )),
            };
            futures::future::ready(result)
        },
    );
}

pub(crate) fn ensure_same_user(socket: impl AsFd) -> Result<()> {
    let peer_uid = peer_uid(socket).context("reading the socket peer credentials")?;
    let uid = nix::unistd::geteuid().as_raw();
    anyhow::ensure!(
        peer_uid == uid,
        "socket peer runs as user {peer_uid}, expected {uid}"
    );
    Ok(())
}

pub(crate) fn exec_socket_path(server_dir: &Path, pid: u32) -> PathBuf {
    server_dir.join(format!("e{pid}")).join("s")
}

pub(crate) fn bind_exec_socket(socket_path: PathBuf) -> Result<(UnixListener, PathBuf)> {
    let absolute_path = std::path::absolute(&socket_path)
        .with_context(|| format!("failed to resolve exec socket path {socket_path:?}"))?;
    let exec_dir = absolute_path
        .parent()
        .context("exec socket path has no parent directory")?;
    let create_exec_dir = || std::fs::DirBuilder::new().mode(0o700).create(exec_dir);
    if let Err(error) = create_exec_dir() {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error)
                .with_context(|| format!("failed to create exec socket directory {exec_dir:?}"));
        }
        remove_exec_socket(&absolute_path);
        create_exec_dir()
            .with_context(|| format!("failed to create exec socket directory {exec_dir:?}"))?;
    }
    let listener = UnixListener::bind(&socket_path).map_err(|error| {
        std::fs::remove_dir(exec_dir).ok();
        anyhow::Error::from(error).context("failed to bind exec socket")
    })?;
    Ok((listener, absolute_path))
}

pub(crate) fn remove_exec_socket(socket_path: &Path) {
    let Some(exec_dir) = socket_path.parent() else {
        return;
    };
    let Ok(exec_dir_metadata) = exec_dir.symlink_metadata() else {
        return;
    };
    if !exec_dir_metadata.is_dir() {
        log::warn!("not removing {exec_dir:?}: it is not a directory");
        return;
    }
    if socket_path
        .symlink_metadata()
        .is_ok_and(|socket| socket.file_type().is_socket())
        && let Err(error) = std::fs::remove_file(socket_path)
    {
        log::warn!("failed to remove {socket_path:?}: {error}");
    }
    if let Err(error) = std::fs::remove_dir(exec_dir) {
        log::warn!("failed to remove {exec_dir:?}: {error}");
    }
}

const DEFAULT_PATH: &str = "/usr/local/bin:/bin:/usr/bin";

const STAGED_COMMAND_SERVE_TIMEOUT: Duration = Duration::from_secs(5);

const STAGED_COMMAND_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

const STAGED_COMMAND_TOKEN_MAX_LEN: usize = 64;

const STAGED_COMMAND_MAX_CONNECTIONS: usize = 16;

const STAGED_COMMAND_ACCEPT_RETRY_DELAY: Duration = Duration::from_secs(1);

const STAGED_COMMANDS_MAX_COUNT: usize = 1024;

const STAGED_COMMANDS_MAX_CONSUMED: usize = 4096;

const STAGED_COMMANDS_MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct StagedCommandsState {
    entries: HashMap<String, Vec<u8>>,
    in_flight_bytes: usize,
    consumed: IndexSet<String>,
}

struct TakenCommand<'a> {
    staged_commands: &'a StagedCommands,
    frame: Vec<u8>,
}

impl Drop for TakenCommand<'_> {
    fn drop(&mut self) {
        let mut state = self.staged_commands.commands.lock();
        state.in_flight_bytes = state.in_flight_bytes.saturating_sub(self.frame.len());
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(socket: impl AsFd) -> nix::Result<u32> {
    let credentials =
        nix::sys::socket::getsockopt(&socket, nix::sys::socket::sockopt::PeerCredentials)?;
    Ok(credentials.uid())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peer_uid(socket: impl AsFd) -> nix::Result<u32> {
    let (uid, _) = nix::unistd::getpeereid(socket)?;
    Ok(uid.as_raw())
}

fn encode_exec_socket(socket_path: &Path) -> String {
    socket_path
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn decode_exec_socket(encoded: &str) -> Result<PathBuf> {
    let invalid = || anyhow!("invalid exec socket address {encoded:?}");
    if !encoded.len().is_multiple_of(2) || !encoded.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let bytes = (0..encoded.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&encoded[index..index + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid())?;
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn fetch_staged_command(socket_path: PathBuf, token: String) -> Result<RemoteCommand> {
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            result_tx
                .send(read_staged_command(&socket_path, &token))
                .ok();
        })
        .context("Failed to start staged command fetch thread")?;
    result_rx
        .recv_timeout(STAGED_COMMAND_FETCH_TIMEOUT)
        .with_context(|| {
            format!(
                "Failed to fetch the staged command within {} seconds",
                STAGED_COMMAND_FETCH_TIMEOUT.as_secs()
            )
        })?
}

fn read_staged_command(socket_path: &Path, token: &str) -> Result<RemoteCommand> {
    let mut stream = connect_exec_socket(socket_path)
        .with_context(|| format!("Failed to connect to {socket_path:?}"))?;
    ensure_same_user(&stream).with_context(|| format!("Failed to authenticate {socket_path:?}"))?;
    stream.write_all(format!("{token}\n").as_bytes())?;
    RemoteCommand::read(&mut stream).context("Failed to fetch the staged command")
}

fn connect_exec_socket(socket_path: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    match std::os::unix::net::UnixStream::connect(socket_path) {
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
            let (Some(directory), Some(name)) = (socket_path.parent(), socket_path.file_name())
            else {
                return Err(error);
            };
            let original_directory = std::env::current_dir()?;
            std::env::set_current_dir(directory)?;
            let stream = std::os::unix::net::UnixStream::connect(name);
            std::env::set_current_dir(original_directory)?;
            stream
        }
        result => result,
    }
}

fn exec_in_place(descriptor: RemoteCommand) -> anyhow::Error {
    let working_dir = descriptor
        .working_dir
        .as_deref()
        .map(|working_dir| shellexpand::tilde(working_dir).into_owned());
    if let Some(working_dir) = &working_dir
        && let Err(error) = std::env::set_current_dir(working_dir)
    {
        return anyhow::Error::from(error)
            .context(format!("Failed to change directory to {working_dir}"));
    }
    let source = exec_with_script_fallback(&descriptor, working_dir.as_deref(), |mut command| {
        command.exec()
    });
    ExecuteCommandError {
        program: descriptor.program,
        source,
    }
    .into()
}

struct InheritedSignals {
    sigpipe_ignored: bool,
    mask: nix::sys::signal::SigSet,
}

static INHERITED_SIGNALS: std::sync::OnceLock<InheritedSignals> = std::sync::OnceLock::new();

fn restore_inherited_signals() -> std::io::Result<()> {
    if let Some(inherited) = INHERITED_SIGNALS.get() {
        if inherited.sigpipe_ignored {
            unsafe {
                nix::sys::signal::signal(
                    nix::sys::signal::Signal::SIGPIPE,
                    nix::sys::signal::SigHandler::SigIgn,
                )
            }?;
        }
        inherited.mask.thread_set_mask()?;
    }
    Ok(())
}

fn exec_with_script_fallback(
    descriptor: &RemoteCommand,
    working_dir: Option<&str>,
    mut exec: impl FnMut(std::process::Command) -> std::io::Error,
) -> std::io::Error {
    let error = exec(exec_command(
        descriptor,
        working_dir,
        &descriptor.program,
        &descriptor.args,
    ));
    if error.raw_os_error() != Some(libc::ENOEXEC) {
        return error;
    }
    let path = descriptor
        .env
        .get("PATH")
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    for candidate in script_candidates(&descriptor.program, path.as_deref()) {
        let candidate_error = exec(exec_command(
            descriptor,
            working_dir,
            &candidate,
            &descriptor.args,
        ));
        match candidate_error.raw_os_error() {
            Some(libc::ENOEXEC) => {
                let args = std::iter::once(candidate.into_os_string())
                    .chain(descriptor.args.iter().map(OsString::from))
                    .collect::<Vec<_>>();
                return exec(exec_command(descriptor, working_dir, "/bin/sh", &args));
            }
            Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES) => {}
            _ => return candidate_error,
        }
    }
    error
}

fn script_candidates(program: &str, path: Option<&OsStr>) -> Vec<PathBuf> {
    let explicit = |candidate: PathBuf| {
        if candidate.is_absolute() {
            candidate
        } else {
            Path::new(".").join(candidate)
        }
    };
    if program.contains('/') {
        return vec![explicit(PathBuf::from(program))];
    }
    path.unwrap_or(OsStr::new(DEFAULT_PATH))
        .as_bytes()
        .split(|byte| *byte == b':')
        .map(|directory| explicit(Path::new(OsStr::from_bytes(directory)).join(program)))
        .collect()
}

fn exec_command(
    descriptor: &RemoteCommand,
    working_dir: Option<&str>,
    program: impl AsRef<OsStr>,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.args(args);
    if let Some(working_dir) = working_dir {
        command.env("PWD", working_dir);
    }
    command.envs(&descriptor.env);
    unsafe { command.pre_exec(restore_inherited_signals) };
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt as _, time::Instant};

    #[test]
    fn staged_commands_are_taken_once_and_refused_at_capacity() -> Result<()> {
        let staged_commands = StagedCommands::default();
        let command = RemoteCommand {
            program: String::from("sh"),
            args: vec![String::from("-l")],
            env: HashMap::from_iter([(String::from("API_KEY"), String::from("secret"))]),
            working_dir: None,
        };
        let frame = command.encode()?;
        staged_commands.stage("token", &command)?;
        staged_commands.stage(
            "token",
            &RemoteCommand {
                program: String::from("replaced"),
                args: Vec::new(),
                env: HashMap::default(),
                working_dir: None,
            },
        )?;
        assert_eq!(staged_commands.take("unknown"), None);
        assert_eq!(staged_commands.take("token"), Some(frame.clone()));
        assert_eq!(staged_commands.take("token"), None);
        staged_commands.stage("token", &command)?;
        assert_eq!(staged_commands.take("token"), None);
        staged_commands.release("token");
        staged_commands.stage("token", &command)?;
        assert_eq!(staged_commands.take("token"), Some(frame.clone()));
        staged_commands.release("token");

        let consumed_tokens = (0..=STAGED_COMMANDS_MAX_CONSUMED)
            .map(|index| format!("consumed {index}"))
            .collect::<Vec<_>>();
        for token in consumed_tokens
            .iter()
            .map(String::as_str)
            .chain(["later 1", "later 2"])
        {
            staged_commands.stage(token, &command)?;
            staged_commands.take(token);
            if token == consumed_tokens[STAGED_COMMANDS_MAX_CONSUMED] {
                staged_commands.release(&consumed_tokens[1]);
            }
        }
        for token in &consumed_tokens[..4] {
            staged_commands.stage(token, &command)?;
        }
        assert_eq!(
            consumed_tokens[..4]
                .iter()
                .map(|token| staged_commands.take(token).is_some())
                .collect::<Vec<_>>(),
            [true, true, true, false]
        );

        let tokens = (0..STAGED_COMMANDS_MAX_COUNT)
            .map(|index| index.to_string())
            .collect::<Vec<_>>();
        for token in &tokens {
            staged_commands.stage(token, &command)?;
        }
        staged_commands.stage(&tokens[0], &command)?;
        assert_eq!(
            staged_commands
                .stage("extra", &command)
                .map_err(|error| error.to_string()),
            Err(String::from(
                "Too many remote commands are waiting to start"
            ))
        );
        assert_eq!(staged_commands.take(&tokens[0]), Some(frame));
        staged_commands.stage("extra", &command)?;

        let staged_commands = StagedCommands::default();
        let large_command = RemoteCommand {
            program: "a".repeat(STAGED_COMMANDS_MAX_BYTES / 2 - 1024),
            args: Vec::new(),
            env: HashMap::default(),
            working_dir: None,
        };
        staged_commands.stage("large 1", &large_command)?;
        staged_commands.stage("large 2", &large_command)?;
        assert_eq!(
            staged_commands
                .stage("large 3", &large_command)
                .map_err(|error| error.to_string()),
            Err(String::from(
                "Too many remote commands are waiting to start"
            ))
        );
        let in_flight = staged_commands
            .take_in_flight("large 1")
            .context("missing in-flight command")?;
        assert_eq!(
            staged_commands
                .stage("large 3", &large_command)
                .map_err(|error| error.to_string()),
            Err(String::from(
                "Too many remote commands are waiting to start"
            ))
        );
        drop(in_flight);
        staged_commands.stage("large 3", &large_command)?;
        Ok(())
    }

    #[test]
    fn exec_socket_directory_is_private_and_never_reused() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let socket_path = exec_socket_path(directory.path(), 7);
        let exec_dir = socket_path
            .parent()
            .context("missing exec socket directory")?
            .to_path_buf();
        std::fs::create_dir(&exec_dir)?;
        let (_listener, bound_path) = bind_exec_socket(socket_path.clone())?;
        assert_eq!(bound_path, socket_path);
        assert_eq!(
            std::fs::metadata(&exec_dir)?.permissions().mode() & 0o777,
            0o700
        );
        remove_exec_socket(&socket_path);
        assert!(!exec_dir.exists());

        std::fs::create_dir(&exec_dir)?;
        std::fs::write(exec_dir.join("unrelated"), "")?;
        assert_eq!(
            bind_exec_socket(socket_path)
                .err()
                .map(|error| error.to_string()),
            Some(format!(
                "failed to create exec socket directory {exec_dir:?}"
            ))
        );
        Ok(())
    }

    #[test]
    fn exec_socket_address_is_lossless() {
        let socket_path = Path::new(OsStr::from_bytes(b"/home/\xff/server_state/id/exec/sock"));
        assert_eq!(
            [
                decode_exec_socket(&encode_exec_socket(socket_path)).ok(),
                decode_exec_socket("2f7").ok(),
                decode_exec_socket("+f").ok(),
            ],
            [Some(socket_path.to_path_buf()), None, None]
        );
    }

    #[test]
    fn stalled_exec_socket_connection_does_not_delay_others() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let socket_path = directory.path().join("exec").join("sock");
        let (listener, _) = bind_exec_socket(socket_path.clone())?;
        let staged_commands = Arc::new(StagedCommands::default());
        let executor = gpui::ForegroundExecutor::new(Arc::new(gpui::ThreadedDispatcher::new()))
            .background_executor();
        let _server = executor.spawn({
            let staged_commands = staged_commands.clone();
            let executor = executor.clone();
            async move { staged_commands.serve(listener, &executor).await }
        });
        let command = RemoteCommand {
            program: String::from("sh"),
            args: Vec::new(),
            env: HashMap::from_iter([(String::from("API_KEY"), String::from("secret"))]),
            working_dir: None,
        };
        staged_commands.stage("token", &command)?;
        let started = Instant::now();
        let _stalled = std::os::unix::net::UnixStream::connect(&socket_path)?;
        let mut delayed = std::os::unix::net::UnixStream::connect(&socket_path)?;
        delayed.set_read_timeout(Some(STAGED_COMMAND_FETCH_TIMEOUT))?;
        std::thread::sleep(Duration::from_millis(100));
        delayed.write_all(b"token\n")?;
        let fetched = RemoteCommand::read(&mut delayed)?;
        assert!(started.elapsed() < STAGED_COMMAND_SERVE_TIMEOUT);
        assert_eq!(fetched.encode()?, command.encode()?);
        Ok(())
    }

    #[test]
    fn script_candidates_never_start_with_a_dash() {
        assert_eq!(
            script_candidates("agent", Some(OsStr::new("/usr/bin:bin::-bin"))),
            [
                PathBuf::from("/usr/bin/agent"),
                PathBuf::from("./bin/agent"),
                PathBuf::from("./agent"),
                PathBuf::from("./-bin/agent"),
            ]
        );
        assert_eq!(
            script_candidates("-a", Some(OsStr::new("/opt/bin"))),
            [PathBuf::from("/opt/bin/-a")]
        );
        assert_eq!(
            script_candidates("-x/agent", Some(OsStr::new("/opt/bin"))),
            [PathBuf::from("./-x/agent")]
        );
        assert_eq!(
            script_candidates("/srv/agent", Some(OsStr::new("/opt/bin"))),
            [PathBuf::from("/srv/agent")]
        );
        assert_eq!(
            script_candidates("agent", Some(OsStr::from_bytes(b"/not-utf8-\xff"))),
            [PathBuf::from(OsStr::from_bytes(b"/not-utf8-\xff/agent"))]
        );
        assert_eq!(
            script_candidates("agent", None),
            [
                PathBuf::from("/usr/local/bin/agent"),
                PathBuf::from("/bin/agent"),
                PathBuf::from("/usr/bin/agent"),
            ]
        );
    }

    #[test]
    fn script_fallback_runs_option_like_wrapper_instead_of_its_arguments() {
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("create temp dir");
        let missing_directory = directory.path().join("missing");
        let binary_directory = directory.path().join("bin");
        std::fs::create_dir(&binary_directory).expect("create bin dir");
        let wrapper = binary_directory.join("-a");
        std::fs::write(
            &wrapper,
            "printf 'WRAPPER_RAN|%s|%s|%s|%s\\n' \"$TOKEN\" \"$#\" \"$1\" \"$2\"\n",
        )
        .expect("write wrapper");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
            .expect("chmod wrapper");
        let descriptor = RemoteCommand {
            program: String::from("-a"),
            args: vec![
                String::from("spoofed-argv0"),
                String::from("/usr/bin/printf"),
                String::from("OPTION_INTERPRETED"),
            ],
            env: HashMap::from_iter([
                (String::from("TOKEN"), String::from("controlled")),
                (
                    String::from("PATH"),
                    format!(
                        "{}:{}",
                        missing_directory.display(),
                        binary_directory.display()
                    ),
                ),
            ]),
            working_dir: None,
        };

        let attempts = RefCell::new(Vec::new());
        let shell_output = RefCell::new(None);
        let error = exec_with_script_fallback(&descriptor, None, |command| {
            let program = command.get_program().to_owned();
            if program == "/bin/sh" {
                let output = smol::block_on(smol::process::Command::from(command).output())
                    .expect("run /bin/sh");
                *shell_output.borrow_mut() = Some(output);
                return std::io::Error::from_raw_os_error(libc::EIO);
            }
            attempts.borrow_mut().push(program.clone());
            if program == "-a" || program == wrapper.as_os_str() {
                std::io::Error::from_raw_os_error(libc::ENOEXEC)
            } else {
                std::io::Error::from_raw_os_error(libc::ENOENT)
            }
        });
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert_eq!(
            attempts.into_inner(),
            [
                OsString::from("-a"),
                missing_directory.join("-a").into_os_string(),
                wrapper.into_os_string(),
            ]
        );
        let shell_output = shell_output.into_inner().expect("shell fallback ran");
        assert_eq!(
            String::from_utf8_lossy(&shell_output.stderr),
            "",
            "{shell_output:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&shell_output.stdout),
            "WRAPPER_RAN|controlled|3|spoofed-argv0|/usr/bin/printf\n"
        );
        assert_eq!(shell_output.status.code(), Some(0));

        let attempts = RefCell::new(0);
        let error = exec_with_script_fallback(&descriptor, None, |_| {
            *attempts.borrow_mut() += 1;
            std::io::Error::from_raw_os_error(libc::EACCES)
        });
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        assert_eq!(attempts.into_inner(), 1);

        let error = exec_with_script_fallback(&descriptor, None, |command| {
            if command.get_program() == "-a" {
                std::io::Error::from_raw_os_error(libc::ENOEXEC)
            } else {
                std::io::Error::from_raw_os_error(libc::ELOOP)
            }
        });
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }
}
