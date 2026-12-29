mod native_kernel;
use std::{fmt::Debug, future::Future, path::PathBuf};

use futures::{channel::mpsc, future::Shared};
use gpui::{App, Entity, Task, Window};
use language::LanguageName;
use log;
pub use native_kernel::*;

mod remote_kernels;
use project::{Project, ProjectPath, Toolchains, WorktreeId, trusted_worktrees::TrustedWorktrees};
use remote::RemoteConnectionOptions;
pub use remote_kernels::*;

mod ssh_kernel;
pub use ssh_kernel::*;

mod wsl_kernel;
pub use wsl_kernel::*;

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::time::Duration;
use std::{path::Path, sync::Arc};

use anyhow::Result;
use futures::{FutureExt, StreamExt};
use gpui::{AppContext, AsyncWindowContext, Context};
use jupyter_protocol::{
    ExecutionState, JupyterKernelspec, JupyterMessage, JupyterMessageContent, KernelInfoReply,
};
use jupyter_zmq_client::{
    ClientControlConnection, ClientIoPubConnection, ClientShellConnection, ClientStdinConnection,
};
use ui::{Icon, IconName, SharedString};
use util::rel_path::RelPath;

pub(crate) const VENV_DIR_NAMES: &[&str] = &[".venv", "venv", ".env", "env"];

// Build a POSIX shell script that attempts to find and exec the best Python binary to run with the given arguments.
pub(crate) fn build_python_exec_shell_script(
    python_args: &str,
    cd_command: &str,
    env_command: &str,
) -> String {
    let venv_dirs = VENV_DIR_NAMES.join(" ");
    format!(
        "set -e; \
         {cd_command}\
         {env_command}\
         for venv_dir in {venv_dirs}; do \
           if [ -f \"$venv_dir/pyvenv.cfg\" ] || [ -f \"$venv_dir/bin/activate\" ]; then \
             if [ -x \"$venv_dir/bin/python\" ]; then \
               exec \"$venv_dir/bin/python\" {python_args}; \
             elif [ -x \"$venv_dir/bin/python3\" ]; then \
               exec \"$venv_dir/bin/python3\" {python_args}; \
             fi; \
           fi; \
         done; \
         if command -v python3 >/dev/null 2>&1; then \
           exec python3 {python_args}; \
         elif command -v python >/dev/null 2>&1; then \
           exec python {python_args}; \
         else \
           echo 'Error: Python not found in virtual environment or PATH' >&2; \
           exit 127; \
         fi"
    )
}

/// Build a POSIX shell script that outputs the best Python binary.
#[cfg(target_os = "windows")]
pub(crate) fn build_python_discovery_shell_script() -> String {
    let venv_dirs = VENV_DIR_NAMES.join(" ");
    format!(
        "for venv_dir in {venv_dirs}; do \
           if [ -f \"$venv_dir/pyvenv.cfg\" ] || [ -f \"$venv_dir/bin/activate\" ]; then \
             if [ -x \"$venv_dir/bin/python\" ]; then \
               echo \"$venv_dir/bin/python\"; exit 0; \
             elif [ -x \"$venv_dir/bin/python3\" ]; then \
               echo \"$venv_dir/bin/python3\"; exit 0; \
             fi; \
           fi; \
         done; \
         if command -v python3 >/dev/null 2>&1; then \
           echo python3; exit 0; \
         elif command -v python >/dev/null 2>&1; then \
           echo python; exit 0; \
         fi; \
         exit 1"
    )
}

