use super::*;

mod approval_is_scoped_to_request_and_sandbox {
    use super::*;
    use sandbox_linux::{Access, Decision, FsRule, Handler, Rule, SandboxPolicy};

    #[test]
    fn shared_handler_does_not_share_one_time_or_remembered_approvals() {
        let context = host::context();
        let dir = tempfile::tempdir().unwrap();
        let first_path = dir.path().join("first");
        let second_path = dir.path().join("second");
        let (sender, requests) = std::sync::mpsc::channel();
        let rule = FsRule::new(dir.path().to_string_lossy())
            .unwrap()
            .write(Access::Allow);
        let answers = std::sync::Mutex::new(
            [
                Decision::allow(),
                Decision::deny(),
                Decision {
                    allow: true,
                    remember: vec![Rule::Fs(rule)],
                },
                Decision::deny(),
            ]
            .into_iter(),
        );
        let handler = Handler::new(move |request, responder| {
            sender.send(request.items).unwrap();
            responder.respond(answers.lock().unwrap().next().expect("unexpected prompt"));
        });
        let policy = SandboxPolicy {
            fs: vec![
                FsRule::new("/").unwrap().read(Access::Allow),
                FsRule::new(dir.path().to_string_lossy())
                    .unwrap()
                    .write(Access::Ask(handler)),
            ],
            net: vec![],
        };
        let first = context.create_sandbox(policy.clone()).unwrap();
        let second = context.create_sandbox(policy).unwrap();
        host::run(
            &first,
            dir.path(),
            "echo once > first && ! echo denied > second",
        );
        host::run(
            &first,
            dir.path(),
            "echo remembered > first && echo allowed > second",
        );
        host::run(&second, dir.path(), "! echo denied > first");
        assert_eq!(read(&first_path).unwrap(), b"remembered\n");
        assert_eq!(read(&second_path).unwrap(), b"allowed\n");
        let expected = [&first_path, &second_path, &first_path, &first_path].map(|path| {
            vec![sandbox_linux::RequestedAccess::Fs {
                permission: Permission::Write,
                path: path.clone(),
            }]
        });
        assert_eq!(requests.try_iter().collect::<Vec<_>>(), expected);
    }
}

mod permissions_govern_acquisition {
    use super::*;
    use crate::host::{Session, context, network};
    use sandbox_linux::{
        Access, FsRule, NetHost, NetRule, Protocol, RequestedAccess, SandboxPolicy,
    };

    #[test]
    fn old_tcp_connection_still_works_but_a_new_one_is_denied() {
        let context = context();
        let dir = tempfile::tempdir().unwrap();
        let port = host::tcp_echo_server(1);
        let sandbox = network(
            &context,
            vec![NetRule::parse(&format!("tcp/127.0.0.1:{port}"), Access::Allow).unwrap()],
        );
        let mut guest = Session::start(
            &sandbox,
            dir.path(),
            &format!(
                r#"python3 -c '
import socket
peer = ("127.0.0.1", {port})
stream = socket.create_connection(peer)
stream.settimeout(5)
print("connected", flush=True)
input()
stream.sendall(b"x")
assert stream.recv(1) == b"x"
stream.close()
try:
    socket.create_connection(peer)
except PermissionError:
    pass
else:
    raise AssertionError("new connection after revocation")
'"#
            ),
        );
        assert_eq!(guest.line(), "connected");
        let report = sandbox
            .update_policy(&SandboxPolicy {
                fs: vec![FsRule::new("/").unwrap().read(Access::Allow)],
                net: vec![],
            })
            .unwrap();
        assert!(report.is_empty(), "{report:?}");
        guest.resume();
        guest.finish();
    }

    #[test]
    fn old_udp_flow_still_works_but_a_new_one_is_denied() {
        let context = context();
        let dir = tempfile::tempdir().unwrap();
        let port = host::udp_echo_server();
        let sandbox = network(
            &context,
            vec![NetRule::parse(&format!("udp/127.0.0.1:{port}"), Access::Allow).unwrap()],
        );
        let reports = harness::denials(&sandbox);
        let mut guest = Session::start(
            &sandbox,
            dir.path(),
            &format!(
                r#"python3 -c '
import socket
peer = ("127.0.0.1", {port})
original = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
original.settimeout(5)
original.connect(peer)
original.send(b"a")
assert original.recv(1) == b"a"
print("ready", flush=True)
input()
original.send(b"b")
assert original.recv(1) == b"b"
fresh = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
fresh.connect(peer)
fresh.send(b"c")
print("sent", flush=True)
input()
'"#
            ),
        );
        assert_eq!(guest.line(), "ready");
        let report = sandbox
            .update_policy(&SandboxPolicy {
                fs: vec![FsRule::new("/").unwrap().read(Access::Allow)],
                net: vec![],
            })
            .unwrap();
        assert!(report.is_empty(), "{report:?}");
        guest.resume();
        assert_eq!(guest.line(), "sent");
        harness::wait_for_denial(
            &reports,
            RequestedAccess::Net {
                host: NetHost::Ip("127.0.0.1".parse().unwrap()),
                port,
                protocol: Protocol::Udp,
            },
        )
        .unwrap();
        guest.resume();
        guest.finish();
    }
}

