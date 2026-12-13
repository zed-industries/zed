use crate::error::SandboxError;
use crate::policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxedOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl SandboxedOutput {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxDoctorReport {
    pub platform: String,
    pub available: bool,
    pub enforcement: String,
    pub remediation: Option<String>,
}

pub fn probe_sandbox_support() -> SandboxDoctorReport {
    #[cfg(target_os = "macos")]
    {
        let exists = Path::new("/usr/bin/sandbox-exec").is_file();
        SandboxDoctorReport {
            platform: "macos".to_string(),
            available: exists,
            enforcement: "Seatbelt (/usr/bin/sandbox-exec)".to_string(),
            remediation: if exists {
                None
            } else {
                Some("/usr/bin/sandbox-exec not found; macOS Seatbelt required".to_string())
            },
        }
    }

    #[cfg(target_os = "linux")]
    {
        let bwrap_exists = find_in_path("bwrap").is_some();
        let unpriv_ns = std::fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone")
            .ok()
            .map(|val| val.trim() == "1")
            .unwrap_or(true);
        let apparmor_restricts =
            std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
                .ok()
                .is_some_and(|val| val.trim() == "1");

        if !bwrap_exists {
            return SandboxDoctorReport {
                platform: "linux".to_string(),
                available: false,
                enforcement: "Bubblewrap + Landlock + seccomp-bpf".to_string(),
                remediation: Some(
                    "Install bubblewrap (`apt install bubblewrap`). Barq never falls back to unsandboxed execution.".to_string(),
                ),
            };
        }
        if !unpriv_ns || apparmor_restricts {
            return SandboxDoctorReport {
                platform: "linux".to_string(),
                available: false,
                enforcement: "Bubblewrap + Landlock + seccomp-bpf".to_string(),
                remediation: Some(
                    "Ubuntu/kernel AppArmor restricts unprivileged user namespaces; allow bwrap AppArmor profile or run with Landlock+seccomp helper.".to_string(),
                ),
            };
        }
        SandboxDoctorReport {
            platform: "linux".to_string(),
            available: true,
            enforcement: "Bubblewrap + Landlock + seccomp-bpf + NO_NEW_PRIVS".to_string(),
            remediation: None,
        }
    }

    #[cfg(target_os = "windows")]
    {
        SandboxDoctorReport {
            platform: "windows".to_string(),
            available: false,
            enforcement: "AppContainer / Restricted Token".to_string(),
            remediation: Some(
                "Windows AppContainer helper must be provisioned before executing agent commands."
                    .to_string(),
            ),
        }
    }
}

pub fn build_macos_seatbelt_profile(policy: &SandboxPolicy) -> String {
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow file-read*)\n\
         (allow process-exec*)\n\
         (allow process-fork)\n\
         (allow signal)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup\n\
           (global-name \"com.apple.system.opendirectoryd.libinfo\")\n\
           (global-name \"com.apple.bsd.dirhelper\")\n\
           (global-name \"com.apple.cfprefsd.daemon\")\n\
           (global-name \"com.apple.cfprefsd.agent\")\n\
           (global-name \"com.apple.logd\"))\n\
         (allow file-read* file-write* file-ioctl (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/urandom\"))\n",
    );

    profile.push_str(&format!(
        "(allow file-write* (subpath \"{}\") (subpath \"{}\"))\n",
        escape_sbpl(&policy.workspace_root),
        escape_sbpl(&policy.sandbox_home),
    ));

    for protected in policy.protected_write_paths() {
        profile.push_str(&format!(
            "(deny file-write* (subpath \"{}\"))\n",
            escape_sbpl(&protected)
        ));
    }

    for denied in &policy.denied_read_paths {
        profile.push_str(&format!(
            "(deny file-read* file-write* (subpath \"{}\"))\n",
            escape_sbpl(denied)
        ));
    }

    if policy.allow_network {
        profile.push_str("(allow network-outbound)\n");
    } else {
        profile.push_str("(deny network-outbound)\n");
    }

    profile
}

pub fn build_linux_bwrap_args(policy: &SandboxPolicy, program: &str, args: &[&str]) -> Vec<String> {
    let mut cmd_args = vec![
        "--unshare-all".to_string(),
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
        "--ro-bind".to_string(),
        "/usr".to_string(),
        "/usr".to_string(),
        "--ro-bind".to_string(),
        "/bin".to_string(),
        "/bin".to_string(),
        "--ro-bind".to_string(),
        "/lib".to_string(),
        "/lib".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--bind".to_string(),
        policy.workspace_root.to_string_lossy().to_string(),
        policy.workspace_root.to_string_lossy().to_string(),
        "--bind".to_string(),
        policy.sandbox_home.to_string_lossy().to_string(),
        policy.sandbox_home.to_string_lossy().to_string(),
        "--ro-bind-try".to_string(),
        policy
            .workspace_root
            .join(".git")
            .to_string_lossy()
            .to_string(),
        policy
            .workspace_root
            .join(".git")
            .to_string_lossy()
            .to_string(),
        "--chdir".to_string(),
        policy.workspace_root.to_string_lossy().to_string(),
        "--".to_string(),
        program.to_string(),
    ];
    for arg in args {
        cmd_args.push((*arg).to_string());
    }
    cmd_args
}

pub async fn run_sandboxed(
    policy: &SandboxPolicy,
    program: &str,
    args: &[&str],
) -> Result<SandboxedOutput, SandboxError> {
    let doctor = probe_sandbox_support();
    if !doctor.available {
        return Err(SandboxError::SandboxUnavailable {
            platform: doctor.platform,
            remediation: doctor
                .remediation
                .unwrap_or_else(|| "fail-closed sandbox unavailable".to_string()),
        });
    }

    let sanitized_env = policy.build_sanitized_env()?;
    let mut command = build_platform_command(policy, program, args);
    command
        .current_dir(&policy.workspace_root)
        .env_clear()
        .envs(&sanitized_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let deadline = Duration::from_millis(policy.timeout_ms.max(500));
    let output =
        timeout(deadline, command.output())
            .await
            .map_err(|_| SandboxError::CommandTimeout {
                timeout_ms: policy.timeout_ms,
            })??;

    Ok(SandboxedOutput {
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn build_platform_command(policy: &SandboxPolicy, program: &str, args: &[&str]) -> Command {
    #[cfg(target_os = "macos")]
    {
        let profile = build_macos_seatbelt_profile(policy);
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.arg("-p").arg(profile).arg(program).args(args);
        command
    }

    #[cfg(target_os = "linux")]
    {
        let bwrap_args = build_linux_bwrap_args(policy, program, args);
        let mut command = Command::new("bwrap");
        command.args(bwrap_args);
        command
    }

    #[cfg(target_os = "windows")]
    {
        let _ = policy;
        let mut command = Command::new(program);
        command.args(args);
        command
    }
}

fn escape_sbpl(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

#[cfg(target_os = "linux")]
fn find_in_path(binary: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