pub fn start_kernel_tasks<S: KernelSession + 'static>(
    session: Entity<S>,
    iopub_socket: ClientIoPubConnection,
    shell_socket: ClientShellConnection,
    control_socket: ClientControlConnection,
    stdin_socket: ClientStdinConnection,
    cx: &mut AsyncWindowContext,
) -> (
    futures::channel::mpsc::Sender<JupyterMessage>,
    futures::channel::mpsc::Sender<JupyterMessage>,
) {
    let (mut shell_send, shell_recv) = shell_socket.split();
    let (mut control_send, control_recv) = control_socket.split();
    let (mut stdin_send, stdin_recv) = stdin_socket.split();

    let (request_tx, mut request_rx) = futures::channel::mpsc::channel::<JupyterMessage>(100);
    let (stdin_tx, mut stdin_rx) = futures::channel::mpsc::channel::<JupyterMessage>(100);

    let recv_task = cx.spawn({
        let session = session.clone();
        let mut iopub = iopub_socket;
        let mut shell = shell_recv;
        let mut control = control_recv;
        let mut stdin = stdin_recv;

        async move |cx| -> anyhow::Result<()> {
            loop {
                let (channel, result) = futures::select! {
                    msg = iopub.read().fuse() => ("iopub", msg),
                    msg = shell.read().fuse() => ("shell", msg),
                    msg = control.read().fuse() => ("control", msg),
                    msg = stdin.read().fuse() => ("stdin", msg),
                };
                match result {
                    Ok(message) => {
                        session
                            .update_in(cx, |session, window, cx| {
                                session.route(&message, window, cx);
                            })
                            .ok();
                    }
                    Err(
                        ref err @ (jupyter_zmq_client::RuntimeError::ParseError { .. }
                        | jupyter_zmq_client::RuntimeError::SerdeError(_)),
                    ) => {
                        let error_detail = format!("Kernel issue on {channel} channel\n\n{err}");
                        log::warn!("kernel: {error_detail}");
                        session
                            .update_in(cx, |session, _window, cx| {
                                session.kernel_errored(error_detail, cx);
                                cx.notify();
                            })
                            .ok();
                    }
                    Err(err) => {
                        log::warn!("kernel: error reading from {channel}: {err:?}");
                        anyhow::bail!("{channel} recv: {err}");
                    }
                }
            }
        }
    });

    let routing_task = cx.background_spawn(async move {
        while let Some(message) = request_rx.next().await {
            match message.content {
                JupyterMessageContent::DebugRequest(_)
                | JupyterMessageContent::InterruptRequest(_)
                | JupyterMessageContent::ShutdownRequest(_) => {
                    control_send.send(message).await?;
                }
                _ => {
                    shell_send.send(message).await?;
                }
            }
        }
        anyhow::Ok(())
    });

    let stdin_routing_task = cx.background_spawn(async move {
        while let Some(message) = stdin_rx.next().await {
            stdin_send.send(message).await?;
        }
        anyhow::Ok(())
    });

    cx.spawn({
        async move |cx| {
            async fn with_name(
                name: &'static str,
                task: Task<Result<()>>,
            ) -> (&'static str, Result<()>) {
                (name, task.await)
            }

            let mut tasks = futures::stream::FuturesUnordered::new();
            tasks.push(with_name("recv task", recv_task));
            tasks.push(with_name("routing task", routing_task));
            tasks.push(with_name("stdin routing task", stdin_routing_task));

            while let Some((name, result)) = tasks.next().await {
                if let Err(err) = result {
                    session.update(cx, |session, cx| {
                        session.kernel_errored(format!("handling failed for {name}: {err}"), cx);
                        cx.notify();
                    });
                }
            }
        }
    })
    .detach();

    (request_tx, stdin_tx)
}

pub trait KernelSession: Sized {
    fn route(&mut self, message: &JupyterMessage, window: &mut Window, cx: &mut Context<Self>);
    fn kernel_errored(&mut self, error_message: String, cx: &mut Context<Self>);
}

#[derive(Debug, Clone)]
pub struct PythonEnvKernelSpecification {
    // JupyterKernelspec.env only accepts UTF-8, but inherited PATH entries may contain arbitrary bytes.
    pub(crate) venv_path: Option<OsString>,
    pub name: String,
    pub path: PathBuf,
    pub kernelspec: JupyterKernelspec,
    pub(crate) ipykernel: IpykernelAvailability,
    /// Display label for the environment type: "venv", "Conda", "Pyenv", etc.
    pub environment_kind: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IpykernelAvailability {
    Available,
    Missing,
    Unknown,
}

impl PartialEq for PythonEnvKernelSpecification {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.path == other.path
    }
}

impl Eq for PythonEnvKernelSpecification {}

fn python_venv_path(python: &Path, inherited: &OsStr) -> Option<OsString> {
    let bin = python.parent()?.to_path_buf();
    std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(inherited))).ok()
}

impl PythonEnvKernelSpecification {
    const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
    const IPYKERNEL_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

    pub fn as_local_spec(&self) -> LocalKernelSpecification {
        LocalKernelSpecification {
            name: self.name.clone(),
            path: self.path.clone(),
            kernelspec: self.kernelspec.clone(),
        }
    }

    pub fn is_uv(&self) -> bool {
        matches!(
            self.environment_kind.as_deref(),
            Some("uv" | "uv (Workspace)")
        )
    }

    async fn configure_launch_environment(
        &self,
        command: &mut std::process::Command,
        project_environment: &collections::HashMap<String, String>,
        executor: &gpui::BackgroundExecutor,
    ) {
        command.envs(project_environment);
        if let Some(env) = &self.kernelspec.env {
            command.envs(env);
        }

        let is_path =
            |key: &OsStr| key == "PATH" || (cfg!(windows) && key.eq_ignore_ascii_case("PATH"));
        let path = if project_environment.keys().any(|key| is_path(key.as_ref())) {
            // Some valid interpreter directories cannot be represented as PATH entries.
            command
                .get_envs()
                .find_map(|(key, value)| is_path(key).then_some(value).flatten())
                .and_then(|path| python_venv_path(&self.path, path))
        } else {
            self.venv_path.clone()
        };
        if let Some(path) = path {
            command.env("PATH", path);
        }
        if let Some(overrides) = self.environment_overrides(executor, command).await {
            command.envs(overrides);
        }
        command
            .env_remove("PYTHONEXECUTABLE")
            .env_remove("__PYVENV_LAUNCHER__");
    }

