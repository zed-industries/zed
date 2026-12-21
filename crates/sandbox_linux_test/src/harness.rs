//! Synchronous test control over an inherited Unix socket pair.
//!
//! The guest can replace its own policy. Only run trusted test code here,
//! never a workload whose isolation from the test host matters.

#![allow(
    clippy::disallowed_methods,
    reason = "the standalone test host blocks on its child and the production sandbox API"
)]

use std::io::{self, BufReader, Read as _, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use sandbox_linux::{
    Access as SandboxAccess, Decision, FsRule, Handler, OpenFile, PathPattern, Permission,
    RequestedAccess, Sandbox, SandboxContext, SandboxPolicy, UntrustedCommand,
};
use serde::{Deserialize, Serialize};

const CONTROL: &str = "ZED_LINUX_SANDBOX_TEST_CONTROL";
const HOME_DIR: &str = "ZED_LINUX_SANDBOX_TEST_HOME_DIR";
const TMP_DIR: &str = "ZED_LINUX_SANDBOX_TEST_TMP_DIR";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Only observe warnings on the thread doing this drop. Other VM tests
/// and their callbacks run concurrently in the same host process.
pub(crate) fn drop_responder(responder: sandbox_linux::Responder) -> (bool, bool) {
    thread_local! {
        static WARNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    struct Warnings;
    impl log::Log for Warnings {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() == log::Level::Warn
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                WARNING.set(true);
            }
        }
        fn flush(&self) {}
    }
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        log::set_logger(&Warnings).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });
    WARNING.set(false);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(responder)));
    (panic.is_err(), WARNING.get())
}

/// Libtest names the test thread after the fully qualified test. Re-run
/// just that test inside the sandbox, where its body can use ordinary Rust.
#[track_caller]
pub(super) fn in_sandbox(test: impl FnOnce()) {
    if std::env::var_os(CONTROL).is_some() {
        test();
    } else {
        let thread = std::thread::current();
        let name = thread.name().expect("expected a named libtest thread");
        run(name).expect("running sandboxed test");
    }
}

