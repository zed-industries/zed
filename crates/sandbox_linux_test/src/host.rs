//! Tests that need to observe a sandbox from outside its namespaces.
#![allow(
    clippy::disallowed_methods,
    reason = "VM tests block on sandboxed child processes"
)]
use crate::harness::{denials, wait_for_denial};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::FileTypeExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sandbox_linux::{
    Access::{self, Allow, Deny},
    Decision, DomainPattern, FsRule, Handler, NetHost, NetRule, NetTarget, Permission, PortSet,
    Protocol, RequestedAccess, Sandbox, SandboxContext, SandboxPolicy, UntrustedCommand,
};
pub(crate) fn context() -> SandboxContext {
    SandboxContext::with_executable(env!("CARGO_BIN_EXE_sandbox_linux_test").into())
        .expect("starting supervisor")
}

/// Restrict process observations to the supervisor just spawned by this
/// libtest thread, even when other tests also have children.
pub(crate) fn context_with_pid() -> (SandboxContext, i32) {
    let children = || {
        std::fs::read_to_string("/proc/thread-self/children")
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse::<i32>().unwrap())
            .collect::<Vec<_>>()
    };
    let before = children();
    let context = context();
    let new: Vec<_> = children()
        .into_iter()
        .filter(|pid| !before.contains(pid))
        .collect();
    let [pid] = new.as_slice() else {
        panic!("expected one supervisor child, got {new:?}")
    };
    assert!(*pid > 1);
    assert_eq!(
        std::fs::read_link(format!("/proc/{pid}/exe")).unwrap(),
        std::fs::canonicalize(env!("CARGO_BIN_EXE_sandbox_linux_test")).unwrap()
    );
    (context, *pid)
}

pub(crate) fn run(sandbox: &Sandbox, home: &Path, script: &str) {
    Session::start(sandbox, home, script).finish();
}

pub(crate) fn client_dir() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("creating client directory");
    std::fs::write(home.path().join("client.py"), include_str!("client.py"))
        .expect("writing client");
    home
}

/// A command paused at an explicit stdout/stdin rendezvous. Keep draining
/// stdout so a failing assertion never leaves a child blocked on a full pipe.
pub(crate) struct Session {
    child: std::process::Child,
    lines: mpsc::Receiver<std::io::Result<String>>,
    script: String,
}

impl Session {
    pub(crate) fn start(sandbox: &Sandbox, home: &Path, script: &str) -> Self {
        use std::io::{BufRead as _, BufReader};
        let mut prepared = sandbox.prepare(&command(script, home)).unwrap();
        prepared
            .command_mut()
            .stdin(Stdio::piped())
            // Give the guest its own stderr pipe rather than the VM driver's
            // descriptor, which can't be reopened through /dev/stderr.
            .stderr(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = prepared.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            if let Err(error) = std::io::copy(&mut stderr, &mut std::io::stderr()) {
                eprintln!("forwarding guest stderr: {error}");
            }
        });
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            script: script.to_owned(),
        }
    }

    pub(crate) fn line(&self) -> String {
        self.lines
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|error| {
                panic!("waiting for guest checkpoint: {error}: {}", self.script)
            })
            .unwrap()
    }

    pub(crate) fn resume(&mut self) {
        use std::io::Write as _;
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"go\n")
            .unwrap();
    }

    pub(crate) fn finish(mut self) {
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "guest exited with {status}: {}",
                    self.script
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "guest did not exit: {}",
                self.script
            );
            // Only try_wait establishes completion, not elapsed time.
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            // SAFETY: the helper is our own, unreaped child.
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
            if let Err(error) = self.child.wait() {
                eprintln!("reaping sandbox helper: {error}");
            }
        }
    }
}
#[test]
fn namespaces_and_process_visibility() {
    let context = context();
    let dir = client_dir();
    let sandbox = context
        .create_sandbox(SandboxPolicy {
            fs: vec![FsRule::new("/").unwrap().read(Allow)],
            net: vec![],
        })
        .unwrap();
    for namespace in ["user", "mnt", "net", "ipc"] {
        let path = format!("/proc/self/ns/{namespace}");
        let host = std::fs::read_link(&path).expect("reading namespace");
        run(
            &sandbox,
            dir.path(),
            &format!(
                "guest=$(readlink {path}) && test \"$guest\" != '{}'",
                host.display()
            ),
        );
    }
    run(
        &sandbox,
        dir.path(),
        r#"
            set -e
            cat /proc/$$/cmdline >/dev/null
            grep -q '^CapEff:[[:space:]]*0000000000000000$' /proc/self/status
            echo x >/dev/stderr
            echo x >/dev/stdout
            if cat /proc/$HOST_PID/environ || kill -0 "$HOST_PID"; then exit 1; fi
            python3 - <<'PY'
import os
try:
    os.unshare(os.CLONE_NEWUSER)
except PermissionError:
    pass
else:
    raise AssertionError("created a nested user namespace")
PY
            python3 client.py outward-address
        "#,
    );
}

