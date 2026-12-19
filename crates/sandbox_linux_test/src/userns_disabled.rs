//! Run only in the VM with user.max_user_namespaces=0.
#![cfg(target_os = "linux")]

use sandbox_linux::{Access::Allow, FsRule, SandboxContext, SandboxPolicy, UntrustedCommand};

#[test]
fn unavailable_user_namespaces_fail_closed() -> anyhow::Result<()> {
    let context = SandboxContext::with_executable(env!("CARGO_BIN_EXE_sandbox_linux_test").into())?;
    let home = tempfile::tempdir()?;
    let sandbox = context.create_sandbox(SandboxPolicy {
        fs: vec![FsRule::new("/")?.read(Allow).write(Allow)],
        net: vec![],
    })?;
    let output = sandbox
        .prepare(&UntrustedCommand {
            cmd: "/bin/sh".into(),
            args: vec!["-c".into(), "echo ran > canary".into()],
            env: Default::default(),
            cwd: home.path().into(),
        })?
        .output()?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("creating sandbox namespaces failed"),
        "{output:?}"
    );
    assert!(!home.path().join("canary").try_exists()?);
    Ok(())
}
