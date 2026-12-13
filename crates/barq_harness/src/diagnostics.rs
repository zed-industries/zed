use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspDiagnostic {
    pub file_path: String,
    pub line: u32,
    pub column: u32,
    pub severity: DiagnosticSeverity,
    pub code: Option<String>,
    pub message: String,
}

/// Formats only error diagnostics for `changed_file` capped at `max_lines` lines (default 10)
/// so the edit tool output triggers immediate 1-turn self-healing without context bloat.
pub fn format_edit_diagnostics(
    changed_file: &str,
    diagnostics: &[LspDiagnostic],
    max_lines: usize,
) -> String {
    if max_lines == 0 {
        return String::new();
    }
    let mut lines = Vec::new();
    for diagnostic in diagnostics {
        if diagnostic.file_path != changed_file || diagnostic.severity != DiagnosticSeverity::Error
        {
            continue;
        }
        let code = diagnostic.code.as_deref().unwrap_or("LSP");
        lines.push(format!(
            "{}:{}:{} [{}] {}",
            diagnostic.file_path, diagnostic.line, diagnostic.column, code, diagnostic.message
        ));
        if lines.len() >= max_lines {
            break;
        }
    }
    lines.join("\n")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum BreakerDecision {
    Clear,
    Recorded {
        strikes: usize,
        signature: String,
    },
    Trip {
        strikes: usize,
        signature: String,
        escalation_prompt: String,
    },
}

#[derive(Debug, Clone)]
pub struct DoomLoopBreaker {
    max_strikes: usize,
    last_signature: Option<String>,
    consecutive_strikes: usize,
}

impl Default for DoomLoopBreaker {
    fn default() -> Self {
        Self::new(3)
    }
}

impl DoomLoopBreaker {
    pub fn new(max_strikes: usize) -> Self {
        Self {
            max_strikes: max_strikes.max(1),
            last_signature: None,
            consecutive_strikes: 0,
        }
    }

    pub fn strikes(&self) -> usize {
        self.consecutive_strikes
    }

    pub fn record_outcome(
        &mut self,
        changed_file: &str,
        diagnostics: &[LspDiagnostic],
    ) -> BreakerDecision {
        let first_error = diagnostics.iter().find(|diagnostic| {
            diagnostic.file_path == changed_file && diagnostic.severity == DiagnosticSeverity::Error
        });

        let Some(error) = first_error else {
            self.last_signature = None;
            self.consecutive_strikes = 0;
            return BreakerDecision::Clear;
        };

        let signature = format!(
            "{}:{}:{}",
            error.file_path,
            error.code.as_deref().unwrap_or("ERR"),
            error.message.trim().to_ascii_lowercase()
        );

        if self.last_signature.as_deref() == Some(&signature) {
            self.consecutive_strikes += 1;
        } else {
            self.last_signature = Some(signature.clone());
            self.consecutive_strikes = 1;
        }

        if self.consecutive_strikes >= self.max_strikes {
            BreakerDecision::Trip {
                strikes: self.consecutive_strikes,
                signature: signature.clone(),
                escalation_prompt: format!(
                    "Circuit breaker tripped after {} identical errors ({signature}). \
                     Stop blind retries and invoke wisdomlens New Lens failure diagnosis or escalate to human.",
                    self.consecutive_strikes
                ),
            }
        } else {
            BreakerDecision::Recorded {
                strikes: self.consecutive_strikes,
                signature,
            }
        }
    }
}