    pub(crate) async fn check_ipykernel(
        &self,
        working_directory: Option<&Path>,
        project_environment: &collections::HashMap<String, String>,
        executor: &gpui::BackgroundExecutor,
    ) -> IpykernelAvailability {
        let mut command = util::command::new_std_command(&self.path);
        if let Some(working_directory) = working_directory {
            command.current_dir(working_directory);
        }
        self.configure_launch_environment(&mut command, project_environment, executor)
            .await;
        let mut check = python_subprocess(&command);
        check
            .args(["-c", include_str!("python_ipykernel_check.py")])
            .stdout(util::command::Stdio::null());
        futures::select_biased! {
            _ = executor.timer(Self::IPYKERNEL_CHECK_TIMEOUT).fuse() => IpykernelAvailability::Unknown,
            status = check.status().fuse() => match status {
                Ok(status) if status.success() => IpykernelAvailability::Available,
                // The probe only uses this code for a missing kernel module.
                Ok(status) if status.code() == Some(10) => IpykernelAvailability::Missing,
                _ => IpykernelAvailability::Unknown,
            },
        }
    }

    async fn environment_overrides(
        &self,
        executor: &gpui::BackgroundExecutor,
        command: &std::process::Command,
    ) -> Option<HashMap<String, OsString>> {
        let normalize_key = |key: String| {
            if cfg!(windows) {
                key.to_uppercase()
            } else {
                key
            }
        };

        // Snapshot the launch environment before Python startup hooks can mutate it.
        let mut substitution_env: HashMap<String, OsString> = std::env::vars_os()
            .filter_map(|(key, value)| Some((normalize_key(key.into_string().ok()?), value)))
            .collect();

        for (key, value) in command.get_envs() {
            let normalized = key.to_str().map(|key| normalize_key(key.to_owned()));
            match value {
                Some(value) => {
                    if let Some(key) = normalized {
                        substitution_env.insert(key, value.to_owned());
                    }
                }
                None => {
                    if let Some(key) = normalized {
                        substitution_env.remove(&key);
                    }
                }
            }
        }

        // Honor the launch command's PYTHONHOME without loading other Python startup settings.
        if let Some(home) = substitution_env
            .get("PYTHONHOME")
            .filter(|home| !home.is_empty())
        {
            let mut pythonhome_probe = python_subprocess(command);
            for key in substitution_env
                .keys()
                .filter(|key| key.starts_with("PYTHON"))
            {
                pythonhome_probe.env_remove(key);
            }
            pythonhome_probe
                .env_remove("__PYVENV_LAUNCHER__")
                .env("PYTHONHOME", home);
            pythonhome_probe.args(["-s", "-S", "-c", include_str!("python_kernel_env.py")]);
            if let Some(overrides) = Self::read_environment_probe(executor, pythonhome_probe).await
            {
                return resolve_python_kernel_environment(overrides, &substitution_env);
            }
        }

        let mut probe = python_subprocess(command);
        probe
            .env_remove("PYTHONEXECUTABLE")
            .env_remove("__PYVENV_LAUNCHER__");
        probe.args(["-I", "-c", include_str!("python_kernel_env.py")]);
        let overrides = Self::read_environment_probe(executor, probe).await?;
        resolve_python_kernel_environment(overrides, &substitution_env)
    }

    async fn read_environment_probe(
        executor: &gpui::BackgroundExecutor,
        mut probe: util::command::Command,
    ) -> Option<HashMap<String, String>> {
        // A startup hook can hang at exit even after writing a valid record.
        // Dropping the output future on timeout also kills the probe.
        let output = futures::select_biased! {
            _ = executor.timer(Self::PROBE_TIMEOUT).fuse() => return None,
            output = probe.output().fuse() => output.ok()?,
        };
        if !output.status.success() {
            return None;
        }

        let record = output
            .stdout
            .split(|byte| *byte == b'\n')
            .rev()
            .find_map(|line| line.strip_prefix(b"ZED_KERNEL_ENV:"))?;
        serde_json::from_slice(record).ok()
    }
}

fn python_subprocess(command: &std::process::Command) -> util::command::Command {
    use util::command::Stdio;

    let mut subprocess = util::command::new_command(command.get_program());
    if let Some(working_directory) = command.get_current_dir() {
        subprocess.current_dir(working_directory);
    }
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => subprocess.env(key, value),
            None => subprocess.env_remove(key),
        };
    }
    subprocess
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    subprocess
}

// Match string.Template.safe_substitute as used by Jupyter: expand ASCII
// identifiers, escape dollars with $$, and preserve unknown or malformed
// placeholders. Do not recursively expand values from the environment.
fn substitute_kernel_env(value: &str, env: &HashMap<String, OsString>) -> OsString {
    static TEMPLATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\$(?:\$|([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)\})")
            .unwrap()
    });

    let mut result = OsString::with_capacity(value.len());
    let mut offset = 0;
    for captures in TEMPLATE.captures_iter(value) {
        let placeholder = captures
            .get(0)
            .expect("regex always includes the full match");
        result.push(&value[offset..placeholder.start()]);
        if let Some(name) = captures.get(1).or_else(|| captures.get(2)) {
            if let Some(replacement) = env.get(name.as_str()) {
                result.push(replacement);
            } else {
                result.push(placeholder.as_str());
            }
        } else {
            result.push("$");
        }
        offset = placeholder.end();
    }
    result.push(&value[offset..]);
    result
}