mod operation_performed_is_the_operation_authorised {
    use super::*;

    #[test]
    fn changing_the_callers_path_buffer_does_not_change_the_approved_read() {
        use std::os::fd::FromRawFd as _;
        use std::sync::atomic::{AtomicU8, Ordering};
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_home();
            assert_eq!(std::env::current_dir().unwrap(), dir);
            ctx.set_rules([fs(&dir).write(Allow)]);
            write("a", "first").unwrap();
            write("b", "second").unwrap();
            ctx.set_rules([fs(&dir).read(Ask)]);
            let path = [AtomicU8::new(b'a'), AtomicU8::new(0)];
            thread::scope(|scope| {
                let reader = scope.spawn(|| {
                    // The kernel receives a pointer, not Rust's borrowed Path.
                    // Both possible values are valid one-byte C strings for
                    // the whole call, including while the prompt is open.
                    let fd = unsafe { libc::open(path.as_ptr().cast(), libc::O_RDONLY) };
                    if fd == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // SAFETY: open returned a fresh descriptor.
                    let mut file = unsafe { File::from_raw_fd(fd) };
                    let mut contents = String::new();
                    file.read_to_string(&mut contents)?;
                    Ok(contents)
                });
                let prompt = ctx.wait_for_ask(Permission::Read, &dir.join("a"));
                path[0].store(b'b', Ordering::SeqCst);
                prompt.allow();
                assert_eq!(reader.join().unwrap().unwrap(), "first");
            });
        });
    }

    #[test]
    fn approval_does_not_follow_a_replacement_at_the_same_path() {
        let context = host::context();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let original = dir.path().join("original");
        write(&path, "first").unwrap();
        let (sender, prompts) = std::sync::mpsc::channel();
        let handler = sandbox_linux::Handler::new(move |request, responder| {
            sender.send((request, responder)).unwrap();
        });
        let sandbox = context
            .create_sandbox(sandbox_linux::SandboxPolicy {
                fs: vec![
                    sandbox_linux::FsRule::new("/")
                        .unwrap()
                        .read(sandbox_linux::Access::Allow),
                    sandbox_linux::FsRule::new(path.to_string_lossy())
                        .unwrap()
                        .write(sandbox_linux::Access::Ask(handler)),
                ],
                net: vec![],
            })
            .unwrap();
        let guest = host::Session::start(
            &sandbox,
            dir.path(),
            r#"python3 -c '
try:
    with open("file", "w") as output:
        output.write("approved")
except OSError:
    pass
'"#,
        );
        let (request, responder) = prompts
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            request.items,
            [sandbox_linux::RequestedAccess::Fs {
                permission: Permission::Write,
                path: path.clone()
            }]
        );
        fs::rename(&path, &original).unwrap();
        write(&path, "replacement").unwrap();
        responder.respond(sandbox_linux::Decision::allow());
        guest.finish();
        assert_eq!(read(&path).unwrap(), b"replacement");
    }
}

mod network_grant_is_destination_specific {
    use super::*;
    use sandbox_linux::{Access, NetRule};