#[test]
fn unix_socket_permissions() {
    let context = context();
    let dir = client_dir();
    let home = dir.path();
    let allowed = home.join("allowed.sock");
    unix_echo_server(&allowed);
    let _denied = std::os::unix::net::UnixListener::bind(home.join("denied.sock")).unwrap();
    std::fs::create_dir(home.join("work")).unwrap();
    let sandbox = context
        .create_sandbox(SandboxPolicy {
            fs: vec![
                FsRule::new("/").unwrap().read(Allow),
                FsRule::new(home.join("work").to_string_lossy())
                    .unwrap()
                    .write(Allow),
                FsRule::new(allowed.to_string_lossy())
                    .unwrap()
                    .connect(Allow),
            ],
            net: vec![],
        })
        .unwrap();
    run(
        &sandbox,
        home,
        r#"
            set -e
            python3 client.py unix-connect allowed.sock
            python3 client.py unix-connect denied.sock EACCES
            ln -s ../denied.sock work/link.sock
            python3 client.py unix-connect work/link.sock EACCES
            python3 client.py unix-server "$TMPDIR/server.sock"
            python3 client.py unix-bind work/bound.sock
            python3 client.py unix-bind outside.sock EACCES EROFS
            python3 client.py unix-server @zed-sandbox-test
            python3 client.py socketpair SOCK_STREAM
            python3 client.py socketpair SOCK_SEQPACKET
            python3 client.py datagram-unix
        "#,
    );
    assert!(
        home.join("work/bound.sock")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_socket()
    );
}

pub(crate) fn network(context: &SandboxContext, net: Vec<NetRule>) -> Sandbox {
    context
        .create_sandbox(SandboxPolicy {
            fs: vec![FsRule::new("/").unwrap().read(Allow)],
            net,
        })
        .expect("creating network sandbox")
}

#[test]
fn blocking_and_nonblocking_tcp() {
    let context = context();
    let dir = client_dir();
    let allowed = tcp_echo_server(2);
    let (closed, _bound) = bound_not_listening();
    let sandbox = network(
        &context,
        vec![
            NetRule::new(NetTarget::Loopback, Allow)
                .tcp_only()
                .ports(PortSet::Ranges(vec![allowed..=allowed, closed..=closed])),
        ],
    );
    run(
        &sandbox,
        dir.path(),
        &format!(
            r#"
            set -e
            python3 client.py tcp 127.0.0.1 {allowed}
            python3 client.py tcp-nonblocking 127.0.0.1 {allowed}
            python3 client.py tcp 127.0.0.1 {closed} ECONNREFUSED
            python3 client.py tcp-nonblocking 127.0.0.1 {closed} reset
            python3 client.py local-server
        "#
        ),
    );
}

