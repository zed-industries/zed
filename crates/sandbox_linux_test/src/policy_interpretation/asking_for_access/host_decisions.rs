use crate::host::{self, Session};
use sandbox_linux::{
    Access::{Allow, Ask},
    AccessRequest, Decision, FsRule, Handler, Permission, RequestedAccess, Responder, Rule,
    Sandbox, SandboxContext, SandboxPolicy,
};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

fn asking(context: &SandboxContext, dir: &Path, handler: Handler) -> Sandbox {
    context
        .create_sandbox(SandboxPolicy {
            fs: vec![
                FsRule::new("/").unwrap().read(Allow),
                FsRule::new(dir.to_string_lossy())
                    .unwrap()
                    .read(Ask(handler.clone()))
                    .write(Ask(handler)),
            ],
            net: vec![],
        })
        .unwrap()
}

#[test]
fn requesting_thread_executable_and_permissions_reach_a_shared_background_thread() {
    let context = host::context();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    std::fs::write(&path, "data").unwrap();
    let (send, prompts) = mpsc::channel();
    let handler = Handler::new(move |request, responder| {
        send.send((thread::current().id(), request, responder))
            .unwrap();
    });
    let first = asking(&context, dir.path(), handler.clone());
    let second = asking(&context, dir.path(), handler);
    let mut callback = None;
    for sandbox in [&first, &second] {
        // Without -P Python enumerates the working directory for imports,
        // prompting for read before the worker can report its thread ID.
        let guest = Session::start(
            sandbox,
            dir.path(),
            r#"python3 -P -c '
import os, threading
def worker():
    print(threading.get_native_id(), flush=True)
    print(os.readlink("/proc/self/exe"), flush=True)
    with open("file", "r+") as file:
        print(file.read(), flush=True)
thread = threading.Thread(target=worker)
thread.start()
thread.join()
'"#,
        );
        let tid = guest.line().parse::<i32>().unwrap();
        let executable = guest.line();
        let (thread, request, responder) = prompts.recv_timeout(TIMEOUT).unwrap();
        assert!(!responder.is_cancelled());
        responder.respond(Decision::allow());
        assert_ne!(thread, thread::current().id());
        assert_eq!(thread, *callback.get_or_insert(thread));
        assert_eq!(request.pid, tid);
        assert_eq!(request.executable.as_deref(), Some(Path::new(&executable)));
        assert_eq!(request.items.len(), 2);
        for permission in [Permission::Read, Permission::Write] {
            assert!(request.items.contains(&RequestedAccess::Fs {
                permission,
                path: path.clone()
            }));
        }
        assert_eq!(guest.line(), "data");
        guest.finish();
    }
}

#[test]
fn remembered_rules_apply_before_resumption_and_to_other_running_and_future_commands() {
    let context = host::context();
    let dir = tempfile::tempdir().unwrap();
    let (sender, prompts) = mpsc::channel();
    let rule = FsRule::new(dir.path().to_string_lossy())
        .unwrap()
        .write(Allow);
    let handler = Handler::new(move |request, responder| {
        sender.send(request.items).unwrap();
        responder.respond(Decision {
            allow: true,
            remember: vec![Rule::Fs(rule.clone())],
        });
    });
    let sandbox = asking(&context, dir.path(), handler);
    let mut waiting = Session::start(
        &sandbox,
        dir.path(),
        "echo ready; read line && echo x > concurrent",
    );
    assert_eq!(waiting.line(), "ready");
    host::run(&sandbox, dir.path(), "echo x > first && echo x > immediate");
    waiting.resume();
    waiting.finish();
    host::run(&sandbox, dir.path(), "echo x > future");
    assert_eq!(
        prompts.try_iter().collect::<Vec<_>>(),
        [vec![RequestedAccess::Fs {
            permission: Permission::Write,
            path: dir.path().join("first"),
        }]]
    );
}

