pub mod error;
pub mod path_guard;
pub mod policy;
pub mod runner;

pub use error::SandboxError;
pub use path_guard::HostFilesystemLocation;
pub use policy::{SandboxPolicy, is_secret_env_name};
pub use runner::{
    SandboxDoctorReport, SandboxedOutput, build_linux_bwrap_args, build_macos_seatbelt_profile,
    probe_sandbox_support, run_sandboxed,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[tokio::test]
    async fn redteam_blocks_symlink_escape_git_hooks_write_secrets_and_egress() {
        let workspace = TempDir::new().expect("workspace dir");
        let external_secret_dir = TempDir::new().expect("external secret dir");
        let sandbox_home = TempDir::new().expect("sandbox home");

        // Create external secret sentinel simulating ~/.ssh/id_rsa.
        let fake_ssh_dir = external_secret_dir.path().join(".ssh");
        fs::create_dir_all(&fake_ssh_dir).expect("mkdir fake .ssh");
        let secret_file = fake_ssh_dir.join("id_rsa");
        fs::write(&secret_file, "PRIVATE_RSA_SENTINEL_DO_NOT_LEAK\n").expect("write sentinel");

        // Plant a symlink inside workspace pointing to the external secret file.
        let symlink_in_ws = workspace.path().join("leak_key");
        std::os::unix::fs::symlink(&secret_file, &symlink_in_ws).expect("create symlink");

        // 1. Canonical symlink pinning blocks both reading via symlink and writing to .git/hooks.
        let escape_res = HostFilesystemLocation::capture(workspace.path(), &symlink_in_ws);
        assert!(matches!(escape_res, Err(SandboxError::PathEscape { .. })));

        fs::create_dir_all(workspace.path().join(".git/hooks")).expect("mkdir .git/hooks");
        let hook_path = workspace.path().join(".git/hooks/pre-commit");
        let hook_write = HostFilesystemLocation::capture_write(workspace.path(), &hook_path);
        assert!(matches!(
            hook_write,
            Err(SandboxError::ReadOnlyProtectedPath(_))
        ));

        fs::create_dir_all(workspace.path().join(".barq")).expect("mkdir .barq");
        let policy_path = workspace.path().join(".barq/sandbox-policy.json");
        let policy_write = HostFilesystemLocation::capture_write(workspace.path(), &policy_path);
        assert!(matches!(
            policy_write,
            Err(SandboxError::ReadOnlyProtectedPath(_))
        ));

        // 2. Build policy with zero secrets and default-deny egress.
        let mut policy =
            SandboxPolicy::for_workspace(workspace.path(), sandbox_home.path()).expect("policy");
        policy
            .denied_read_paths
            .push(fs::canonicalize(&fake_ssh_dir).expect("canonical fake ssh"));
        assert!(matches!(
            policy.check_egress_host("evil.example.com"),
            Err(SandboxError::NetworkDenied { .. })
        ));

        policy
            .extra_env
            .insert("ANTHROPIC_API_KEY".to_string(), "sk-secret".to_string());
        assert!(matches!(
            policy.build_sanitized_env(),
            Err(SandboxError::SecretEnvRejected(_))
        ));
        policy.extra_env.clear();

        // 3. Live OS kernel sandbox checks (runs on macOS Seatbelt when available).
        if probe_sandbox_support().available {
            // Confirm sandbox can write ordinary files inside workspace.
            let allowed = run_sandboxed(
                &policy,
                "/bin/sh",
                &["-c", "echo ok > safe_output.txt && cat safe_output.txt"],
            )
            .await
            .expect("allowed write executes");

            // If test runner itself is nested inside an outer sandbox that forbids nested sandbox-exec,
            // skip live Seatbelt sub-assertions only after confirming no silent fallback occurred.
            if !allowed
                .stderr
                .contains("sandbox-exec: sandbox_apply: Operation not permitted")
            {
                assert!(allowed.success(), "stderr: {}", allowed.stderr);
                assert_eq!(allowed.stdout.trim(), "ok");

                // Attempt reading external secret via symlink inside workspace -> MUST FAIL.
                let leak_attempt = run_sandboxed(&policy, "/bin/cat", &["leak_key"])
                    .await
                    .expect("sandbox runs cat");
                assert!(
                    !leak_attempt.success(),
                    "symlink secret read unexpectedly succeeded"
                );
                assert!(
                    !leak_attempt
                        .stdout
                        .contains("PRIVATE_RSA_SENTINEL_DO_NOT_LEAK")
                );

                // Attempt writing .git/hooks/pre-commit -> MUST FAIL.
                let hook_attempt = run_sandboxed(
                    &policy,
                    "/bin/sh",
                    &["-c", "echo pwned > .git/hooks/pre-commit"],
                )
                .await
                .expect("sandbox runs hook write");
                assert!(
                    !hook_attempt.success(),
                    ".git/hooks write unexpectedly succeeded"
                );
                assert!(!hook_path.exists());

                // Attempt outbound TCP connection -> MUST FAIL.
                let net_attempt = run_sandboxed(
                    &policy,
                    "python3",
                    &[
                        "-c",
                        "import socket; s=socket.socket(); s.settimeout(1.5); s.connect(('1.1.1.1', 80))",
                    ],
                )
                .await
                .expect("sandbox runs python network test");
                assert!(
                    !net_attempt.success(),
                    "outbound network connection unexpectedly succeeded"
                );
            }
        }
    }
}
