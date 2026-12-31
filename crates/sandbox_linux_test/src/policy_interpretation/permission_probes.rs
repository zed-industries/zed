use super::*;
use std::os::unix::ffi::OsStrExt as _;

fn access(path: &std::path::Path, mode: i32) -> std::io::Result<()> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is a live, nul-terminated string.
    if unsafe { libc::access(path.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[test]
fn read_probes_require_read() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let path = ctx.dir_in_home().join("file");
        ctx.set_rules([fs(&path).write(Allow)]);
        write(&path, "").unwrap();
        ctx.set_rules([fs(&path).read(Allow)]);
        access(&path, libc::R_OK).unwrap();
        ctx.set_rules([fs(&path).write(Allow)]);
        assert_denied(access(&path, libc::R_OK));
    });
}

#[test]
fn write_probes_require_write_including_combined_probes() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let path = ctx.dir_in_home().join("file");
        ctx.set_rules([fs(&path).write(Allow)]);
        write(&path, "").unwrap();
        access(&path, libc::W_OK).unwrap();
        ctx.set_rules([fs(&path).read(Allow)]);
        assert_denied(access(&path, libc::W_OK));
        assert_denied(access(&path, libc::R_OK | libc::W_OK));
    });
}

#[test]
fn read_probe_asks_instead_of_assuming_success() {
    use sandbox_linux::{Access, Decision, FsRule, Handler, RequestedAccess, SandboxPolicy};
    let context = host::context();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    write(&path, "").unwrap();
    let (send, prompts) = std::sync::mpsc::channel();
    let handler = Handler::new(move |request, responder| {
        send.send(request.items).unwrap();
        responder.respond(Decision::deny());
    });
    let sandbox = context
        .create_sandbox(SandboxPolicy {
            fs: vec![
                FsRule::new("/nix/store").unwrap().read(Access::Allow),
                FsRule::new(path.to_string_lossy())
                    .unwrap()
                    .read(Access::Ask(handler)),
            ],
            net: vec![],
        })
        .unwrap();
    let probe = host::Session::start(
        &sandbox,
        dir.path(),
        r#"python3 -c 'import os; print(os.access("file", os.R_OK))'"#,
    );
    let result = probe.line();
    probe.finish();
    assert_eq!(
        prompts.try_iter().collect::<Vec<_>>(),
        [vec![RequestedAccess::Fs {
            permission: Permission::Read,
            path
        }]]
    );
    assert_eq!(result, "False");
}

#[test]
fn allowing_a_probe_once_does_not_authorise_an_open() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let path = ctx.dir_in_home().join("file");
        ctx.set_rules([fs(&path).write(Allow)]);
        write(&path, "").unwrap();
        ctx.add_rule(fs(&path).write(Ask));
        thread::scope(|scope| {
            let probe = scope.spawn(|| access(&path, libc::W_OK));
            ctx.wait_for_ask(Permission::Write, &path).allow();
            probe.join().unwrap().unwrap();
            let open = scope.spawn(|| File::options().write(true).open(&path));
            ctx.wait_for_ask(Permission::Write, &path).deny();
            assert_denied(open.join().unwrap());
        });
    });
}

#[test]
fn probe_can_be_denied_or_remembered_for_subsequent_opens() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let path = ctx.dir_in_home().join("file");
        ctx.set_rules([fs(&path).write(Allow)]);
        write(&path, "").unwrap();
        ctx.add_rule(fs(&path).write(Ask));
        thread::scope(|scope| {
            let probe = scope.spawn(|| access(&path, libc::W_OK));
            ctx.wait_for_ask(Permission::Write, &path).deny();
            assert_denied(probe.join().unwrap());
            let again = scope.spawn(|| access(&path, libc::W_OK));
            ctx.wait_for_ask(Permission::Write, &path)
                .remember(fs(&path).write(Allow));
            again.join().unwrap().unwrap();
        });
        write(path, "later").unwrap();
    });
}