fn resolve_python_kernel_environment(
    overrides: HashMap<String, String>,
    substitution_env: &HashMap<String, OsString>,
) -> Option<HashMap<String, OsString>> {
    let mut overrides: HashMap<_, _> = overrides
        .into_iter()
        .map(|(key, value)| (key, substitute_kernel_env(&value, substitution_env)))
        .collect();

    // Reject the entire malformed spec rather than failing process creation.
    if overrides.iter().any(|(key, value)| {
        key.is_empty() || key.contains(['=', '\0']) || value.as_encoded_bytes().contains(&0)
    }) {
        return None;
    }

    overrides.remove("PYTHONEXECUTABLE");
    Some(overrides)
}

#[cfg(test)]
mod python_kernel_environment_tests {
    use super::*;

    #[test]
    fn test_python_kernel_template_substitution() {
        let env = HashMap::from([
            ("VAR".to_owned(), OsString::from("parent")),
            ("EMPTY".to_owned(), OsString::new()),
            ("NESTED".to_owned(), OsString::from("$VAR")),
            ("UNICODE".to_owned(), OsString::from("héllo 世界")),
            ("_VAR2".to_owned(), OsString::from("underscore")),
        ]);

        for (input, expected) in [
            ("literal", "literal"),
            ("", ""),
            ("$VAR/${VAR}", "parent/parent"),
            ("$VAR-suffix", "parent-suffix"),
            ("$_VAR2", "underscore"),
            ("$EMPTY|${EMPTY}", "|"),
            ("$MISSING/${MISSING}", "$MISSING/${MISSING}"),
            ("$$/$$VAR/$$${VAR}", "$/$VAR/$parent"),
            ("$|${}|${VAR:-fallback}|$9", "$|${}|${VAR:-fallback}|$9"),
            ("${VAR", "${VAR"),
            ("${bad$VAR}", "${badparent}"),
            ("$VAR_suffix", "$VAR_suffix"),
            ("$NESTED", "$VAR"),
            ("$UNICODE/$é/$VARé", "héllo 世界/$é/parenté"),
        ] {
            assert_eq!(substitute_kernel_env(input, &env), expected, "{input}");
        }
    }

