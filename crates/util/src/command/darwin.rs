use mach2::exception_types::{
    EXC_MASK_ALL, EXCEPTION_DEFAULT, exception_behavior_t, exception_mask_t,
};
use mach2::port::{MACH_PORT_NULL, mach_port_t};
use mach2::thread_status::{THREAD_STATE_NONE, thread_state_flavor_t};
use smol::Async;
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output};
use std::ptr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stdio {
    /// A new pipe should be arranged to connect the parent and child processes.
    #[default]
    Piped,
    /// The child inherits from the corresponding parent descriptor.
    Inherit,
    /// This stream will be ignored (redirected to `/dev/null`).
    Null,
}

impl Stdio {
    pub fn piped() -> Self {
        Self::Piped
    }

    pub fn inherit() -> Self {
        Self::Inherit
    }

    pub fn null() -> Self {
        Self::Null
    }
}

unsafe extern "C" {
    fn posix_spawnattr_setexceptionports_np(
        attr: *mut libc::posix_spawnattr_t,
        mask: exception_mask_t,
        new_port: mach_port_t,
        behavior: exception_behavior_t,
        new_flavor: thread_state_flavor_t,
    ) -> libc::c_int;

    fn posix_spawn_file_actions_addchdir_np(
        file_actions: *mut libc::posix_spawn_file_actions_t,
        path: *const libc::c_char,
    ) -> libc::c_int;

    fn posix_spawn_file_actions_addinherit_np(
        file_actions: *mut libc::posix_spawn_file_actions_t,
        filedes: libc::c_int,
    ) -> libc::c_int;

    static environ: *const *mut libc::c_char;
}

/// A snapshot of the signals blocked on a thread.
#[derive(Clone, Copy, Debug)]
pub struct SignalMask(libc::sigset_t);

impl SignalMask {
    /// Reads the current thread's mask without changing it.
    pub fn current() -> io::Result<Self> {
        let mut mask = 0;
        // SAFETY: A null input only queries the mask, and `mask` is writable.
        unsafe {
            cvt_nz(libc::pthread_sigmask(
                libc::SIG_SETMASK,
                ptr::null(),
                &mut mask,
            ))?;
        }
        Ok(Self(mask))
    }
}

#[derive(Debug)]
pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    envs: BTreeMap<OsString, Option<OsString>>,
    env_clear: bool,
    current_dir: Option<PathBuf>,
    stdin_cfg: Option<Stdio>,
    stdout_cfg: Option<Stdio>,
    stderr_cfg: Option<Stdio>,
    signal_mask: Option<SignalMask>,
    kill_on_drop: bool,
}