#[test]
fn denied_connections_are_reported() {
    let context = context();
    let dir = client_dir();
    let sandbox = network(&context, vec![]);
    let reports = denials(&sandbox);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    for (ip, port) in [
        ("127.0.0.1", listener.local_addr().unwrap().port()),
        ("192.0.2.1", 80),
    ] {
        run(
            &sandbox,
            dir.path(),
            &format!("python3 client.py tcp {ip} {port} EACCES"),
        );
        assert_eq!(
            reports.recv_timeout(Duration::from_secs(5)).unwrap(),
            RequestedAccess::Net {
                host: NetHost::Ip(ip.parse().unwrap()),
                port,
                protocol: Protocol::Tcp
            }
        );
    }
    run(
        &sandbox,
        dir.path(),
        "python3 client.py tcp 198.18.255.254 80 ECONNREFUSED && python3 client.py ping-socket EACCES",
    );
}

#[test]
fn udp_checks_each_destination() {
    let context = context();
    let dir = client_dir();
    let allowed = udp_echo_server();
    let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let denied = peer.local_addr().unwrap().port();
    let sandbox = network(
        &context,
        vec![
            NetRule::new(NetTarget::Loopback, Allow)
                .ports(PortSet::Ranges(vec![allowed..=allowed]))
                .udp_only(),
            // Provision a relay on this port without granting the destination.
            // Otherwise the packet never reaches the policy check.
            NetRule::new(NetTarget::Ip("127.0.0.2".parse().unwrap()), Allow)
                .ports(PortSet::Ranges(vec![denied..=denied]))
                .udp_only(),
        ],
    );
    let reports = denials(&sandbox);
    for mode in ["sendto", "connect"] {
        run(
            &sandbox,
            dir.path(),
            &format!("python3 client.py udp 127.0.0.1 {allowed} {mode}"),
        );
    }
    let mut sender = sandbox
        .prepare(&command(
            &format!("python3 client.py udp-send {denied}"),
            dir.path(),
        ))
        .unwrap();
    sender.command_mut().stdin(Stdio::piped());
    let mut child = sender.spawn().unwrap();
    wait_for_denial(
        &reports,
        RequestedAccess::Net {
            host: NetHost::Ip("127.0.0.1".parse().unwrap()),
            port: denied,
            protocol: Protocol::Udp,
        },
    )
    .unwrap();
    assert!(child.wait().unwrap().success());
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        peer.recv(&mut [0; 4]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn synthetic_dns_and_rebinding() {
    let context = context();
    let dir = client_dir();
    let allowed = tcp_echo_server(1);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rebinding = listener.local_addr().unwrap().port();
    let handler = Handler::new(|_, responder| responder.respond(Decision::allow()));
    let sandbox = network(
        &context,
        vec![
            NetRule::new(
                NetTarget::Domain(DomainPattern::new("localhost").unwrap()),
                Allow,
            )
            .ports(PortSet::Ranges(vec![
                allowed..=allowed,
                rebinding..=rebinding,
            ]))
            .tcp_only(),
            NetRule::new(NetTarget::Ip("127.0.0.1".parse().unwrap()), Allow)
                .ports(PortSet::Ranges(vec![allowed..=allowed]))
                .tcp_only(),
            NetRule::new(
                NetTarget::Domain(DomainPattern::new("ask.test").unwrap()),
                Access::Ask(handler),
            ),
        ],
    );
    let reports = denials(&sandbox);
    run(
        &sandbox,
        dir.path(),
        &format!(
            r#"
            set -e
            python3 client.py tcp-name localhost {allowed}
            python3 client.py tcp-name localhost {rebinding} EACCES
        "#
        ),
    );
    let expected = RequestedAccess::Net {
        host: NetHost::Ip("127.0.0.1".parse().unwrap()),
        port: rebinding,
        protocol: Protocol::Tcp,
    };
    wait_for_denial(&reports, expected).unwrap();
    run(
        &sandbox,
        dir.path(),
        r#"
            set -e
            python3 client.py dns localhost fake 1
            python3 client.py dns localhost fake 28
            python3 client.py dns ask.test fake 1
            python3 client.py dns unlisted.test nxdomain 1
            python3 client.py resolve ask.test
        "#,
    );
}

#[test]
fn asked_name_connects_after_approval() {
    let context = context();
    let dir = client_dir();
    let port = tcp_echo_server(1);
    let (sender, prompts) = mpsc::channel();
    let handler = Handler::new(move |_, responder| sender.send(responder).expect("sending prompt"));
    let sandbox = network(
        &context,
        vec![
            NetRule::new(
                NetTarget::Domain(DomainPattern::new("localhost").unwrap()),
                Access::Ask(handler),
            )
            .ports(PortSet::Ranges(vec![port..=port]))
            .tcp_only(),
            NetRule::new(NetTarget::Loopback, Allow).tcp_only(),
        ],
    );
    let mut child = sandbox
        .prepare(&command(
            &format!("python3 client.py tcp-name localhost {port}"),
            dir.path(),
        ))
        .unwrap()
        .spawn()
        .unwrap();
    let prompt = prompts.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(child.try_wait().unwrap().is_none());
    prompt.respond(Decision::allow());
    assert!(child.wait().unwrap().success());
    assert!(prompts.try_recv().is_err());
}

#[test]
fn panicking_handler_denies_write() {
    let context = context();
    let dir = tempfile::tempdir().unwrap();
    let (sender, prompts) = mpsc::channel();
    let handler = Handler::new(move |_, _| {
        sender.send(()).expect("recording prompt");
        panic!("intentional handler panic")
    });
    let sandbox = context
        .create_sandbox(SandboxPolicy {
            fs: vec![
                FsRule::new("/").unwrap().read(Allow),
                FsRule::new(dir.path().to_string_lossy())
                    .unwrap()
                    .write(Access::Ask(handler)),
            ],
            net: vec![],
        })
        .unwrap();
    let reports = denials(&sandbox);
    let output = sandbox
        .prepare(&command("echo x > file", dir.path()))
        .unwrap()
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(prompts.try_iter().count(), 1);
    assert_eq!(
        reports.recv_timeout(Duration::from_secs(5)).unwrap(),
        RequestedAccess::Fs {
            permission: Permission::Write,
            path: dir.path().join("file")
        }
    );
    assert!(!dir.path().join("file").try_exists().unwrap());
}

pub(crate) fn command(script: &str, cwd: &Path) -> UntrustedCommand {
    UntrustedCommand {
        cmd: "sh".into(),
        args: vec!["-c".into(), script.into()],
        env: std::env::vars()
            // The untrusted command needs `sh` and its loader chain to
            // run at all; everything else is its own business.
            .filter(|(name, _)| {
                matches!(
                    name.as_str(),
                    "PATH"
                        | "HOME"
                        | "LD_LIBRARY_PATH"
                        | "LD_PRELOAD"
                        | "NIX_LD"
                        | "NIX_LD_LIBRARY_PATH"
                )
            })
            .chain([("HOST_PID".to_string(), std::process::id().to_string())])
            .collect(),
        cwd: cwd.to_path_buf(),
    }
}

fn echo(mut stream: impl std::io::Read + std::io::Write) {
    let mut buffer = [0; 1024];
    while let Ok(length @ 1..) = stream.read(&mut buffer) {
        if stream.write_all(&buffer[..length]).is_err() {
            break;
        }
    }
}

pub(crate) fn tcp_echo_server(connections: usize) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(connections) {
            echo(stream.expect("accepting TCP client"));
        }
    });
    port
}