    #[test]
    fn tcp_domain_grant_does_not_cover_udp_to_the_same_port() {
        let context = host::context();
        let dir = host::client_dir();
        let peer = std::net::UdpSocket::bind("192.0.2.1:0").unwrap();
        let port = peer.local_addr().unwrap().port();
        let sandbox = host::network(
            &context,
            vec![
                NetRule::parse(&format!("tcp/example.com:{port}"), Access::Allow).unwrap(),
                // Keep this port observable without granting UDP to the domain.
                NetRule::parse(&format!("udp/127.0.0.2:{port}"), Access::Allow).unwrap(),
            ],
        );
        let reports = harness::denials(&sandbox);
        let mut guest = host::Session::start(
            &sandbox,
            dir.path(),
            &format!(
                r#"python3 -c '
import socket
from client import dns
code, address = dns("example.com")
assert code == 0
udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
udp.connect((address, {port}))
udp.send(b"test")
print("sent", flush=True)
input()
'"#
            ),
        );
        assert_eq!(guest.line(), "sent");
        harness::wait_for_denial(
            &reports,
            sandbox_linux::RequestedAccess::Net {
                host: sandbox_linux::NetHost::Domain("example.com".into()),
                port,
                protocol: sandbox_linux::Protocol::Udp,
            },
        )
        .unwrap();
        guest.resume();
        guest.finish();
        peer.set_nonblocking(true).unwrap();
        assert_eq!(
            peer.recv(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }

    #[test]
    fn same_ip_does_not_grant_a_second_name_a_literal_or_another_port() {
        let context = host::context();
        let dir = host::client_dir();
        let listener = std::net::TcpListener::bind("192.0.2.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let other = std::net::TcpListener::bind("192.0.2.1:0").unwrap();
        let other_port = other.local_addr().unwrap().port();
        let sandbox = host::network(
            &context,
            vec![NetRule::parse(&format!("tcp/example.com:{port}"), Access::Allow).unwrap()],
        );
        host::run(
            &sandbox,
            dir.path(),
            &format!(
                r#"set -e
python3 -c '
from client import dns
import socket
code, ip = dns("example.com")
assert code == 0
with socket.create_connection((ip, {port})) as stream:
    stream.sendall(b"arbitrary payload")
'
python3 client.py domain docs.example.com {port} deny
python3 client.py tcp 192.0.2.1 {port} EACCES
python3 client.py domain example.com {other_port} deny"#
            ),
        );
        listener.set_nonblocking(true).unwrap();
        let mut stream = listener.accept().unwrap().0;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut payload = String::new();
        stream.read_to_string(&mut payload).unwrap();
        assert_eq!(payload, "arbitrary payload");
    }
}

mod fails_closed {
    use super::*;

    #[test]
    fn an_unavailable_supervisor_cannot_turn_a_denial_into_a_write() {
        let (context, supervisor) = host::context_with_pid();
        let sandbox = host::network(&context, vec![]);
        let dir = tempfile::tempdir().unwrap();
        let mut guest = host::Session::start(
            &sandbox,
            dir.path(),
            r#"python3 -c '
print("ready", flush=True)
input()
try:
    open("canary", "w").close()
except OSError:
    print("blocked", flush=True)
'"#,
        );
        assert_eq!(guest.line(), "ready");
        // SAFETY: context owns this specific unreaped child, not the helper
        // running the probe. Wait for its control connection to close.
        assert_eq!(unsafe { libc::kill(supervisor, libc::SIGKILL) }, 0);
        assert!(
            sandbox
                .update_policy(&sandbox_linux::SandboxPolicy::default())
                .is_err()
        );
        guest.resume();
        assert_eq!(guest.line(), "blocked");
        guest.finish();
        assert!(!dir.path().join("canary").try_exists().unwrap());
    }

    #[test]
    fn unanswered_responder_denies_and_panics_in_debug_or_warns_in_release() {
        use sandbox_linux::{Access, FsRule, Handler, SandboxPolicy};
        let context = host::context();
        let dir = tempfile::tempdir().unwrap();
        let (sender, dropped) = std::sync::mpsc::channel();
        let handler = Handler::new(move |_, responder| {
            sender.send(harness::drop_responder(responder)).unwrap();
        });
        let sandbox = context
            .create_sandbox(SandboxPolicy {
                fs: vec![
                    FsRule::new("/").unwrap().read(Access::Allow),
                    FsRule::new(dir.path().to_string_lossy())
                        .unwrap()
                        .write(Access::Ask(handler)),
                ],
                net: vec![],
            })
            .unwrap();
        host::run(&sandbox, dir.path(), "if echo x > file; then exit 1; fi");
        let (panicked, warned) = dropped
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(panicked, cfg!(debug_assertions));
        if !cfg!(debug_assertions) {
            assert!(warned, "unanswered responder did not log a warning");
        }
        assert!(!dir.path().join("file").try_exists().unwrap());
    }

    #[test]
    fn baseline_has_no_fixture_grants() {
        in_sandbox(|| {
            let ctx = SandboxTestContext::baseline();
            for dir in [ctx.dir_in_home(), ctx.dir_in_tmp()] {
                let error = write(dir.join("notes.txt"), "hello").unwrap_err();
                assert_eq!(error.kind(), ErrorKind::ReadOnlyFilesystem);
            }
        });
    }
}

mod permission_for_one_operation_does_not_imply_another {
    use super::*;

    #[test]
    fn read_write_open_requires_both_grants() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_home().join("file");
            let open = || File::options().read(true).write(true).open(&path);
            ctx.set_rules([fs(&path).write(Allow)]);
            write(&path, "data").unwrap();
            assert_denied(open());
            ctx.set_rules([fs(&path).read(Allow)]);
            assert_denied(open());
            ctx.add_rule(fs(&path).write(Allow));
            open().unwrap();
        });
    }

    #[test]
    fn reading_does_not_authorise_timestamp_changes() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_tmp().join("file");
            ctx.set_rules([fs(&path).write(Allow)]);
            write(&path, "data").unwrap();
            ctx.set_rules([fs(&path).read(Allow)]);
            let mut file = File::open(&path).unwrap();
            let mut content = String::new();
            file.read_to_string(&mut content).unwrap();
            assert_eq!(content, "data");
            let before = file.metadata().unwrap().modified().unwrap();
            assert_denied(file.set_modified(std::time::UNIX_EPOCH));
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), before);
        });
    }
}
