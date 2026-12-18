use crate::host::{context, run};
use sandbox_linux::{Access::Allow, FsRule, SandboxPolicy};

#[test]
fn routine_commands_see_the_environment_chosen_by_the_host() {
    let context = context();
    let sandbox = context
        .create_sandbox(SandboxPolicy::unrestricted())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut command = crate::host::command(
        r#"printf '%s\n' "$GREETING" | tr a-z A-Z > result && cat result"#,
        dir.path(),
    );
    command.env.insert("GREETING".into(), "hello".into());
    let output = sandbox.prepare(&command).unwrap().output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"HELLO\n");
}

#[test]
fn separate_sandboxes_observe_each_others_changes_to_shared_files() {
    let context = context();
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy {
        fs: vec![
            FsRule::new("/").unwrap().read(Allow),
            FsRule::new(dir.path().to_string_lossy())
                .unwrap()
                .write(Allow),
        ],
        net: vec![],
    };
    let first = context.create_sandbox(policy.clone()).unwrap();
    let second = context.create_sandbox(policy).unwrap();
    run(&first, dir.path(), "echo first > file");
    run(
        &second,
        dir.path(),
        "grep -qx first file && echo second > file",
    );
    run(&first, dir.path(), "grep -qx second file");
}