#[test]
fn cancelled_requests_can_be_dropped_and_late_answers_have_no_effect() {
    let context = host::context();
    let dir = tempfile::tempdir().unwrap();
    let (send, prompts) = mpsc::channel();
    let handler = Handler::new(move |_, responder| send.send(responder).unwrap());
    let sandbox = asking(&context, dir.path(), handler);
    for answer_late in [false, true] {
        let writer = Session::start(&sandbox, dir.path(), "echo x > file");
        let responder = prompts.recv_timeout(TIMEOUT).unwrap();
        drop(writer);
        let deadline = Instant::now() + TIMEOUT;
        while !responder.is_cancelled() {
            assert!(Instant::now() < deadline, "request not cancelled");
            thread::yield_now();
        }
        if answer_late {
            responder.respond(Decision {
                allow: true,
                remember: vec![Rule::Fs(
                    FsRule::new(dir.path().to_string_lossy())
                        .unwrap()
                        .write(Allow),
                )],
            });
        } else {
            let (panicked, warned) = crate::harness::drop_responder(responder);
            assert!(!panicked && !warned);
        }
    }
    let writer = Session::start(&sandbox, dir.path(), "! echo x > file");
    prompts
        .recv_timeout(TIMEOUT)
        .unwrap()
        .respond(Decision::deny());
    writer.finish();
    assert!(!dir.path().join("file").try_exists().unwrap());
}

#[test]
fn identical_pending_requests_share_a_single_allow_once() {
    pending_writes("same", false);
}

#[test]
fn a_different_request_waits_and_rechecks_remembered_rules() {
    pending_writes("other", true);
}

#[test]
fn a_different_request_waits_then_prompts_again_without_a_remembered_rule() {
    pending_writes("other", false);
}

fn pending_writes(path: &str, remember: bool) {
    let (context, pid) = host::context_with_pid();
    let dir = tempfile::tempdir().unwrap();
    let (sender, prompts) = mpsc::channel::<(AccessRequest, Responder)>();
    let handler = Handler::new(move |request, responder| {
        sender.send((request, responder)).unwrap();
    });
    let sandbox = asking(&context, dir.path(), handler);
    let first = Session::start(&sandbox, dir.path(), "echo first >> same");
    let (request, responder) = prompts.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(
        request.items,
        [RequestedAccess::Fs {
            permission: Permission::Write,
            path: dir.path().join("same")
        }]
    );
    let second = Session::start(&sandbox, dir.path(), &format!("echo second >> {path}"));
    // Seeing the guest start its open isn't enough: the supervisor might
    // not yet have queued it. The first receiver waits for the response,
    // the second on the prompt queue. Idle receivers use untimed waits.
    let deadline = Instant::now() + TIMEOUT;
    while waiting_receivers(pid) < 2 {
        assert!(
            Instant::now() < deadline,
            "could not establish two pending requests"
        );
        thread::yield_now();
    }
    assert!(prompts.try_recv().is_err(), "concurrent prompt");
    if remember {
        responder.respond(Decision {
            allow: true,
            remember: vec![Rule::Fs(
                FsRule::new(dir.path().to_string_lossy())
                    .unwrap()
                    .write(Allow),
            )],
        });
    } else {
        responder.respond(Decision::allow());
    }
    if !remember && path != "same" {
        let (request, responder) = prompts.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(
            request.items,
            [RequestedAccess::Fs {
                permission: Permission::Write,
                path: dir.path().join(path),
            }]
        );
        responder.respond(Decision::allow());
    }
    first.finish();
    second.finish();
    assert!(prompts.try_recv().is_err(), "redundant prompt");
}

fn waiting_receivers(pid: i32) -> usize {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            let name = std::fs::read_to_string(path.join("comm")).ok()?;
            if !name.starts_with("zed-sandbox-rec") {
                return None;
            }
            std::fs::read_to_string(path.join("syscall")).ok()
        })
        .filter(|syscall| {
            let mut args = syscall.split_whitespace();
            args.next()
                .and_then(|number| number.parse::<libc::c_long>().ok())
                == Some(libc::SYS_futex)
                && args.nth(3).is_some_and(|timeout| timeout != "0x0")
        })
        .count()
}
