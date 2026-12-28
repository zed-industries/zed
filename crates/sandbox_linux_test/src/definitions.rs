use crate::host::{Session, context, network, run};
use sandbox_linux::{Access::Allow, FsRule, SandboxPolicy};

#[test]
fn concurrent_executions_share_policy_and_tmpdir_but_not_namespaces() {
    let context = context();
    let sandbox = network(&context, vec![]);
    let other = network(&context, vec![]);
    assert_ne!(sandbox.temp_dir(), other.temp_dir());
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
        set -e
        for ns in user mnt net ipc; do readlink /proc/self/ns/$ns; done
        echo "$TMPDIR"
        read line
        sh -c 'sh -c "echo child >> changes"'
    "#;
    let first = Session::start(&sandbox, dir.path(), script);
    let second = Session::start(&sandbox, dir.path(), script);
    for _ in 0..4 {
        assert_ne!(first.line(), second.line());
    }
    for guest in [&first, &second] {
        assert_eq!(guest.line(), sandbox.temp_dir().to_string_lossy());
    }
    sandbox
        .update_policy(&SandboxPolicy {
            fs: vec![
                FsRule::new("/").unwrap().read(Allow),
                FsRule::new(dir.path().to_string_lossy())
                    .unwrap()
                    .write(Allow),
            ],
            net: vec![],
        })
        .unwrap();
    for mut guest in [first, second] {
        guest.resume();
        guest.finish();
    }
    run(&sandbox, dir.path(), "test \"$(wc -l < changes)\" = 2");
}

#[test]
fn one_supervisor_serves_multiple_sandboxes() {
    let children = || std::fs::read_to_string("/proc/thread-self/children").unwrap();
    let (context, _) = crate::host::context_with_pid();
    let after = children();
    let first = network(&context, vec![]);
    let second = network(&context, vec![]);
    for sandbox in [&first, &second] {
        run(sandbox, sandbox.temp_dir(), "echo ok > file");
        assert_eq!(children(), after);
    }
}