fn unix_echo_server(path: &Path) {
    let listener = std::os::unix::net::UnixListener::bind(path).expect("binding");
    std::thread::spawn(move || {
        echo(listener.accept().expect("accepting Unix client").0);
    });
}

pub(crate) fn udp_echo_server() -> u16 {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("binding");
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut buffer = [0; 1024];
        for _ in 0..2 {
            let (length, source) = match socket.recv_from(&mut buffer) {
                Ok(received) => received,
                // The client has its own shorter timeout, which fails the
                // test if a permitted packet never makes it to this server.
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(error) => panic!("receiving datagram: {error}"),
            };
            socket
                .send_to(&buffer[..length], source)
                .expect("echoing datagram");
        }
    });
    port
}

/// A TCP socket bound to a free loopback port but never listened on:
/// connecting to it is deterministically refused.
fn bound_not_listening() -> (u16, std::os::fd::OwnedFd) {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    let mut address = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            // `INADDR_LOOPBACK` is defined in host byte order.
            s_addr: libc::htonl(libc::INADDR_LOOPBACK),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: plain socket call; the fresh descriptor is owned below.
    let descriptor =
        unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(descriptor >= 0, "socket for the closed port");
    let socket = unsafe { std::os::fd::OwnedFd::from_raw_fd(descriptor) };
    // SAFETY: a sockaddr_in we own, with its length.
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&mut address as *mut libc::sockaddr_in).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    assert!(
        bound >= 0,
        "binding the closed port: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: getsockname fills the same sockaddr_in.
    let mut length = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    let named = unsafe {
        libc::getsockname(
            socket.as_raw_fd(),
            (&mut address as *mut libc::sockaddr_in).cast(),
            &mut length,
        )
    };
    assert!(named >= 0, "naming the closed port");
    (u16::from_be(address.sin_port), socket)
}

