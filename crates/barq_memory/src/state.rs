use crate::error::BarqMemoryError;
use chrono::{DateTime, Utc};
use hikmah_kernel::secrets::contains_secret;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const DEFAULT_STATE_MAX_BYTES: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionHandoffState {
    pub goal: String,
    pub next_steps: Vec<String>,
    pub gotchas: Vec<String>,
    pub criteria: Vec<String>,
    pub completed: Vec<String>,
    pub handoff_owner: Option<String>,
    pub updated_at: String,
}

impl Default for SessionHandoffState {
    fn default() -> Self {
        Self {
            goal: String::new(),
            next_steps: Vec::new(),
            gotchas: Vec::new(),
            criteria: Vec::new(),
            completed: Vec::new(),
            handoff_owner: None,
            updated_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
        }
    }
}

impl SessionHandoffState {
    pub fn contains_credentials(&self) -> bool {
        if contains_secret(&self.goal)
            || self.handoff_owner.as_deref().is_some_and(contains_secret)
            || contains_secret(&self.updated_at)
        {
            return true;
        }
        self.next_steps.iter().any(|item| contains_secret(item))
            || self.gotchas.iter().any(|item| contains_secret(item))
            || self.criteria.iter().any(|item| contains_secret(item))
            || self.completed.iter().any(|item| contains_secret(item))
    }

    pub fn to_bounded_markdown(&self, max_bytes: usize) -> Result<String, BarqMemoryError> {
        let mut trimmed_state = self.clone();
        loop {
            let rendered = trimmed_state.render_markdown();
            if rendered.len() <= max_bytes {
                return Ok(rendered);
            }
            if !trimmed_state.completed.is_empty() {
                trimmed_state.completed.remove(0);
            } else if !trimmed_state.gotchas.is_empty() {
                trimmed_state.gotchas.remove(0);
            } else {
                return Err(BarqMemoryError::StateLimitExceeded { max_bytes });
            }
        }
    }

    fn render_markdown(&self) -> String {
        let mut lines = Vec::new();
        lines.push("# Forge Session State".to_string());
        lines.push(String::new());
        if let Some(owner) = &self.handoff_owner {
            lines.push(format!("Owner: {owner}"));
        }
        lines.push(format!("Updated: {}", self.updated_at));
        lines.push(String::new());

        lines.push("## Goal".to_string());
        lines.push(if self.goal.is_empty() {
            "- (none)".to_string()
        } else {
            self.goal.clone()
        });
        lines.push(String::new());

        push_section(&mut lines, "Next", &self.next_steps);
        push_section(&mut lines, "Gotchas", &self.gotchas);
        push_section(&mut lines, "Criteria", &self.criteria);
        push_section(&mut lines, "Done", &self.completed);

        lines.join("\n")
    }

    pub fn parse_markdown(markdown: &str) -> Self {
        let mut state = Self {
            updated_at: String::new(),
            ..Self::default()
        };
        let mut current_section: Option<&str> = None;
        let mut goal_lines = Vec::new();

        for line in markdown.lines() {
            let trimmed = line.trim();
            if let Some(owner) = trimmed.strip_prefix("Owner:") {
                let owner_value = owner.trim();
                if !owner_value.is_empty() {
                    state.handoff_owner = Some(owner_value.to_string());
                }
                continue;
            }
            if let Some(updated) = trimmed.strip_prefix("Updated:") {
                state.updated_at = updated.trim().to_string();
                continue;
            }
            if let Some(heading) = trimmed.strip_prefix("## ") {
                current_section = Some(heading.trim());
                continue;
            }
            if trimmed.starts_with("# ") || trimmed.is_empty() {
                continue;
            }

            let bullet = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .map(str::trim);

            match current_section {
                Some("Goal") => {
                    if trimmed != "- (none)" {
                        goal_lines.push(trimmed.to_string());
                    }
                }
                Some("Next") => {
                    if let Some(item) = bullet {
                        state.next_steps.push(item.to_string());
                    }
                }
                Some("Gotchas") => {
                    if let Some(item) = bullet {
                        state.gotchas.push(item.to_string());
                    }
                }
                Some("Criteria") => {
                    if let Some(item) = bullet {
                        state.criteria.push(item.to_string());
                    }
                }
                Some("Done") => {
                    if let Some(item) = bullet {
                        state.completed.push(item.to_string());
                    }
                }
                _ => {}
            }
        }

        state.goal = goal_lines.join("\n");
        state
    }
}

fn push_section(lines: &mut Vec<String>, heading: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    lines.push(format!("## {heading}"));
    for item in items {
        lines.push(format!("- {item}"));
    }
    lines.push(String::new());
}

#[derive(Debug, Clone)]
pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn for_repo(repo_root: impl AsRef<Path>) -> Self {
        Self {
            path: repo_root.as_ref().join(".forge").join("state.md"),
        }
    }

    pub fn from_path(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_raw(&self) -> Result<Option<String>, BarqMemoryError> {
        if !self.path.is_file() {
            return Ok(None);
        }
        Ok(Some(fs::read_to_string(&self.path)?))
    }

    pub fn read(&self) -> Result<Option<SessionHandoffState>, BarqMemoryError> {
        let Some(raw) = self.read_raw()? else {
            return Ok(None);
        };
        Ok(Some(SessionHandoffState::parse_markdown(&raw)))
    }

    pub fn write(
        &self,
        state: &SessionHandoffState,
        max_bytes: usize,
    ) -> Result<PathBuf, BarqMemoryError> {
        if state.contains_credentials() {
            return Err(BarqMemoryError::CredentialRejected {
                location: self.path.display().to_string(),
            });
        }

        let rendered = state.to_bounded_markdown(max_bytes)?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }

        let parent_dir = self
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let temp_path = parent_dir.join(format!(".state-{}.tmp", std::process::id()));
        let mut temp_file = fs::File::create(&temp_path)?;
        temp_file.write_all(rendered.as_bytes())?;
        temp_file.sync_all()?;
        fs::rename(&temp_path, &self.path)?;
        Ok(self.path.clone())
    }
}