impl Command {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_owned(),
            args: Vec::new(),
            envs: BTreeMap::new(),
            env_clear: false,
            current_dir: None,
            stdin_cfg: None,
            stdout_cfg: None,
            stderr_cfg: None,
            signal_mask: None,
            kill_on_drop: false,
        }
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }

    pub fn get_args(&self) -> impl Iterator<Item = &OsStr> {
        self.args.iter().map(|s| s.as_os_str())
    }

    pub fn env(&mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> &mut Self {
        self.envs
            .insert(key.as_ref().to_owned(), Some(val.as_ref().to_owned()));
        self
    }

    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        for (key, val) in vars {
            self.envs
                .insert(key.as_ref().to_owned(), Some(val.as_ref().to_owned()));
        }
        self
    }

    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        let key = key.as_ref().to_owned();
        if self.env_clear {
            self.envs.remove(&key);
        } else {
            self.envs.insert(key, None);
        }
        self
    }

    pub fn env_clear(&mut self) -> &mut Self {
        self.env_clear = true;
        self.envs.clear();
        self
    }

    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.current_dir = Some(dir.as_ref().to_owned());
        self
    }

    pub fn stdin(&mut self, cfg: Stdio) -> &mut Self {
        self.stdin_cfg = Some(cfg);
        self
    }

    pub fn stdout(&mut self, cfg: Stdio) -> &mut Self {
        self.stdout_cfg = Some(cfg);
        self
    }

    pub fn stderr(&mut self, cfg: Stdio) -> &mut Self {
        self.stderr_cfg = Some(cfg);
        self
    }

    /// Sets the child's signal mask instead of inheriting the spawning thread's mask.
    ///
    /// Dispatch workers block signals such as SIGTERM. Pass a mask captured on
    /// the main thread to launch a child independently of the worker running it.
    pub fn signal_mask(&mut self, mask: SignalMask) -> &mut Self {
        self.signal_mask = Some(mask);
        self
    }

    pub fn kill_on_drop(&mut self, kill_on_drop: bool) -> &mut Self {
        self.kill_on_drop = kill_on_drop;
        self
    }

    pub fn spawn(&mut self) -> io::Result<Child> {
        let current_dir = self
            .current_dir
            .as_deref()
            .unwrap_or_else(|| Path::new("."));

        // Optimization: if no environment modifications were requested, pass None
        // to spawn_posix so it uses the `environ` global directly, avoiding a
        // full copy of the environment. This matches std::process::Command behavior.
        let envs = if self.env_clear || !self.envs.is_empty() {
            let mut result = BTreeMap::<OsString, OsString>::new();
            if !self.env_clear {
                for (key, val) in std::env::vars_os() {
                    result.insert(key, val);
                }
            }
            for (key, maybe_val) in &self.envs {
                if let Some(val) = maybe_val {
                    result.insert(key.clone(), val.clone());
                } else {
                    result.remove(key);
                }
            }
            Some(result.into_iter().collect::<Vec<_>>())
        } else {
            None
        };

        spawn_posix_spawn(
            &self.program,
            &self.args,
            current_dir,
            envs.as_deref(),
            self.stdin_cfg.unwrap_or_default(),
            self.stdout_cfg.unwrap_or_default(),
            self.stderr_cfg.unwrap_or_default(),
            self.signal_mask,
            self.kill_on_drop,
        )
    }

    pub async fn output(&mut self) -> io::Result<Output> {
        self.stdin_cfg.get_or_insert(Stdio::null());
        self.stdout_cfg.get_or_insert(Stdio::piped());
        self.stderr_cfg.get_or_insert(Stdio::piped());

        let child = self.spawn()?;
        child.output().await
    }

    pub async fn status(&mut self) -> io::Result<ExitStatus> {
        let mut child = self.spawn()?;
        child.status().await
    }

    pub fn get_program(&self) -> &OsStr {
        self.program.as_os_str()
    }
}

#[derive(Debug)]
pub struct Child {
    inner: smol::process::Child,
    pub stdin: Option<Async<std::fs::File>>,
    pub stdout: Option<Async<std::fs::File>>,
    pub stderr: Option<Async<std::fs::File>>,
}

impl Child {
    pub fn id(&self) -> u32 {
        self.inner.id()
    }

    pub fn kill(&mut self) -> io::Result<()> {
        self.inner.kill()
    }

    pub fn try_status(&mut self) -> io::Result<Option<ExitStatus>> {
        self.inner.try_status()
    }

    pub fn status(
        &mut self,
    ) -> impl std::future::Future<Output = io::Result<ExitStatus>> + Send + 'static {
        self.stdin.take();
        self.inner.status()
    }

    pub async fn output(mut self) -> io::Result<Output> {
        use futures_lite::AsyncReadExt;

        let status = self.status();

        let stdout = self.stdout.take();
        let stdout_future = async move {
            let mut data = Vec::new();
            if let Some(mut stdout) = stdout {
                stdout.read_to_end(&mut data).await?;
            }
            io::Result::Ok(data)
        };

        let stderr = self.stderr.take();
        let stderr_future = async move {
            let mut data = Vec::new();
            if let Some(mut stderr) = stderr {
                stderr.read_to_end(&mut data).await?;
            }
            io::Result::Ok(data)
        };

        let (stdout_data, stderr_data) =
            futures_lite::future::try_zip(stdout_future, stderr_future).await?;
        let status = status.await?;

        Ok(Output {
            status,
            stdout: stdout_data,
            stderr: stderr_data,
        })
    }
}