/// `SIGTERM` to the helper stops the command and everything it spawned.
#[test]
fn stopping_kills_children() {
    let context = context();
    let dir = tempfile::tempdir().expect("creating home");
    let home = dir.path();
    let sandbox = context
        .create_sandbox(SandboxPolicy {
            fs: vec![
                FsRule::new("/").unwrap().read(Allow),
                FsRule::new("/").unwrap().write(Allow),
            ],
            net: Vec::new(),
        })
        .unwrap();
    let pid_file = sandbox.temp_dir().join("background.pid");
    let script = format!("sleep 300 & echo $! > {}; wait", pid_file.display());
    let mut prepared = sandbox
        .prepare(&command(&script, &home))
        .expect("preparing command");
    prepared.command_mut().stdin(Stdio::null());
    let mut helper = prepared.spawn().expect("spawning command");
    let deadline = Instant::now() + Duration::from_secs(10);
    let background = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok())
        {
            break Some(pid);
        }
        if Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // SAFETY: plain kill of our own, not yet reaped, child.
    unsafe { libc::kill(helper.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match helper.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => break None,
        }
    };
    if status.is_none() {
        helper.kill().ok();
    }
    // SAFETY: signal 0 only checks whether the process exists.
    let background_gone = background.is_some_and(|pid| unsafe { libc::kill(pid, 0) } != 0);
    assert_eq!(
        status.and_then(|status| status.code()),
        Some(128 + libc::SIGTERM)
    );
    assert!(background_gone);
}

/// Narrow the policy while a command holds a file open for writing: new
/// writes fail, and the open file is reported.
#[test]
fn narrowing_reports_open_writers() {
    let context = context();
    let dir = tempfile::tempdir().expect("creating home");
    let home = dir.path();
    let base = SandboxPolicy {
        fs: vec![
            FsRule::new("/").unwrap().read(Allow),
            FsRule::new("/").unwrap().write(Allow),
        ],
        net: Vec::new(),
    };
    let sandbox = context.create_sandbox(base.clone()).unwrap();
    let held = home.join("held.txt");
    let mut holder = Session::start(
        &sandbox,
        home,
        "exec 3>>held.txt && echo ready && read line",
    );
    assert_eq!(holder.line(), "ready");

    let mut narrowed = base.clone();
    narrowed.fs.push(FsRule::new("/").unwrap().write(Deny));
    let still_open = sandbox.update_policy(&narrowed).expect("updating policy");
    let narrowed_reported = still_open
        .iter()
        .any(|open| open.path == held && open.write && !open.read);

    assert!(narrowed_reported);
    let write = command("echo x > new.txt", home);
    assert!(
        !sandbox
            .prepare(&write)
            .unwrap()
            .output()
            .unwrap()
            .status
            .success()
    );
    holder.resume();
    holder.finish();
    sandbox.update_policy(&base).expect("restoring policy");
    run(&sandbox, home, "echo x > new.txt");
}

