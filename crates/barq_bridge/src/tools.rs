use crate::error::BridgeError;
use barq_memory::{BarqMemory, VerifyReport};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ForgeVerifyVerdict {
    Pass,
    Fail,
    Incomplete,
    NotConfigured,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeVerifyReport {
    pub verdict: ForgeVerifyVerdict,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_verify_ledger(
    repo_root: &Path,
    expected_head: Option<&str>,
) -> Result<VerifyReport, BridgeError> {
    let memory = BarqMemory::for_repo(repo_root);
    Ok(memory.verify_ledger(expected_head)?)
}

pub fn read_handoff_summary(repo_root: &Path) -> Result<Option<String>, BridgeError> {
    let memory = BarqMemory::for_repo(repo_root);
    Ok(memory.state_store().read_raw()?)
}

pub async fn run_forge_verify(repo_root: &Path) -> Result<ForgeVerifyReport, BridgeError> {
    let output = match Command::new("forge")
        .args(["verify", "--json"])
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .output()
        .await
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ForgeVerifyReport {
                verdict: ForgeVerifyVerdict::NotConfigured,
                exit_code: None,
                stdout: String::new(),
                stderr: "forge CLI not found in PATH".to_string(),
            });
        }
        Err(error) => return Err(BridgeError::Io(error)),
    };

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let verdict = parse_forge_verdict(&stdout, &stderr, output.status.success());

    Ok(ForgeVerifyReport {
        verdict,
        exit_code: output.status.code(),
        stdout,
        stderr,
    })
}

fn parse_forge_verdict(stdout: &str, stderr: &str, success: bool) -> ForgeVerifyVerdict {
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(stdout) {
        if let Some(raw_verdict) = parsed
            .get("verdict")
            .or_else(|| parsed.get("status"))
            .and_then(serde_json::Value::as_str)
        {
            match raw_verdict.to_ascii_uppercase().as_str() {
                "PASS" => return ForgeVerifyVerdict::Pass,
                "FAIL" => return ForgeVerifyVerdict::Fail,
                "INCOMPLETE" => return ForgeVerifyVerdict::Incomplete,
                "NOT_CONFIGURED" => return ForgeVerifyVerdict::NotConfigured,
                _ => {}
            }
        }
    }

    let combined = format!("{stdout}\n{stderr}").to_ascii_uppercase();
    if combined.contains("NOT_CONFIGURED") || combined.contains("NO TEST SUITE") {
        ForgeVerifyVerdict::NotConfigured
    } else if combined.contains("INCOMPLETE") {
        ForgeVerifyVerdict::Incomplete
    } else if success {
        ForgeVerifyVerdict::Pass
    } else {
        ForgeVerifyVerdict::Fail
    }
}