fn run(name: &str) -> Result<()> {
    let context = SandboxContext::with_executable(env!("CARGO_BIN_EXE_sandbox_linux_test").into())?;
    let home = tempfile::tempdir_in(std::env::var_os("HOME").context("missing HOME")?)?;
    // Deliberately outside the sandbox's always-writable TMPDIR.
    let tmp = tempfile::tempdir_in("/tmp")?;
    // The dynamic loader needs the Nix store before main. The first command
    // from SandboxTestContext::new replaces this policy rather than extending it.
    let sandbox = context.create_sandbox(SandboxPolicy {
        fs: vec![FsRule::new("/nix/store")?.read(SandboxAccess::Allow)],
        net: vec![],
    })?;
    let (host, guest) = UnixStream::pair()?;
    let mut command = sandbox.prepare(&UntrustedCommand {
        cmd: std::env::current_exe()?.to_string_lossy().into_owned(),
        args: vec!["--exact".into(), name.into(), "--nocapture".into()],
        env: [
            (CONTROL.to_owned(), "0".to_owned()),
            (
                HOME_DIR.to_owned(),
                home.path().to_string_lossy().into_owned(),
            ),
            (
                TMP_DIR.to_owned(),
                tmp.path().to_string_lossy().into_owned(),
            ),
        ]
        .into(),
        cwd: home.path().into(),
    })?;
    // Stdin survives both execs without reserving an fd in the helper.
    command
        .command_mut()
        .stdin(Stdio::from(OwnedFd::from(guest)));
    let mut child = command.spawn().context("starting sandbox test")?;
    let result = serve(&sandbox, host);
    if result.is_err() {
        // A test may be blocked in a syscall waiting for a prompt we can't answer.
        // SAFETY: the helper is our own unreaped child.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    }
    let status = child.wait().context("waiting for sandbox test")?;
    result.with_context(|| {
        if status.code() == Some(101) {
            format!("{name}: guest test failed; see the guest assertion above")
        } else {
            format!("{name}: control session failed (child {status})")
        }
    })?;
    ensure!(status.success(), "{name}: child {status}");
    Ok(())
}

// A production Access::Ask contains a closure, which can't cross the socket.
// All Ask entries in a test share one real handler in the host.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum Access {
    Allow,
    Deny,
    Ask,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Rule {
    path: PathPattern,
    read: Option<Access>,
    write: Option<Access>,
    connect: Option<Access>,
}

#[track_caller]
pub(super) fn fs(path: impl AsRef<Path>) -> Rule {
    Rule {
        path: PathPattern::new(path.as_ref().to_str().expect("non-UTF-8 test path"))
            .expect("invalid test path pattern"),
        read: None,
        write: None,
        connect: None,
    }
}

impl Rule {
    pub(super) fn read(mut self, access: Access) -> Self {
        self.read = Some(access);
        self
    }

    pub(super) fn write(mut self, access: Access) -> Self {
        self.write = Some(access);
        self
    }

    pub(super) fn connect(mut self, access: Access) -> Self {
        self.connect = Some(access);
        self
    }

    fn into_fs_rule(self, handler: &Handler) -> FsRule {
        let access = |value| match value {
            Access::Allow => SandboxAccess::Allow,
            Access::Deny => SandboxAccess::Deny,
            Access::Ask => SandboxAccess::Ask(handler.clone()),
        };
        FsRule {
            path: self.path,
            read: self.read.map(access),
            write: self.write.map(access),
            connect: self.connect.map(access),
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    SetRules(Vec<Rule>),
    AddRule(Rule),
    WaitForAsk(RequestedAccess),
    WaitForDenial(RequestedAccess),
    Answer(bool),
    Remember(Rule),
    Finish,
}

pub(super) fn denials(sandbox: &Sandbox) -> mpsc::Receiver<RequestedAccess> {
    let (sender, receiver) = mpsc::channel();
    sandbox.on_denial(move |denial| {
        for request in denial.requests {
            if sender.send(request).is_err() {
                break;
            }
        }
    });
    receiver
}

// The loader can trigger unrelated denials (e.g. /proc/self/maps), and
// resolving a domain may produce separate IPv4 and IPv6 reports.
pub(super) fn wait_for_denial(
    reports: &mpsc::Receiver<RequestedAccess>,
    expected: RequestedAccess,
) -> Result<()> {
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .with_context(|| format!("timed out waiting for denial of {expected:?}"))?;
        let report = reports
            .recv_timeout(remaining)
            .with_context(|| format!("waiting for denial of {expected:?}"))?;
        if report == expected {
            return Ok(());
        }
    }
}

fn serve(sandbox: &Sandbox, mut control: UnixStream) -> Result<()> {
    control.set_read_timeout(Some(TIMEOUT))?;
    let (sender, prompts) = mpsc::channel();
    let denials = denials(sandbox);
    let handler = Handler::new(move |request, responder| {
        if let Err(mpsc::SendError((_, responder))) = sender.send((request, responder)) {
            responder.respond(Decision::deny());
        }
    });
    let mut policy = SandboxPolicy::default();
    let mut pending = None;
    let mut initialized = false;
    let reader = BufReader::new(control.try_clone()?);
    for request in serde_json::Deserializer::from_reader(reader).into_iter::<Request>() {
        let request = request.context("reading sandbox test request")?;
        ensure!(
            initialized || matches!(request, Request::SetRules(_)),
            "expected initial policy"
        );
        match request {
            Request::SetRules(rules) => {
                policy.fs = rules
                    .into_iter()
                    .map(|rule| rule.into_fs_rule(&handler))
                    .collect();
                let files = sandbox.update_policy(&policy)?;
                serde_json::to_writer(&control, &files)?;
                initialized = true;
                continue;
            }
            Request::AddRule(rule) => {
                policy.fs.push(rule.into_fs_rule(&handler));
                sandbox.update_policy(&policy)?;
            }
            Request::WaitForAsk(expected) => {
                ensure!(pending.is_none(), "previous prompt is unanswered");
                let (request, responder) = prompts
                    .recv_timeout(TIMEOUT)
                    .with_context(|| format!("waiting for {expected:?}"))?;
                if request.items != [expected.clone()] {
                    responder.respond(Decision::deny());
                    bail!("expected {expected:?}, got {:?}", request.items);
                }
                pending = Some(responder);
            }
            Request::WaitForDenial(expected) => {
                wait_for_denial(&denials, expected)?;
            }
            Request::Remember(rule) => {
                let responder = pending.take().context("no pending prompt")?;
                ensure!(!responder.is_cancelled(), "prompt was cancelled");
                let rule = rule.into_fs_rule(&handler);
                policy.fs.push(rule.clone());
                responder.respond(Decision {
                    allow: true,
                    remember: vec![sandbox_linux::Rule::Fs(rule)],
                });
            }
            Request::Answer(allow) => {
                let responder = pending.take().context("no pending prompt")?;
                ensure!(
                    !responder.is_cancelled(),
                    "prompt was cancelled before the answer"
                );
                responder.respond(if allow {
                    Decision::allow()
                } else {
                    Decision::deny()
                });
            }
            Request::Finish => {
                // A local echo wouldn't detect a dead supervisor. Require a
                // successful production control round trip before acknowledging.
                sandbox.update_policy(&policy)?;
                if let Some(responder) = pending.take() {
                    responder.respond(Decision::deny());
                    bail!("test finished with an unanswered prompt");
                }
                if let Ok((request, responder)) = prompts.try_recv() {
                    responder.respond(Decision::deny());
                    bail!("unexpected prompt: {:?}", request.items);
                }
                control.write_all(b"+")?;
                return Ok(());
            }
        }
        control.write_all(b"+")?;
    }
    bail!("guest disconnected before finishing the test")
}

pub(super) struct SandboxTestContext {
    control: UnixStream,
}

impl SandboxTestContext {
    pub(super) fn dir_in_home(&self) -> PathBuf {
        std::env::var_os(HOME_DIR)
            .expect("missing home fixture")
            .into()
    }

    pub(super) fn dir_in_tmp(&self) -> PathBuf {
        std::env::var_os(TMP_DIR)
            .expect("missing tmp fixture")
            .into()
    }

    pub(super) fn baseline() -> Self {
        Self::new([])
    }

    pub(super) fn new(rules: impl IntoIterator<Item = Rule>) -> Self {
        assert_eq!(std::env::var(CONTROL).as_deref(), Ok("0"));
        let fd = io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .expect("duplicating test socket");
        let control = UnixStream::from(fd);
        control
            .set_read_timeout(Some(TIMEOUT))
            .expect("setting reply timeout");
        let mut ctx = Self { control };
        ctx.set_rules(rules);
        ctx
    }

    pub(super) fn set_rules(&mut self, rules: impl IntoIterator<Item = Rule>) {
        self.update_policy(rules);
    }

    pub(super) fn update_policy(&mut self, rules: impl IntoIterator<Item = Rule>) -> Vec<OpenFile> {
        serde_json::to_writer(
            &self.control,
            &Request::SetRules(rules.into_iter().collect()),
        )
        .expect("sending replacement policy");
        Vec::deserialize(&mut serde_json::Deserializer::from_reader(&self.control))
            .expect("reading open file report")
    }

    pub(super) fn add_rule(&mut self, rule: Rule) {
        self.request(Request::AddRule(rule));
    }

    pub(super) fn wait_for_ask(
        &mut self,
        permission: Permission,
        path: &Path,
    ) -> PendingRequest<'_> {
        self.request(Request::WaitForAsk(RequestedAccess::Fs {
            permission,
            path: path.into(),
        }));
        PendingRequest(self)
    }

    pub(super) fn expect_denial(&mut self, permission: Permission, path: &Path) {
        self.request(Request::WaitForDenial(RequestedAccess::Fs {
            permission,
            path: path.into(),
        }));
    }

    fn request(&mut self, request: Request) {
        serde_json::to_writer(&self.control, &request).expect("sending sandbox test request");
        let mut reply = [0];
        self.control
            .read_exact(&mut reply)
            .expect("waiting for test host");
        assert_eq!(&reply, b"+");
    }
}

impl Drop for SandboxTestContext {
    fn drop(&mut self) {
        // The host treats EOF without Finish as a failure. Don't double
        // panic if the test is already unwinding due to a disconnected host.
        if !std::thread::panicking() {
            self.request(Request::Finish);
        }
    }
}

#[must_use = "answer the pending request"]
pub(super) struct PendingRequest<'a>(&'a mut SandboxTestContext);

impl PendingRequest<'_> {
    pub(super) fn remember(self, rule: Rule) {
        self.0.request(Request::Remember(rule));
    }

    pub(super) fn allow(self) {
        self.0.request(Request::Answer(true));
    }

    pub(super) fn deny(self) {
        self.0.request(Request::Answer(false));
    }
}
