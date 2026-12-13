use crate::error::HarnessError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EditIntent {
    SymbolRename,
    LocalizedPatch,
    LargeRefactor,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EditRoute {
    LspRename,
    Hashline,
    StructureAwareDiff,
    FastApply,
}

pub fn select_edit_route(
    intent: EditIntent,
    estimated_tokens: usize,
    file_lines: usize,
) -> EditRoute {
    match intent {
        EditIntent::SymbolRename => EditRoute::LspRename,
        EditIntent::LargeRefactor => {
            if file_lines >= 500 || estimated_tokens >= 600 {
                EditRoute::FastApply
            } else {
                EditRoute::StructureAwareDiff
            }
        }
        EditIntent::LocalizedPatch => {
            if estimated_tokens < 300 && file_lines < 500 {
                EditRoute::Hashline
            } else {
                EditRoute::StructureAwareDiff
            }
        }
    }
}

pub fn line_hash(line_content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(line_content.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..4].to_string()
}

pub fn render_hashlines(source: &str) -> String {
    source
        .lines()
        .enumerate()
        .map(|(index, line)| format!("{}:{}|{}", index + 1, line_hash(line), line))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HashlineOp {
    Replace {
        line: usize,
        expected_hash: String,
        new_content: String,
    },
    Delete {
        line: usize,
        expected_hash: String,
    },
    InsertAfter {
        line: usize,
        expected_hash: String,
        new_lines: Vec<String>,
    },
}

/// Applies anchored Hashline operations atomically: all line numbers and content hashes are
/// validated before any mutation occurs.
pub fn apply_hashline_edits(source: &str, ops: &[HashlineOp]) -> Result<String, HarnessError> {
    let had_trailing_newline = source.ends_with('\n');
    let mut lines: Vec<String> = source.lines().map(ToString::to_string).collect();

    // Pre-validate every anchor before mutating so stale edits never leave partial changes.
    for op in ops {
        let (line, expected_hash) = match op {
            HashlineOp::Replace {
                line,
                expected_hash,
                ..
            }
            | HashlineOp::Delete {
                line,
                expected_hash,
            }
            | HashlineOp::InsertAfter {
                line,
                expected_hash,
                ..
            } => (*line, expected_hash),
        };
        if line == 0 || line > lines.len() {
            return Err(HarnessError::LineOutOfBounds {
                line,
                max_line: lines.len(),
            });
        }
        let actual = line_hash(&lines[line - 1]);
        if actual != *expected_hash {
            return Err(HarnessError::HashMismatch {
                line,
                expected: expected_hash.clone(),
                actual,
            });
        }
    }

    // Apply in descending line order so earlier line indices remain stable.
    let mut indexed_ops: Vec<(usize, &HashlineOp)> = ops
        .iter()
        .map(|op| {
            let line = match op {
                HashlineOp::Replace { line, .. }
                | HashlineOp::Delete { line, .. }
                | HashlineOp::InsertAfter { line, .. } => *line,
            };
            (line, op)
        })
        .collect();
    indexed_ops.sort_by_key(|left| std::cmp::Reverse(left.0));

    for (_, op) in indexed_ops {
        match op {
            HashlineOp::Replace {
                line, new_content, ..
            } => {
                lines[line - 1] = new_content.clone();
            }
            HashlineOp::Delete { line, .. } => {
                lines.remove(line - 1);
            }
            HashlineOp::InsertAfter {
                line, new_lines, ..
            } => {
                let insert_at = *line;
                for (offset, new_line) in new_lines.iter().enumerate() {
                    lines.insert(insert_at + offset, new_line.clone());
                }
            }
        }
    }

    let mut result = lines.join("\n");
    if had_trailing_newline && !result.is_empty() {
        result.push('\n');
    }
    Ok(result)
}