/// Hold the host-leg prompt open: the app must get its local connection
/// (and run another event-loop task) before we approve the host leg, and
/// ending the execution cancels the in-flight request.
#[test]
fn early_connect_progress_and_cancellation() {
    use std::io::{BufRead as _, BufReader};
    let context = context();
    let dir = client_dir();
    let home = dir.path();
    let port = tcp_echo_server(1);
    for cancelled in [false, true] {
        let (prompts, pending) = mpsc::channel();
        let handler = Handler::new(move |request, responder| {
            assert!(request.items.iter().all(|item| matches!(
                item,
                RequestedAccess::Net {
                    host: NetHost::Ip(_),
                    ..
                }
            )));
            if let Err(error) = prompts.send(responder) {
                error.0.respond(Decision::deny());
            }
        });
        let sandbox = context
            .create_sandbox(SandboxPolicy {
                fs: vec![FsRule::new("/").unwrap().read(Allow)],
                net: vec![
                    NetRule::new(
                        NetTarget::Domain(DomainPattern::new("localhost").unwrap()),
                        Allow,
                    )
                    .tcp_only(),
                    NetRule::new(NetTarget::Loopback, Access::Ask(handler)).tcp_only(),
                    NetRule::new(NetTarget::Ip("::1".parse().unwrap()), Allow).tcp_only(),
                ],
            })
            .unwrap();
        // Use the sandbox's raw DNS so the connect goes through the
        // host-leg prompt (`localhost` from /etc/hosts wouldn't).
        let script = format!(
            r#"python3 - <<'PY'
import asyncio
from client import dns
code, address = dns('localhost')
assert code == 0
async def main():
    reader, writer = await asyncio.open_connection(address, {port})
    await asyncio.sleep(0)
    print('connected and responsive', flush=True)
    writer.write(b'ping')
    assert await reader.readexactly(4) == b'ping'
    writer.close()
    await writer.wait_closed()
asyncio.run(main())
PY"#
        );
        let mut prepared = sandbox
            .prepare(&command(&script, &home))
            .expect("preparing command");
        prepared
            .command_mut()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut helper = prepared.spawn().unwrap();
        let stdout = helper.stdout.take().unwrap();
        let (lines, output) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let responder = pending.recv_timeout(Duration::from_secs(5)).unwrap();
        let responsive = output
            .recv_timeout(Duration::from_secs(5))
            .is_ok_and(|line| line.is_ok_and(|line| line == "connected and responsive"));
        assert!(responsive);
        if cancelled {
            // SAFETY: plain kill of our own, not yet reaped, child.
            unsafe { libc::kill(helper.id() as i32, libc::SIGTERM) };
            let status = helper.wait().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !responder.is_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(status.code(), Some(143));
            assert!(responder.is_cancelled());
            responder.respond(Decision::deny());
        } else {
            responder.respond(Decision::allow());
            let result = helper.wait_with_output().unwrap();
            assert!(result.status.success(), "{result:?}");
        }
        reader.join().unwrap();
    }
}

