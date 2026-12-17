use super::*;
use sandbox_linux::OpenFile;

#[test]
fn report_identifies_the_process_in_each_live_execution() {
    use sandbox_linux::{Access, FsRule, SandboxPolicy};
    let context = host::context();
    let dir = tempfile::tempdir().unwrap();
    let mut policy = SandboxPolicy {
        fs: vec![
            FsRule::new("/nix/store").unwrap().read(Access::Allow),
            FsRule::new(dir.path().to_string_lossy())
                .unwrap()
                .write(Access::Allow),
        ],
        net: vec![],
    };
    let sandbox = context.create_sandbox(policy.clone()).unwrap();
    let first = host::Session::start(&sandbox, dir.path(), "exec 3>first && echo $$ && read line");
    let second = host::Session::start(
        &sandbox,
        dir.path(),
        "exec 3>second && echo $$ && read line",
    );
    let pids = [
        first.line().parse::<i32>().unwrap(),
        second.line().parse::<i32>().unwrap(),
    ];
    assert_ne!(pids[0], pids[1]);
    policy.fs.push(
        FsRule::new(dir.path().to_string_lossy())
            .unwrap()
            .write(Access::Deny),
    );
    let report = sandbox.update_policy(&policy).unwrap();
    for ((mut guest, name), pid) in [(first, "first"), (second, "second")].into_iter().zip(pids) {
        assert!(
            report.contains(&OpenFile {
                pid,
                path: dir.path().join(name),
                read: false,
                write: true
            }),
            "{report:?}"
        );
        guest.resume();
        guest.finish();
    }
}

#[test]
fn asking_for_write_reports_only_write_without_prompting_or_closing() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let path = ctx.dir_in_home().join("file");
        ctx.set_rules([fs(&path).read(Allow).write(Allow)]);
        let mut file = File::create_new(&path).unwrap();
        for _ in 0..2 {
            let report = ctx.update_policy([fs(&path).read(Allow).write(Ask)]);
            assert!(
                report.contains(&OpenFile {
                    pid: std::process::id() as i32,
                    path: path.clone(),
                    read: false,
                    write: true
                }),
                "{report:?}"
            );
            file.write_all(b"x").unwrap();
        }
        assert_eq!(read(path).unwrap(), b"xx");
    });
}

#[test]
fn report_intersects_descriptor_rights_with_ask_and_deny() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let dir = ctx.dir_in_home();
        ctx.set_rules([fs(&dir).read(Allow).write(Allow)]);
        let reader = dir.join("read");
        let writer = dir.join("write");
        let both = dir.join("both");
        let allowed = dir.join("allowed");
        write(&reader, "").unwrap();
        let _read = File::open(&reader).unwrap();
        let _write = File::create(&writer).unwrap();
        let _both = File::create_new(&both).unwrap();
        let _allowed = File::create_new(&allowed).unwrap();
        let report = ctx.update_policy([
            fs(&dir).read(Ask).write(Deny),
            fs(&allowed).read(Allow).write(Allow),
        ]);
        for (path, read, write) in [
            (reader, true, false),
            (writer, false, true),
            (both, true, true),
        ] {
            assert!(
                report.contains(&OpenFile {
                    pid: std::process::id() as i32,
                    path,
                    read,
                    write
                }),
                "{report:?}"
            );
        }
        assert!(!report.iter().any(|item| item.path == allowed));
    });
}

#[test]
fn replacement_discards_remembered_rules() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let path = ctx.dir_in_home().join("file");
        ctx.set_rules([fs(&path).write(Ask)]);
        thread::scope(|scope| {
            let writer = scope.spawn(|| write(&path, "first"));
            ctx.wait_for_ask(Permission::Write, &path)
                .remember(fs(&path).write(Allow));
            writer.join().unwrap().unwrap();
        });
        write(&path, "second").unwrap();
        ctx.set_rules([]);
        assert_denied(write(path, "third"));
    });
}