fn spawn_posix_spawn(
    program: &OsStr,
    args: &[OsString],
    current_dir: &Path,
    envs: Option<&[(OsString, OsString)]>,
    stdin_cfg: Stdio,
    stdout_cfg: Stdio,
    stderr_cfg: Stdio,
    signal_mask: Option<SignalMask>,
    kill_on_drop: bool,
) -> io::Result<Child> {
    // posix_spawnp resolves programs against the parent's cwd/PATH, not the child's.
    let resolved_program = if program.as_bytes().contains(&b'/') {
        std::path::absolute(current_dir.join(program)).map_or_else(
            |_| program.as_bytes().to_vec(),
            |p| p.into_os_string().into_vec(),
        )
    } else {
        envs.and_then(|e| {
            e.iter()
                .find(|(k, _)| k.as_os_str() == OsStr::new("PATH"))
                .and_then(|(_, v)| which::which_in(program, Some(v.as_os_str()), current_dir).ok())
        })
        .map_or_else(
            || program.as_bytes().to_vec(),
            |path| path.into_os_string().into_vec(),
        )
    };
    let program_cstr = CString::new(resolved_program).map_err(|_| invalid_input_error())?;
    let argv0_cstr = CString::new(program.as_bytes()).map_err(|_| invalid_input_error())?;

    let current_dir_cstr =
        CString::new(current_dir.as_os_str().as_bytes()).map_err(|_| invalid_input_error())?;

    let mut argv_cstrs = vec![argv0_cstr];
    for arg in args {
        let cstr = CString::new(arg.as_bytes()).map_err(|_| invalid_input_error())?;
        argv_cstrs.push(cstr);
    }
    let mut argv_ptrs: Vec<*mut libc::c_char> = argv_cstrs
        .iter()
        .map(|s| s.as_ptr() as *mut libc::c_char)
        .collect();
    argv_ptrs.push(ptr::null_mut());

    let envp: Vec<CString> = if let Some(envs) = envs {
        envs.iter()
            .map(|(key, value)| {
                let mut env_str = key.as_bytes().to_vec();
                env_str.push(b'=');
                env_str.extend_from_slice(value.as_bytes());
                CString::new(env_str)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid_input_error())?
    } else {
        Vec::new()
    };
    let mut envp_ptrs: Vec<*mut libc::c_char> = envp
        .iter()
        .map(|s| s.as_ptr() as *mut libc::c_char)
        .collect();
    envp_ptrs.push(ptr::null_mut());

    let (stdin_read, stdin_write) = match stdin_cfg {
        Stdio::Piped => {
            let (r, w) = create_pipe()?;
            (Some(r), Some(w))
        }
        Stdio::Null => {
            let fd = open_dev_null(libc::O_RDONLY)?;
            (Some(fd), None)
        }
        Stdio::Inherit => (None, None),
    };

    let (stdout_read, stdout_write) = match stdout_cfg {
        Stdio::Piped => {
            let (r, w) = create_pipe()?;
            (Some(r), Some(w))
        }
        Stdio::Null => {
            let fd = open_dev_null(libc::O_WRONLY)?;
            (None, Some(fd))
        }
        Stdio::Inherit => (None, None),
    };

    let (stderr_read, stderr_write) = match stderr_cfg {
        Stdio::Piped => {
            let (r, w) = create_pipe()?;
            (Some(r), Some(w))
        }
        Stdio::Null => {
            let fd = open_dev_null(libc::O_WRONLY)?;
            (None, Some(fd))
        }
        Stdio::Inherit => (None, None),
    };

    let mut attr: libc::posix_spawnattr_t = ptr::null_mut();
    let mut file_actions: libc::posix_spawn_file_actions_t = ptr::null_mut();

    unsafe {
        cvt_nz(libc::posix_spawnattr_init(&mut attr))?;
        cvt_nz(libc::posix_spawn_file_actions_init(&mut file_actions))?;

        // The Rust runtime sets SIGPIPE to SIG_IGN before `main`, and ignored
        // dispositions survive exec, so without this children would never die
        // from writing to a closed pipe. Reset it to SIG_DFL, like std does
        // (rust-lang/rust#101077).
        let mut default_set: libc::sigset_t = std::mem::zeroed();
        if libc::sigemptyset(&mut default_set) == -1 {
            return Err(io::Error::last_os_error());
        }
        if libc::sigaddset(&mut default_set, libc::SIGPIPE) == -1 {
            return Err(io::Error::last_os_error());
        }
        cvt_nz(libc::posix_spawnattr_setsigdefault(&mut attr, &default_set))?;

        let mut flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT | libc::POSIX_SPAWN_SETSIGDEF;
        if let Some(SignalMask(mask)) = signal_mask {
            cvt_nz(libc::posix_spawnattr_setsigmask(&mut attr, &mask))?;
            flags |= libc::POSIX_SPAWN_SETSIGMASK;
        }
        cvt_nz(libc::posix_spawnattr_setflags(
            &mut attr,
            flags as libc::c_short,
        ))?;

        cvt_nz(posix_spawnattr_setexceptionports_np(
            &mut attr,
            EXC_MASK_ALL,
            MACH_PORT_NULL,
            EXCEPTION_DEFAULT as exception_behavior_t,
            THREAD_STATE_NONE,
        ))?;

        cvt_nz(posix_spawn_file_actions_addchdir_np(
            &mut file_actions,
            current_dir_cstr.as_ptr(),
        ))?;

        // With POSIX_SPAWN_CLOEXEC_DEFAULT, any fd without a file action is
        // closed in the child, so inheriting a stdio fd requires an explicit
        // addinherit_np action; without one the child's fd 0/1/2 would start
        // out closed and could be silently reused by its first open().
        if let Some(fd) = &stdin_read {
            cvt_nz(libc::posix_spawn_file_actions_adddup2(
                &mut file_actions,
                fd.as_raw_fd(),
                libc::STDIN_FILENO,
            ))?;
        }
        if stdin_read.is_some() || stdin_cfg == Stdio::Inherit {
            cvt_nz(posix_spawn_file_actions_addinherit_np(
                &mut file_actions,
                libc::STDIN_FILENO,
            ))?;
        }

        if let Some(fd) = &stdout_write {
            cvt_nz(libc::posix_spawn_file_actions_adddup2(
                &mut file_actions,
                fd.as_raw_fd(),
                libc::STDOUT_FILENO,
            ))?;
        }
        if stdout_write.is_some() || stdout_cfg == Stdio::Inherit {
            cvt_nz(posix_spawn_file_actions_addinherit_np(
                &mut file_actions,
                libc::STDOUT_FILENO,
            ))?;
        }

        if let Some(fd) = &stderr_write {
            cvt_nz(libc::posix_spawn_file_actions_adddup2(
                &mut file_actions,
                fd.as_raw_fd(),
                libc::STDERR_FILENO,
            ))?;
        }
        if stderr_write.is_some() || stderr_cfg == Stdio::Inherit {
            cvt_nz(posix_spawn_file_actions_addinherit_np(
                &mut file_actions,
                libc::STDERR_FILENO,
            ))?;
        }

        let mut pid: libc::pid_t = 0;

        let spawn_result = libc::posix_spawnp(
            &mut pid,
            program_cstr.as_ptr(),
            &file_actions,
            &attr,
            argv_ptrs.as_ptr(),
            if envs.is_some() {
                envp_ptrs.as_ptr()
            } else {
                environ
            },
        );

        libc::posix_spawnattr_destroy(&mut attr);
        libc::posix_spawn_file_actions_destroy(&mut file_actions);

        cvt_nz(spawn_result)?;

        let inner = smol::process::Child::adopt_raw_pid(pid as u32, true, kill_on_drop)?;

        Ok(Child {
            inner,
            stdin: stdin_write.map(Async::new).transpose()?,
            stdout: stdout_read.map(Async::new).transpose()?,
            stderr: stderr_read.map(Async::new).transpose()?,
        })
    }
}

fn create_pipe() -> io::Result<(std::fs::File, std::fs::File)> {
    let mut fds: [libc::c_int; 2] = [0; 2];
    unsafe {
        let result = libc::pipe(fds.as_mut_ptr());
        if result == -1 {
            let error = io::Error::last_os_error();
            return Err(error);
        }

        // Set close-on-exec on both ends of the pipe.
        //
        // Without this, unrelated spawns elsewhere in the process (e.g.
        // `smol::process` or `async_process`, which on Apple platforms use
        // `posix_spawn` *without* `POSIX_SPAWN_CLOEXEC_DEFAULT`) would inherit
        // these file descriptors and keep the pipes open even after we drop our
        // side.
        for &fd in &fds {
            let result = libc::ioctl(fd, libc::FIOCLEX);
            if result == -1 {
                let error = io::Error::last_os_error();
                libc::close(fds[0]);
                libc::close(fds[1]);
                return Err(error);
            }
        }

        Ok((
            std::fs::File::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        ))
    }
}

fn open_dev_null(flags: libc::c_int) -> io::Result<std::fs::File> {
    // Set close-on-exec for this pipe, for the same reason as in `create_pipe`.
    let fd = unsafe {
        libc::open(
            c"/dev/null".as_ptr() as *const libc::c_char,
            flags | libc::O_CLOEXEC,
        )
    };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Zero means `Ok()`, all other values are treated as raw OS errors. Does not look at `errno`.
/// Mirrored after Rust's std `cvt_nz` function.
fn cvt_nz(error: libc::c_int) -> io::Result<()> {
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error))
    }
}