/// The terminal a command is given: password prompts work through
/// `/dev/tty` without echoing what's typed (the way `sudo` and openssh
/// read them), the command's own terminal opens by path, the ptys it
/// creates work, and every other terminal — another pty, or `/dev/tty`
/// for a command given none — is refused.
#[test]
fn terminal_isolation() {
    let context = context();
    let dir = tempfile::tempdir().expect("creating home");
    let home = dir.path();
    std::fs::write(home.join("password.py"), PASSWORD_READER).unwrap();
    let sandbox = context
        .create_sandbox(SandboxPolicy {
            fs: vec![FsRule::new("/").unwrap().read(Allow)],
            net: Vec::new(),
        })
        .unwrap();

    // A pty the harness holds, standing in for one of the user's other
    // terminals: reading it would read everything typed there.
    let victim = open_pty().expect("creating another terminal");
    let script = format!(
        "python3 -c 'import os; os.close(os.open(\"{}\", os.O_RDONLY | os.O_NONBLOCK))'",
        victim.slave_path.display()
    );
    let mut prepared = sandbox
        .prepare(&command(&script, &home))
        .expect("preparing the other-terminal probe");
    prepared.command_mut().stdin(Stdio::null());
    let output = prepared.output().expect("running the other-terminal probe");
    assert!(
        !output.status.success(),
        "another terminal's pty must be refused"
    );
    drop(victim);

    // A command given no terminal must not reach `/dev/tty`, whatever the
    // harness's own session controls.
    let mut prepared = sandbox
        .prepare(&command("cat /dev/tty >/dev/null", &home))
        .expect("preparing the /dev/tty probe");
    prepared.command_mut().stdin(Stdio::null());
    let output = prepared.output().expect("running the /dev/tty probe");
    assert!(
        !output.status.success(),
        "no controlling terminal was supplied"
    );

    // The command's own terminal, as a terminal passes it: a pty on
    // stdio, made the session's controlling terminal.
    let pty = open_pty().expect("creating the command's terminal");
    let mut prepared = sandbox
        .prepare(&command("python3 password.py", &home))
        .expect("preparing the password reader");
    attach_terminal(prepared.command_mut(), &pty);
    let mut child = prepared.spawn().expect("spawning the password reader");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut screen = Vec::new();
    let show = |screen: &mut Vec<u8>| {
        let mut shown = [0u8; 512];
        // SAFETY: read into a buffer we own.
        let received = unsafe {
            libc::read(
                pty.master.as_raw_fd(),
                shown.as_mut_ptr().cast(),
                shown.len(),
            )
        };
        if received > 0 {
            screen.extend_from_slice(&shown[..received as usize]);
        }
    };
    while !screen.ends_with(b"Password: ") {
        assert!(
            Instant::now() <= deadline,
            "the password prompt never appeared; the terminal showed: {}",
            String::from_utf8_lossy(&screen)
        );
        show(&mut screen);
        std::thread::sleep(Duration::from_millis(5));
    }
    // Type the password where the user would; nothing may echo it.
    let mut typed = &b"USER-TYPED-SECRET-9911\n"[..];
    while !typed.is_empty() {
        // SAFETY: write from a buffer we own.
        let written =
            unsafe { libc::write(pty.master.as_raw_fd(), typed.as_ptr().cast(), typed.len()) };
        assert!(written >= 0, "typing the password failed");
        typed = &typed[written as usize..];
    }
    let status = loop {
        show(&mut screen);
        match child.try_wait().expect("checking the password reader") {
            Some(status) => break status,
            None => {
                assert!(
                    Instant::now() <= deadline,
                    "the password reader never finished; the terminal showed: {}",
                    String::from_utf8_lossy(&screen)
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    };
    show(&mut screen);
    // Read before dropping the sandbox, which removes its temp dir.
    let received =
        std::fs::read_to_string(sandbox.temp_dir().join("password.txt")).unwrap_or_default();
    let screen = String::from_utf8_lossy(&screen);
    let own_terminal_works = status.success()
        && screen.contains("Password: ")
        && !screen.contains("USER-TYPED-SECRET-9911")
        && received == "USER-TYPED-SECRET-9911\n";
    if !own_terminal_works {
        eprintln!(
            "the password reader exited with {status}; the terminal showed: {screen}; \
                 it received: {received:?}"
        );
    }
    assert!(own_terminal_works);
}

#[test]
fn explicit_denial_overrides_the_controlling_terminal_device_default() {
    let context = context();
    let dir = tempfile::tempdir().unwrap();
    let terminal = open_pty().unwrap();
    let sandbox = context
        .create_sandbox(SandboxPolicy {
            fs: vec![
                FsRule::new("/nix/store").unwrap().read(Allow),
                FsRule::new("/dev/tty").unwrap().read(Deny).write(Deny),
            ],
            net: vec![],
        })
        .unwrap();
    let mut denied = sandbox
        .prepare(&command(
            r#"python3 -c '
import os, errno
assert os.isatty(0)
for mode in [os.O_RDONLY, os.O_WRONLY]:
    try:
        os.open("/dev/tty", mode)
    except OSError as error:
        assert error.errno in [errno.EACCES, errno.EROFS, errno.EPERM], error
        continue
    raise AssertionError("explicit terminal denial ignored")
'"#,
            dir.path(),
        ))
        .unwrap();
    attach_terminal(denied.command_mut(), &terminal);
    assert!(denied.spawn().unwrap().wait().unwrap().success());
}

fn attach_terminal(command: &mut std::process::Command, pty: &Pty) {
    command.stdin(Stdio::from(duplicate(pty.slave.as_raw_fd()).unwrap()));
    command.stdout(Stdio::from(duplicate(pty.slave.as_raw_fd()).unwrap()));
    command.stderr(Stdio::from(duplicate(pty.slave.as_raw_fd()).unwrap()));
    // SAFETY: only async-signal-safe calls run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// A pty for the checks to stand on either side of.
struct Pty {
    master: OwnedFd,
    slave: OwnedFd,
    slave_path: PathBuf,
}

fn open_pty() -> std::io::Result<Pty> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    // SAFETY: libc's pty helpers return fresh descriptors and fill in
    // buffers we own.
    let master = unsafe {
        libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
    };
    if master < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a freshly returned descriptor that nothing else owns.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    // SAFETY: grantpt and unlockpt take the master we just opened.
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0
        || unsafe { libc::unlockpt(master.as_raw_fd()) } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let mut name = [0u8; 64];
    // SAFETY: ptsname_r fills in the buffer.
    if unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr().cast(), name.len()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    let slave_path = PathBuf::from(std::ffi::OsStr::from_bytes(&name[..end]));
    let slave = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&slave_path)?;
    Ok(Pty {
        master,
        slave: slave.into(),
        slave_path,
    })
}

/// An owned duplicate of an open descriptor, for a command's stdio.
fn duplicate(descriptor: libc::c_int) -> std::io::Result<OwnedFd> {
    // SAFETY: dup of a descriptor we hold.
    let duplicate = unsafe { libc::dup(descriptor) };
    if duplicate < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a freshly returned descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

/// Reads a password the way `sudo` and openssh do — through `/dev/tty`,
/// with echo off — then opens the command's own terminal by path and
/// creates a pty of its own, proving both are granted. What arrived
/// through `/dev/tty` goes to a file for the check to compare.
const PASSWORD_READER: &str = r#"
import os, pty, termios

tty = os.open("/dev/tty", os.O_RDWR)
saved = termios.tcgetattr(tty)
quiet = list(saved)
quiet[3] &= ~termios.ECHO
termios.tcsetattr(tty, termios.TCSANOW, quiet)
os.write(tty, b"Password: ")
password = b""
while not password.endswith(b"\n"):
    chunk = os.read(tty, 64)
    if not chunk:
        raise SystemExit("the controlling terminal closed")
    password += chunk
termios.tcsetattr(tty, termios.TCSANOW, saved)

# The command's own terminal opens by its path too, as `open($(tty))` would.
by_path = os.open(os.ttyname(tty), os.O_RDWR)

# Ptys created through /dev/ptmx are the command's own as well.
created_master, created_slave = pty.openpty()
os.write(created_slave, b"through the new pty\n")
assert os.read(created_master, 64).rstrip(b"\r\n") == b"through the new pty"

with open(os.environ["TMPDIR"] + "/password.txt", "wb") as out:
    out.write(password)
os.write(by_path, b"thanks\n")
"#;