    #[test]
    fn test_python_kernel_environment_overrides() {
        for (original, expected) in [
            (Some("base-python"), "base-python"),
            (Some(""), ""),
            (None, "${PYTHONEXECUTABLE}"),
        ] {
            let mut env = HashMap::from([("MARKER".to_owned(), OsString::from("parent"))]);
            if let Some(original) = original {
                env.insert("PYTHONEXECUTABLE".to_owned(), OsString::from(original));
            }

            let overrides = HashMap::from([
                ("MARKER".to_owned(), "configured".to_owned()),
                ("COPY".to_owned(), "${MARKER}".to_owned()),
                (
                    "PYTHONEXECUTABLE".to_owned(),
                    "configured-python".to_owned(),
                ),
                ("ORIGINAL".to_owned(), "${PYTHONEXECUTABLE}".to_owned()),
                ("LITERAL".to_owned(), "literal".to_owned()),
            ]);

            assert_eq!(
                resolve_python_kernel_environment(overrides, &env),
                Some(HashMap::from([
                    ("MARKER".to_owned(), OsString::from("configured")),
                    ("COPY".to_owned(), OsString::from("parent")),
                    ("ORIGINAL".to_owned(), OsString::from(expected)),
                    ("LITERAL".to_owned(), OsString::from("literal")),
                ]))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_python_kernel_non_utf8_environment() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let env = HashMap::from([(
            "DATA_DIR".to_owned(),
            OsString::from_vec(b"/tmp/\xff".to_vec()),
        )]);
        let overrides = HashMap::from([("COPY".to_owned(), "${DATA_DIR}/cache".to_owned())]);
        let resolved = resolve_python_kernel_environment(overrides, &env).unwrap();
        assert_eq!(resolved["COPY"].as_bytes(), b"/tmp/\xff/cache");
    }

    #[test]
    fn test_python_kernel_invalid_environment_overrides() {
        let env = HashMap::from([("BAD".to_owned(), OsString::from("nul\0value"))]);
        for (key, value) in [
            ("", "value"),
            ("BAD=KEY", "value"),
            ("BAD\0KEY", "value"),
            ("BAD", "value\0"),
            ("BAD", "$BAD"),
        ] {
            let overrides = HashMap::from([
                ("MARKER".to_owned(), "configured".to_owned()),
                (key.to_owned(), value.to_owned()),
            ]);
            assert_eq!(resolve_python_kernel_environment(overrides, &env), None);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelSpecification {
    JupyterServer(RemoteKernelSpecification),
    Jupyter(LocalKernelSpecification),
    PythonEnv(PythonEnvKernelSpecification),
    SshRemote(SshRemoteKernelSpecification),
    WslRemote(WslKernelSpecification),
}

#[derive(Debug, Clone)]
pub struct SshRemoteKernelSpecification {
    pub name: String,
    pub path: SharedString,
    pub kernelspec: JupyterKernelspec,
}

#[derive(Debug, Clone)]
pub struct WslKernelSpecification {
    pub name: String,
    pub kernelspec: JupyterKernelspec,
    pub distro: String,
}

impl PartialEq for SshRemoteKernelSpecification {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.kernelspec.argv == other.kernelspec.argv
            && self.path == other.path
            && self.kernelspec.display_name == other.kernelspec.display_name
            && self.kernelspec.language == other.kernelspec.language
            && self.kernelspec.interrupt_mode == other.kernelspec.interrupt_mode
            && self.kernelspec.env == other.kernelspec.env
            && self.kernelspec.metadata == other.kernelspec.metadata
    }
}

impl Eq for SshRemoteKernelSpecification {}

impl PartialEq for WslKernelSpecification {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.kernelspec.argv == other.kernelspec.argv
            && self.kernelspec.display_name == other.kernelspec.display_name
            && self.kernelspec.language == other.kernelspec.language
            && self.kernelspec.interrupt_mode == other.kernelspec.interrupt_mode
            && self.kernelspec.env == other.kernelspec.env
            && self.kernelspec.metadata == other.kernelspec.metadata
            && self.distro == other.distro
    }
}

impl Eq for WslKernelSpecification {}

impl KernelSpecification {
    pub fn name(&self) -> SharedString {
        match self {
            Self::Jupyter(spec) => spec.name.clone().into(),
            Self::PythonEnv(spec) => spec.name.clone().into(),
            Self::JupyterServer(spec) => spec.name.clone().into(),
            Self::SshRemote(spec) => spec.name.clone().into(),
            Self::WslRemote(spec) => spec.kernelspec.display_name.clone().into(),
        }
    }

    pub fn type_name(&self) -> SharedString {
        match self {
            Self::Jupyter(_) => "Jupyter".into(),
            Self::PythonEnv(spec) => SharedString::from(
                spec.environment_kind
                    .clone()
                    .unwrap_or_else(|| "Python Environment".to_string()),
            ),
            Self::JupyterServer(_) => "Jupyter Server".into(),
            Self::SshRemote(_) => "SSH Remote".into(),
            Self::WslRemote(_) => "WSL Remote".into(),
        }
    }

    pub fn path(&self) -> SharedString {
        SharedString::from(match self {
            Self::Jupyter(spec) => spec.path.to_string_lossy().into_owned(),
            Self::PythonEnv(spec) => spec.path.to_string_lossy().into_owned(),
            Self::JupyterServer(spec) => spec.url.to_string(),
            Self::SshRemote(spec) => spec.path.to_string(),
            Self::WslRemote(spec) => spec.distro.clone(),
        })
    }

    pub fn language(&self) -> SharedString {
        SharedString::from(match self {
            Self::Jupyter(spec) => spec.kernelspec.language.clone(),
            Self::PythonEnv(spec) => spec.kernelspec.language.clone(),
            Self::JupyterServer(spec) => spec.kernelspec.language.clone(),
            Self::SshRemote(spec) => spec.kernelspec.language.clone(),
            Self::WslRemote(spec) => spec.kernelspec.language.clone(),
        })
    }

    pub fn has_ipykernel(&self) -> bool {
        match self {
            Self::Jupyter(_) | Self::JupyterServer(_) | Self::SshRemote(_) | Self::WslRemote(_) => {
                true
            }
            Self::PythonEnv(spec) => spec.ipykernel == IpykernelAvailability::Available,
        }
    }

    pub fn needs_ipykernel_install(&self) -> bool {
        matches!(self, Self::PythonEnv(spec) if spec.ipykernel == IpykernelAvailability::Missing)
    }

    pub fn environment_kind_label(&self) -> Option<SharedString> {
        match self {
            Self::PythonEnv(spec) => spec
                .environment_kind
                .as_ref()
                .map(|kind| SharedString::from(kind.clone())),
            Self::Jupyter(_) => Some("Jupyter".into()),
            Self::JupyterServer(_) => Some("Jupyter Server".into()),
            Self::SshRemote(_) => Some("SSH Remote".into()),
            Self::WslRemote(_) => Some("WSL Remote".into()),
        }
    }

    pub fn icon(&self, cx: &App) -> Icon {
        let lang_name = match self {
            Self::Jupyter(spec) => spec.kernelspec.language.clone(),
            Self::PythonEnv(spec) => spec.kernelspec.language.clone(),
            Self::JupyterServer(spec) => spec.kernelspec.language.clone(),
            Self::SshRemote(spec) => spec.kernelspec.language.clone(),
            Self::WslRemote(spec) => spec.kernelspec.language.clone(),
        };

        file_icons::FileIcons::get(cx)
            .get_icon_for_type(&lang_name.to_lowercase(), cx)
            .map(Icon::from_path)
            .unwrap_or(Icon::new(IconName::ReplNeutral))
    }
}

fn extract_environment_kind(toolchain_json: &serde_json::Value) -> Option<String> {
    let kind_str = toolchain_json.get("kind")?.as_str()?;
    let label = match kind_str {
        "Conda" => "Conda",
        "Pixi" => "pixi",
        "Homebrew" => "Homebrew",
        "Pyenv" => "global (Pyenv)",
        "GlobalPaths" => "global",
        "PyenvVirtualEnv" => "Pyenv",
        "Pipenv" => "Pipenv",
        "Poetry" => "Poetry",
        "MacPythonOrg" => "global (Python.org)",
        "MacCommandLineTools" => "global (Command Line Tools for Xcode)",
        "LinuxGlobal" => "global",
        "MacXCode" => "global (Xcode)",
        "Venv" => "venv",
        "VirtualEnv" => "virtualenv",
        "VirtualEnvWrapper" => "virtualenvwrapper",
        "WindowsStore" => "global (Windows Store)",
        "WindowsRegistry" => "global (Windows Registry)",
        "Uv" => "uv",
        "UvWorkspace" => "uv (Workspace)",
        _ => kind_str,
    };
    Some(label.to_string())
}

pub(crate) fn worktree_working_directory(
    project: &Entity<Project>,
    worktree_id: WorktreeId,
    cx: &App,
) -> Option<Arc<Path>> {
    let worktree = project.read(cx).worktree_for_id(worktree_id, cx)?;
    let worktree = worktree.read(cx);
    let path = worktree.abs_path();
    if worktree.is_single_file() {
        path.parent().map(Into::into)
    } else {
        Some(path)
    }
}

pub(crate) fn local_kernel_environment(
    project: &Entity<Project>,
    worktree_id: Option<WorktreeId>,
    working_directory: &Path,
    cx: &mut App,
) -> Option<Shared<Task<Option<collections::HashMap<String, String>>>>> {
    let project = project.read(cx);
    if !project.is_local() {
        return None;
    }
    let single_file_worktree = worktree_id
        .and_then(|id| project.worktree_for_id(id, cx))
        .filter(|worktree| worktree.read(cx).is_single_file());
    let environment = project.environment().clone();
    Some(environment.update(cx, |environment, cx| {
        if let Some(worktree) = single_file_worktree {
            environment.worktree_environment(worktree, cx)
        } else {
            environment.directory_environment(working_directory.into(), cx)
        }
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PythonKernelTrust {
    Restricted,
    Unrestricted,
}

impl PythonKernelTrust {
    pub(crate) fn for_worktree(
        project: &Entity<Project>,
        worktree_id: WorktreeId,
        cx: &mut App,
    ) -> Self {
        if project.read(cx).is_local()
            && let Some(trust) = TrustedWorktrees::try_get_global(cx)
        {
            let worktree_store = project.read(cx).worktree_store();
            if !trust.update(cx, |trust, cx| {
                trust.require_trust(&worktree_store, worktree_id, cx)
            }) {
                return Self::Restricted;
            }
        }
        Self::Unrestricted
    }
}

pub(crate) fn python_env_kernel_specifications(
    project: &Entity<Project>,
    worktree_id: WorktreeId,
    working_directory: Option<&Path>,
    trust: PythonKernelTrust,
    cx: &mut App,
) -> impl Future<Output = Result<Vec<KernelSpecification>>> + use<> {
    let python_language = LanguageName::new_static("Python");
    let is_remote = project.read(cx).is_remote();
    let wsl_distro = project
        .read(cx)
        .remote_connection_options(cx)
        .and_then(|opts| {
            if let RemoteConnectionOptions::Wsl(wsl) = opts {
                Some(wsl.distro_name.clone())
            } else {
                None
            }
        });

    let toolchains = project.read(cx).available_toolchains(
        ProjectPath {
            worktree_id,
            path: RelPath::empty_arc(),
        },
        python_language,
        cx,
    );
    let worktree_root_path = worktree_working_directory(project, worktree_id, cx);
    let working_directory = working_directory
        .map(Arc::from)
        .or_else(|| worktree_root_path.clone());
    let project_environment = if trust == PythonKernelTrust::Restricted {
        None
    } else {
        working_directory.as_deref().and_then(|directory| {
            local_kernel_environment(project, Some(worktree_id), directory, cx)
        })
    };

    let background_executor = cx.background_executor().clone();

    async move {
        let (toolchains, user_toolchains) = if let Some(Toolchains {
            toolchains,
            root_path: _,
            user_toolchains,
        }) = toolchains.await
        {
            (toolchains, user_toolchains)
        } else {
            return Ok(Vec::new());
        };

        let project_environment = match project_environment {
            Some(environment) => environment.await.unwrap_or_default(),
            None => collections::HashMap::default(),
        };
        let project_environment = Arc::new(project_environment);
        let kernelspecs = user_toolchains
            .into_values()
            .flatten()
            .chain(toolchains.toolchains)
            .map(|toolchain| {
                let wsl_distro = wsl_distro.clone();
                let executor = background_executor.clone();
                let working_directory = working_directory.clone();
                let project_environment = project_environment.clone();
                background_executor.spawn(async move {
                    // For remote projects, we assume python is available assuming toolchain is reported.
                    // We can skip the `ipykernel` check or run it remotely.
                    // For MVP, lets trust the toolchain existence or do the check if it's cheap.
                    // `new_smol_command` runs locally. We need to run remotely if `is_remote`.

                    if is_remote {
                        let default_kernelspec = JupyterKernelspec {
                            argv: vec![
                                toolchain.path.to_string(),
                                "-m".to_string(),
                                "ipykernel_launcher".to_string(),
                                "-f".to_string(),
                                "{connection_file}".to_string(),
                            ],
                            display_name: toolchain.name.to_string(),
                            language: "python".to_string(),
                            interrupt_mode: None,
                            metadata: None,
                            env: None,
                        };

                        if let Some(distro) = wsl_distro {
                            log::debug!(
                                "python_env_kernel_specifications: returning WslRemote for toolchain {}",
                                toolchain.name
                            );
                            return Some(KernelSpecification::WslRemote(WslKernelSpecification {
                                name: toolchain.name.to_string(),
                                kernelspec: default_kernelspec,
                                distro,
                            }));
                        }

                        log::debug!(
                            "python_env_kernel_specifications: returning SshRemote for toolchain {}",
                            toolchain.name
                        );
                        return Some(KernelSpecification::SshRemote(
                            SshRemoteKernelSpecification {
                                name: format!("Remote {}", toolchain.name),
                                path: toolchain.path.clone(),
                                kernelspec: default_kernelspec,
                            },
                        ));
                    }

                    let python_path = toolchain.path.to_string();
                    let environment_kind = extract_environment_kind(&toolchain.as_json);

                    let interpreter = PathBuf::from(&python_path);
                    let venv_path = std::env::var_os("PATH")
                        .and_then(|path| python_venv_path(&interpreter, &path));
                    let mut env = HashMap::new();
                    if let Some(python_bin_dir) = interpreter.parent() {
                        if let Some(venv_root) = python_bin_dir.parent() {
                            env.insert("VIRTUAL_ENV".to_string(), venv_root.to_string_lossy().to_string());
                        }
                    }

                    log::info!("Preparing Python kernel for toolchain: {}", toolchain.name);
                    log::info!("Python path: {}", python_path);
                    if let Some(path) = &venv_path {
                        log::info!("Kernel PATH: {:?}", path);
                    } else {
                        log::info!("Kernel PATH not set in env");
                    }
                    if let Some(venv) = env.get("VIRTUAL_ENV") {
                         log::info!("Kernel VIRTUAL_ENV: {}", venv);
                    }

                    let kernelspec = JupyterKernelspec {
                        argv: vec![
                            python_path.clone(),
                            "-m".to_string(),
                            "ipykernel_launcher".to_string(),
                            "-f".to_string(),
                            "{connection_file}".to_string(),
                        ],
                        display_name: toolchain.name.to_string(),
                        language: "python".to_string(),
                        interrupt_mode: None,
                        metadata: None,
                        env: Some(env),
                    };

                    let mut spec = PythonEnvKernelSpecification {
                        name: toolchain.name.to_string(),
                        path: interpreter,
                        venv_path,
                        kernelspec,
                        ipykernel: IpykernelAvailability::Unknown,
                        environment_kind,
                    };
                    // Checking imports can run Python startup code from the project environment.
                    if trust == PythonKernelTrust::Unrestricted {
                        spec.ipykernel = spec.check_ipykernel(working_directory.as_deref(), &project_environment, &executor).await;
                    }
                    Some(KernelSpecification::PythonEnv(spec))
                })
            });

        #[allow(unused_mut)]
        let mut kernel_specs: Vec<KernelSpecification> = futures::stream::iter(kernelspecs)
            .buffer_unordered(4)
            .filter_map(|x| async move { x })
            .collect::<Vec<_>>()
            .await;

        #[cfg(target_os = "windows")]
        if kernel_specs.is_empty() && !is_remote {
            if let Some(root_path) = worktree_root_path {
                let root_path_str: std::borrow::Cow<str> = root_path.to_string_lossy();
                let (distro, internal_path) =
                    if let Some(path_without_prefix) = root_path_str.strip_prefix(r"\\wsl$\") {
                        if let Some((distro, path)) = path_without_prefix.split_once('\\') {
                            let replaced_path: String = path.replace('\\', "/");
                            (Some(distro), Some(format!("/{}", replaced_path)))
                        } else {
                            (Some(path_without_prefix), Some("/".to_string()))
                        }
                    } else if let Some(path_without_prefix) =
                        root_path_str.strip_prefix(r"\\wsl.localhost\")
                    {
                        if let Some((distro, path)) = path_without_prefix.split_once('\\') {
                            let replaced_path: String = path.replace('\\', "/");
                            (Some(distro), Some(format!("/{}", replaced_path)))
                        } else {
                            (Some(path_without_prefix), Some("/".to_string()))
                        }
                    } else {
                        (None, None)
                    };

                if let (Some(distro), Some(internal_path)) = (distro, internal_path) {
                    let discovery_script = build_python_discovery_shell_script();
                    let script = format!(
                        "cd {} && {}",
                        shlex::try_quote(&internal_path)
                            .unwrap_or(std::borrow::Cow::Borrowed(&internal_path)),
                        discovery_script
                    );
                    let output = util::command::new_command("wsl")
                        .arg("-d")
                        .arg(distro)
                        .arg("bash")
                        .arg("-l")
                        .arg("-c")
                        .arg(&script)
                        .output()
                        .await;

                    if let Ok(output) = output {
                        if output.status.success() {
                            let python_cmd =
                                String::from_utf8_lossy(&output.stdout).trim().to_string();
                            let (python_path, display_suffix) = if python_cmd.contains('/') {
                                let venv_name = python_cmd.split('/').next().unwrap_or("venv");
                                (
                                    format!("{}/{}", internal_path, python_cmd),
                                    format!("({})", venv_name),
                                )
                            } else {
                                (python_cmd, "(System)".to_string())
                            };

                            let display_name = format!("WSL: {} {}", distro, display_suffix);
                            let default_kernelspec = JupyterKernelspec {
                                argv: vec![
                                    python_path,
                                    "-m".to_string(),
                                    "ipykernel_launcher".to_string(),
                                    "-f".to_string(),
                                    "{connection_file}".to_string(),
                                ],
                                display_name: display_name.clone(),
                                language: "python".to_string(),
                                interrupt_mode: None,
                                metadata: None,
                                env: None,
                            };

                            kernel_specs.push(KernelSpecification::WslRemote(
                                WslKernelSpecification {
                                    name: display_name,
                                    kernelspec: default_kernelspec,
                                    distro: distro.to_string(),
                                },
                            ));
                        }
                    }
                }
            }
        }

        anyhow::Ok(kernel_specs)
    }
}

pub trait RunningKernel: Send + Debug {
    fn request_tx(&self) -> mpsc::Sender<JupyterMessage>;
    fn stdin_tx(&self) -> mpsc::Sender<JupyterMessage>;
    fn working_directory(&self) -> &PathBuf;
    fn execution_state(&self) -> &ExecutionState;
    fn set_execution_state(&mut self, state: ExecutionState);
    fn kernel_info(&self) -> Option<&KernelInfoReply>;
    fn set_kernel_info(&mut self, info: KernelInfoReply);
    fn force_shutdown(&mut self, window: &mut Window, cx: &mut App) -> Task<anyhow::Result<()>>;
    fn kill(&mut self);
}

#[derive(Debug, Clone)]
pub enum KernelStatus {
    Idle,
    Busy,
    Starting,
    Error,
    ShuttingDown,
    Shutdown,
    Restarting,
}

impl KernelStatus {
    pub fn is_connected(&self) -> bool {
        matches!(self, KernelStatus::Idle | KernelStatus::Busy)
    }
}

impl ToString for KernelStatus {
    fn to_string(&self) -> String {
        match self {
            KernelStatus::Idle => "Idle".to_string(),
            KernelStatus::Busy => "Busy".to_string(),
            KernelStatus::Starting => "Starting".to_string(),
            KernelStatus::Error => "Error".to_string(),
            KernelStatus::ShuttingDown => "Shutting Down".to_string(),
            KernelStatus::Shutdown => "Shutdown".to_string(),
            KernelStatus::Restarting => "Restarting".to_string(),
        }
    }
}

#[derive(Debug)]
pub enum Kernel {
    RunningKernel(Box<dyn RunningKernel>),
    StartingKernel(Shared<Task<()>>),
    ErroredLaunch(String),
    ShuttingDown,
    Shutdown,
    Restarting,
}

impl From<&Kernel> for KernelStatus {
    fn from(kernel: &Kernel) -> Self {
        match kernel {
            Kernel::RunningKernel(kernel) => match kernel.execution_state() {
                ExecutionState::Idle => KernelStatus::Idle,
                ExecutionState::Busy => KernelStatus::Busy,
                ExecutionState::Unknown => KernelStatus::Error,
                ExecutionState::Starting => KernelStatus::Starting,
                ExecutionState::Restarting => KernelStatus::Restarting,
                ExecutionState::Terminating => KernelStatus::ShuttingDown,
                ExecutionState::AutoRestarting => KernelStatus::Restarting,
                ExecutionState::Dead => KernelStatus::Error,
                ExecutionState::Other(_) => KernelStatus::Error,
            },
            Kernel::StartingKernel(_) => KernelStatus::Starting,
            Kernel::ErroredLaunch(_) => KernelStatus::Error,
            Kernel::ShuttingDown => KernelStatus::ShuttingDown,
            Kernel::Shutdown => KernelStatus::Shutdown,
            Kernel::Restarting => KernelStatus::Restarting,
        }
    }
}

impl Kernel {
    pub fn status(&self) -> KernelStatus {
        self.into()
    }

    pub fn set_execution_state(&mut self, status: &ExecutionState) {
        if let Kernel::RunningKernel(running_kernel) = self {
            running_kernel.set_execution_state(status.clone());
        }
    }

    pub fn set_kernel_info(&mut self, kernel_info: &KernelInfoReply) {
        if let Kernel::RunningKernel(running_kernel) = self {
            running_kernel.set_kernel_info(kernel_info.clone());
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        match self {
            Kernel::Restarting | Kernel::ShuttingDown => true,
            Kernel::RunningKernel(_)
            | Kernel::StartingKernel(_)
            | Kernel::ErroredLaunch(_)
            | Kernel::Shutdown => false,
        }
    }
}