fn invalid_input_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid argument: path or argument contains null byte",
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;

    use super::*;
    use futures_lite::AsyncWriteExt;

    // Verifies that pipes returned by `create_pipe` aren't visible to unrelated
    // child processes spawned via `std::process::Command`. On macOS, `std`
    // uses `posix_spawn` without `POSIX_SPAWN_CLOEXEC_DEFAULT`, so any
    // non-CLOEXEC fd in the parent leaks into the child. Without
    // `FD_CLOEXEC` on our pipe fds, an unrelated spawn (a terminal, the crash
    // handler, etc.) running concurrently with a piped git child would hold
    // git's stdin write end open and deadlock the git child on `read()`.
    #[test]
    fn test_create_pipe_not_inherited_by_unrelated_spawn() {
        let (read_file, write_file) = create_pipe().expect("create_pipe failed");
        let read_fd = read_file.as_raw_fd();
        let write_fd = write_file.as_raw_fd();

        // Probe with the exact fds returned by `create_pipe` (no dup), since
        // duping with `F_DUPFD` would lose CLOEXEC and `F_DUPFD_CLOEXEC` would
        // unconditionally set it, either of which would defeat the test.
        #[allow(clippy::disallowed_methods)]
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "for fd in {read_fd} {write_fd}; do \
                    if [ -e /dev/fd/$fd ]; then \
                        echo $fd WAS INHERITED; \
                    else \
                        echo $fd WAS NOT INHERITED; \
                    fi; \
                done; \
                echo DONE"
            ))
            .output()
            .expect("failed to spawn sh");

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();

        assert_eq!(
            stdout,
            format!("{read_fd} WAS NOT INHERITED\n{write_fd} WAS NOT INHERITED\nDONE\n")
        );
    }

    fn wait_until_gone(pid: u32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if result == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "process {pid} was not reaped"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn test_drop_reaps_child() {
        smol::block_on(async {
            let child = Command::new("/usr/bin/true")
                .spawn()
                .expect("failed to spawn command");
            let pid = child.id();
            drop(child);
            wait_until_gone(pid);
        });
    }

    #[test]
    fn test_kill_on_drop_kills_and_reaps_child() {
        smol::block_on(async {
            let child = Command::new("/bin/sleep")
                .arg("60")
                .kill_on_drop(true)
                .spawn()
                .expect("failed to spawn command");
            let pid = child.id();
            drop(child);
            wait_until_gone(pid);
        });
    }

    #[test]
    fn test_spawn_echo() {
        smol::block_on(async {
            let output = Command::new("/bin/echo")
                .args(["-n", "hello world"])
                .output()
                .await
                .expect("failed to run command");

            assert!(output.status.success());
            assert_eq!(output.stdout, b"hello world");
        });
    }

    #[test]
    fn test_spawn_cat_stdin() {
        smol::block_on(async {
            let mut child = Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("failed to spawn");

            if let Some(ref mut stdin) = child.stdin {
                stdin
                    .write_all(b"hello from stdin")
                    .await
                    .expect("failed to write");
                stdin.close().await.expect("failed to close");
            }
            drop(child.stdin.take());

            let output = child.output().await.expect("failed to get output");
            assert!(output.status.success());
            assert_eq!(output.stdout, b"hello from stdin");
        });
    }

    #[test]
    fn test_spawn_stderr() {
        smol::block_on(async {
            let output = Command::new("/bin/sh")
                .args(["-c", "echo error >&2"])
                .output()
                .await
                .expect("failed to run command");

            assert!(output.status.success());
            assert_eq!(output.stderr, b"error\n");
        });
    }

    #[test]
    fn test_spawn_exit_code() {
        smol::block_on(async {
            let output = Command::new("/bin/sh")
                .args(["-c", "exit 42"])
                .output()
                .await
                .expect("failed to run command");

            assert!(!output.status.success());
            assert_eq!(output.status.code(), Some(42));
        });
    }

    #[test]
    fn test_spawn_current_dir() {
        smol::block_on(async {
            let output = Command::new("/bin/pwd")
                .current_dir("/tmp")
                .output()
                .await
                .expect("failed to run command");

            assert!(output.status.success());
            let pwd = String::from_utf8_lossy(&output.stdout);
            assert!(pwd.trim() == "/tmp" || pwd.trim() == "/private/tmp");
        });
    }

    #[test]
    fn test_spawn_env() {
        smol::block_on(async {
            let output = Command::new("/bin/sh")
                .args(["-c", "echo $MY_TEST_VAR"])
                .env("MY_TEST_VAR", "test_value")
                .output()
                .await
                .expect("failed to run command");

            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "test_value");
        });
    }

    #[test]
    fn test_spawn_status() {
        smol::block_on(async {
            let status = Command::new("/usr/bin/true")
                .status()
                .await
                .expect("failed to run command");

            assert!(status.success());

            let status = Command::new("/usr/bin/false")
                .status()
                .await
                .expect("failed to run command");

            assert!(!status.success());
        });
    }

    #[test]
    fn test_env_remove_removes_set_env() {
        smol::block_on(async {
            let output = Command::new("/bin/sh")
                .args(["-c", "echo ${MY_VAR:-unset}"])
                .env("MY_VAR", "set_value")
                .env_remove("MY_VAR")
                .output()
                .await
                .expect("failed to run command");

            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "unset");
        });
    }

    #[test]
    fn test_env_remove_removes_inherited_env() {
        smol::block_on(async {
            // SAFETY: This test is single-threaded and we clean up the var at the end
            unsafe { std::env::set_var("TEST_INHERITED_VAR", "inherited_value") };

            let output = Command::new("/bin/sh")
                .args(["-c", "echo ${TEST_INHERITED_VAR:-unset}"])
                .env_remove("TEST_INHERITED_VAR")
                .output()
                .await
                .expect("failed to run command");

            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "unset");

            // SAFETY: Cleaning up test env var
            unsafe { std::env::remove_var("TEST_INHERITED_VAR") };
        });
    }

    #[test]
    fn test_env_after_env_remove() {
        smol::block_on(async {
            let output = Command::new("/bin/sh")
                .args(["-c", "echo ${MY_VAR:-unset}"])
                .env_remove("MY_VAR")
                .env("MY_VAR", "new_value")
                .output()
                .await
                .expect("failed to run command");

            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "new_value");
        });
    }

    #[test]
    fn test_env_remove_after_env_clear() {
        smol::block_on(async {
            let output = Command::new("/bin/sh")
                .args(["-c", "echo ${MY_VAR:-unset}"])
                .env_clear()
                .env("MY_VAR", "set_value")
                .env_remove("MY_VAR")
                .output()
                .await
                .expect("failed to run command");

            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "unset");
        });
    }

    #[test]
    fn test_stdio_null_stdin() {
        smol::block_on(async {
            let child = Command::new("/bin/cat")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .expect("failed to spawn");

            let output = child.output().await.expect("failed to get output");
            assert!(output.status.success());
            assert!(
                output.stdout.is_empty(),
                "stdin from /dev/null should produce no output from cat"
            );
        });
    }

    #[test]
    fn test_stdio_null_stdout() {
        smol::block_on(async {
            let mut child = Command::new("/bin/echo")
                .args(["hello"])
                .stdout(Stdio::null())
                .spawn()
                .expect("failed to spawn");

            assert!(
                child.stdout.is_none(),
                "stdout should be None when Stdio::null() is used"
            );

            let status = child.status().await.expect("failed to get status");
            assert!(status.success());
        });
    }

    #[test]
    fn test_stdio_null_stderr() {
        smol::block_on(async {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "echo error >&2"])
                .stderr(Stdio::null())
                .spawn()
                .expect("failed to spawn");

            assert!(
                child.stderr.is_none(),
                "stderr should be None when Stdio::null() is used"
            );

            let status = child.status().await.expect("failed to get status");
            assert!(status.success());
        });
    }

    #[test]
    fn test_stdio_piped_stdin() {
        smol::block_on(async {
            let mut child = Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("failed to spawn");

            assert!(
                child.stdin.is_some(),
                "stdin should be Some when Stdio::piped() is used"
            );

            if let Some(ref mut stdin) = child.stdin {
                stdin
                    .write_all(b"piped input")
                    .await
                    .expect("failed to write");
                stdin.close().await.expect("failed to close");
            }
            drop(child.stdin.take());

            let output = child.output().await.expect("failed to get output");
            assert!(output.status.success());
            assert_eq!(output.stdout, b"piped input");
        });
    }

    #[test]
    fn test_bare_program_resolved_via_custom_path() {
        let temp_dir = tempfile::tempdir().expect("failed to create temp dir");

        let link_path = temp_dir.path().join("zed-test-echo");
        std::os::unix::fs::symlink("/bin/echo", &link_path).expect("failed to create symlink");

        let custom_path = temp_dir.path().to_string_lossy().into_owned();

        smol::block_on(async {
            let output = Command::new("zed-test-echo")
                .args(["-n", "from-custom-path"])
                .env("PATH", &custom_path)
                .output()
                .await
                .expect("failed to spawn with custom PATH");

            assert!(output.status.success());
            assert_eq!(output.stdout, b"from-custom-path");
        });
    }

    #[test]
    fn test_bare_program_preserves_argv0_when_resolved_via_custom_path() {
        let temp_dir = tempfile::tempdir().expect("failed to create temp dir");

        let link_path = temp_dir.path().join("zed-test-sh");
        std::os::unix::fs::symlink("/bin/sh", &link_path).expect("failed to create symlink");

        let custom_path = temp_dir.path().to_string_lossy().into_owned();

        smol::block_on(async {
            let output = Command::new("zed-test-sh")
                .args(["-c", "printf %s \"$0\""])
                .env("PATH", &custom_path)
                .output()
                .await
                .expect("failed to spawn with custom PATH");

            assert!(output.status.success());
            assert_eq!(output.stdout, b"zed-test-sh");
        });
    }

    #[test]
    fn test_bare_program_with_custom_path_falls_back_when_not_found() {
        smol::block_on(async {
            let result = Command::new("zed-nonexistent-binary-xyz")
                .env("PATH", "/nonexistent/path")
                .spawn();

            assert!(result.is_err());
        });
    }

    #[test]
    fn test_bare_program_with_custom_env_no_path_key() {
        smol::block_on(async {
            let output = Command::new("echo")
                .args(["-n", "from-inherited-path"])
                .env("ZED_TEST_VAR", "test")
                .output()
                .await
                .expect("failed to spawn with custom env but no PATH override");

            assert!(output.status.success());
            assert_eq!(output.stdout, b"from-inherited-path");
        });
    }

    #[test]
    fn test_relative_path_resolved_against_current_dir() {
        let temp_dir = tempfile::tempdir().expect("failed to create temp dir");

        let link_path = temp_dir.path().join("zed-test-echo");
        std::os::unix::fs::symlink("/bin/echo", &link_path).expect("failed to create symlink");

        let relative_path = "./zed-test-echo";

        smol::block_on(async {
            let output = Command::new(relative_path)
                .args(["-n", "from-relative-path"])
                .current_dir(temp_dir.path())
                .env("PATH", "/nonexistent/path")
                .output()
                .await
                .expect("failed to spawn with relative path");

            assert!(output.status.success());
            assert_eq!(output.stdout, b"from-relative-path");
        });
    }

    #[test]
    fn test_absolute_path_passes_through_unchanged() {
        smol::block_on(async {
            let output = Command::new("/bin/echo")
                .args(["-n", "from-absolute-path"])
                .env("PATH", "/nonexistent/path")
                .output()
                .await
                .expect("failed to spawn with absolute path");

            assert!(output.status.success());
            assert_eq!(output.stdout, b"from-absolute-path");
        });
    }

    #[test]
    fn test_stdio_inherit_keeps_stdio_open() {
        smol::block_on(async {
            let status = Command::new("/bin/sh")
                .args([
                    "-c",
                    "[ -e /dev/fd/0 ] && [ -e /dev/fd/1 ] && [ -e /dev/fd/2 ]",
                ])
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .await
                .expect("failed to run command");

            assert!(
                status.success(),
                "stdio fds should be open in the child when using Stdio::inherit()"
            );
        });
    }

    #[test]
    fn test_child_signal_mask_is_opt_in() {
        // Isolate the signal mask change from the test runner's threads.
        std::thread::spawn(|| {
            let set_mask = |signal| {
                // SAFETY: This replaces only this thread's mask with a valid signal set.
                unsafe {
                    let mut blocked = 0;
                    assert_eq!(libc::sigemptyset(&mut blocked), 0);
                    assert_eq!(libc::sigaddset(&mut blocked, signal), 0);
                    assert_eq!(
                        libc::pthread_sigmask(libc::SIG_SETMASK, &blocked, ptr::null_mut()),
                        0
                    );
                }
            };
            set_mask(libc::SIGUSR1);
            let startup = SignalMask::current().expect("failed to read signal mask");
            set_mask(libc::SIGTERM);

            let mut command = Command::new("/bin/sh");
            command.args(["-c", "kill -s USR1 $$; kill -s TERM $$"]);
            let run = |command: &mut Command| {
                smol::block_on(command.output())
                    .expect("failed to run shell")
                    .status
                    .signal()
            };
            assert_eq!(run(command.signal_mask(startup)), Some(libc::SIGTERM));

            let mut inherited = Command::new("/bin/sh");
            inherited.args(["-c", "kill -s TERM $$; kill -s USR1 $$"]);
            assert_eq!(run(&mut inherited), Some(libc::SIGUSR1));
        })
        .join()
        .expect("launcher thread panicked");
    }

    #[test]
    fn test_child_sigpipe_disposition_matches_std() {
        const SCRIPT: &str = "kill -s PIPE $$; echo survived";

        #[allow(clippy::disallowed_methods)]
        let std_output = std::process::Command::new("/bin/sh")
            .args(["-c", SCRIPT])
            .output()
            .expect("failed to run std command");

        let our_output = smol::block_on(async {
            Command::new("/bin/sh")
                .args(["-c", SCRIPT])
                .output()
                .await
                .expect("failed to run command")
        });

        assert_eq!(
            std_output.status.signal(),
            Some(libc::SIGPIPE),
            "expected std to reset SIGPIPE to SIG_DFL in children; did its default change?"
        );
        assert_eq!(
            our_output.status.signal(),
            std_output.status.signal(),
            "child SIGPIPE disposition diverges from std::process::Command"
        );
        assert_eq!(our_output.stdout, std_output.stdout);
    }

    #[test]
    fn test_stdio_fds_closed_on_error() {
        fn count_open_fds() -> usize {
            let limit = unsafe { libc::getdtablesize() };
            (0..limit)
                .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1)
                .count()
        }

        const ATTEMPTS: usize = 100;
        const SLACK: usize = 32;

        let before = count_open_fds();
        for _ in 0..ATTEMPTS {
            Command::new("/bin/binarythatdoesnotexist")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect_err("spawn should fail for a nonexistent binary");
        }
        let after = count_open_fds();

        assert!(
            after <= before + SLACK,
            "fd leak detected: {before} open fds before, {after} after {ATTEMPTS} failed spawns"
        );
    }
}
