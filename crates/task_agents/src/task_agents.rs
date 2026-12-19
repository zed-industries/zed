mod authoring;
mod routine;
mod toolkit;

pub use authoring::*;
pub use routine::*;
pub use toolkit::*;

use anyhow::{Context as _, Result};
use fs::Fs;
use futures::StreamExt as _;
use i18n::t;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where agents that ship with a project live, relative to a worktree root.
pub const PROJECT_AGENTS_DIR: &str = ".asylum/agents";
/// Claude Code keeps its subagents here; they are read as imported agents and never written.
pub const CLAUDE_AGENTS_DIR: &str = ".claude/agents";
pub const AGENT_FILE_EXTENSION: &str = "md";
pub const MAX_AGENT_FILE_SIZE: u64 = 100 * 1024;

/// Agents that belong to the user rather than a repository. They live in the data directory so
/// each app profile (Work, Personal) keeps its own set.
pub fn personal_agents_dir() -> PathBuf {
    paths::data_dir().join("agents")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskAgentSource {
    Project { worktree_root_name: Arc<str> },
    Personal,
    Imported { worktree_root_name: Arc<str> },
}

impl TaskAgentSource {
    pub fn is_editable(&self) -> bool {
        !matches!(self, Self::Imported { .. })
    }

    fn precedence(&self) -> u8 {
        match self {
            Self::Project { .. } => 2,
            Self::Personal => 1,
            Self::Imported { .. } => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionMode {
    #[serde(alias = "livre")]
    Allow,
    #[serde(alias = "pede", alias = "ask")]
    Confirm,
    #[serde(alias = "nunca")]
    Deny,
}

/// Per-tool rules an agent adds on top of the user's tool permissions. Patterns are regexes
/// matched against the tool's inputs, the same way `agent.tool_permissions` works.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPermissionRules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirm: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum PermissionEntry {
    Mode(PermissionMode),
    Rules(ToolPermissionRules),
}

impl From<PermissionEntry> for ToolPermissionRules {
    fn from(entry: PermissionEntry) -> Self {
        match entry {
            PermissionEntry::Mode(mode) => ToolPermissionRules {
                default: Some(mode),
                ..Default::default()
            },
            PermissionEntry::Rules(rules) => rules,
        }
    }
}

impl From<ToolPermissionRules> for PermissionEntry {
    fn from(rules: ToolPermissionRules) -> Self {
        if rules.allow.is_empty() && rules.confirm.is_empty() && rules.deny.is_empty() {
            if let Some(mode) = rules.default {
                return PermissionEntry::Mode(mode);
            }
        }
        PermissionEntry::Rules(rules)
    }
}

/// Claude Code writes `tools: Read, Grep`; our own files use a map of tool name to on/off.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ToolsEntry {
    Map(BTreeMap<String, bool>),
    List(Vec<String>),
    Text(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ToolkitsEntry {
    List(Vec<String>),
    Text(String),
}

fn split_names(text: &str) -> Vec<String> {
    text.split([',', ' '])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

#[derive(Debug, Default, Deserialize)]
struct Frontmatter {
    name: Option<String>,
    command: Option<String>,
    #[serde(default)]
    description: String,
    profile: Option<String>,
    model: Option<String>,
    subagent_model: Option<String>,
    subagent_effort: Option<String>,
    toolkits: Option<ToolkitsEntry>,
    tools: Option<ToolsEntry>,
    #[serde(default)]
    permissions: BTreeMap<String, PermissionEntry>,
    takes: Option<ToolkitsEntry>,
    gives: Option<ToolkitsEntry>,
    context_servers: Option<ToolkitsEntry>,
    enabled: Option<bool>,
    #[serde(default)]
    triggers: TriggersEntry,
    #[serde(default)]
    limits: RoutineLimits,
}

#[derive(Debug, Default, Deserialize)]
struct TriggersEntry {
    composer: Option<bool>,
    #[serde(default)]
    repo_dock: bool,
    shortcut: Option<String>,
    #[serde(default)]
    schedule: Vec<RoutineSchedule>,
    #[serde(default)]
    events: Vec<RoutineEvent>,
    agents: Option<ToolkitsEntry>,
}

#[derive(Serialize)]
struct TriggersOut<'a> {
    #[serde(skip_serializing_if = "is_true")]
    composer: bool,
    #[serde(skip_serializing_if = "is_false")]
    repo_dock: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    shortcut: Option<&'a str>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    schedule: &'a [RoutineSchedule],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    events: &'a [RoutineEvent],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    agents: &'a [String],
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_true(value: &bool) -> bool {
    *value
}

#[derive(Serialize)]
struct FrontmatterOut<'a> {
    name: &'a str,
    command: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent_model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    toolkits: &'a Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    tools: &'a BTreeMap<String, bool>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    permissions: BTreeMap<&'a str, PermissionEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    takes: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    gives: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    context_servers: &'a Vec<String>,
    #[serde(skip_serializing_if = "is_true")]
    enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    triggers: Option<TriggersOut<'a>>,
    #[serde(skip_serializing_if = "is_default_limits")]
    limits: &'a RoutineLimits,
}

fn is_default_limits(limits: &&RoutineLimits) -> bool {
    **limits == RoutineLimits::default()
}

/// A `provider/model` pair, e.g. `anthropic/claude-opus-5-5`. Claude Code's aliases (`opus`,
/// `sonnet`, `inherit`) carry no provider and are ignored, so the thread keeps its model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReference {
    pub provider: String,
    pub model: String,
}

impl ModelReference {
    pub fn parse(text: &str) -> Option<Self> {
        let (provider, model) = text.trim().split_once('/')?;
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        Some(Self {
            provider: provider.to_string(),
            model: model.to_string(),
        })
    }
}

impl std::fmt::Display for ModelReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

/// Where an agent can be called from besides a flow step and the Agentes tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAgentTriggers {
    /// Offered in the composer's `/` menu. Off still lets the other triggers start it.
    pub composer: bool,
    /// A button on the Repo dock's pull requests that hands the PR to the agent.
    pub repo_dock: bool,
    /// A keystroke in the keymap's syntax, e.g. `alt-cmd-r`, that starts the agent.
    pub shortcut: Option<String>,
    /// Times the agent runs on its own.
    #[serde(default)]
    pub schedule: Vec<RoutineSchedule>,
    /// Repository events that start the agent on its own.
    #[serde(default)]
    pub events: Vec<RoutineEvent>,
    /// Commands of the agents allowed to ask this one a question with `ask_agent`.
    #[serde(default)]
    pub agents: Vec<String>,
}

impl TaskAgentTriggers {
    /// Whether the agent ever runs without you starting it.
    pub fn is_routine(&self) -> bool {
        !self.schedule.is_empty() || !self.events.is_empty()
    }
}

impl Default for TaskAgentTriggers {
    fn default() -> Self {
        Self {
            composer: true,
            repo_dock: false,
            shortcut: None,
            schedule: Vec::new(),
            events: Vec::new(),
            agents: Vec::new(),
        }
    }
}

pub const AUTO_SUBAGENT_MODEL: &str = "auto";

const AUTO_SUBAGENT_EFFORT: &str = "auto";

fn subagent_effort_frontmatter_value(
    effort: settings::SubagentThinkingEffort,
) -> Option<&'static str> {
    match effort {
        settings::SubagentThinkingEffort::Auto => Some(AUTO_SUBAGENT_EFFORT),
        effort => effort.value(),
    }
}

/// The `permissions` key whose rules apply to every tool without an entry of its own,
/// MCP tools included.
pub const ALL_TOOLS_PERMISSION_KEY: &str = "*";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAgent {
    /// The file stem; stable across renames of `name`.
    pub id: String,
    pub name: String,
    /// Typed after `/` in the composer.
    pub command: String,
    pub description: String,
    /// The agent profile whose tools are the starting point.
    pub profile: Option<String>,
    pub model: Option<String>,
    /// The model of the subagents this agent spawns, over the `subagent_model` setting.
    pub subagent_model: Option<String>,
    /// The thinking effort of the subagents this agent spawns, over the
    /// `subagent_thinking_effort` setting.
    #[serde(default)]
    pub subagent_effort: Option<settings::SubagentThinkingEffort>,
    /// Toolkit ids whose tools are all turned on.
    pub toolkits: Vec<String>,
    /// Per-tool overrides on top of the profile and the toolkits.
    pub tools: BTreeMap<String, bool>,
    /// Keyed by tool name or toolkit id.
    pub permissions: BTreeMap<String, ToolPermissionRules>,
    /// What the agent needs from earlier steps of a flow, e.g. `spec.md`.
    pub takes: Vec<String>,
    /// What the agent hands to later steps of a flow, e.g. `PR`.
    pub gives: Vec<String>,
    /// MCP servers whose tools are all turned on, by server id, over the profile's.
    #[serde(default)]
    pub context_servers: Vec<String>,
    /// Off keeps the file but hides the agent from the composer and the esteiras.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub triggers: TaskAgentTriggers,
    /// What runs without you may do.
    #[serde(default)]
    pub limits: RoutineLimits,
    pub instructions: String,
    pub source: TaskAgentSource,
    pub file_path: PathBuf,
}

fn default_enabled() -> bool {
    true
}

impl TaskAgent {
    pub fn model_reference(&self) -> Option<ModelReference> {
        self.model.as_deref().and_then(ModelReference::parse)
    }

    pub fn subagent_model_is_auto(&self) -> bool {
        self.subagent_model.as_deref() == Some(AUTO_SUBAGENT_MODEL)
    }

    pub fn subagent_model_reference(&self) -> Option<ModelReference> {
        self.subagent_model
            .as_deref()
            .and_then(ModelReference::parse)
    }

    /// Whether the agent turns a tool on or off, given which toolkit the tool belongs to.
    /// `None` leaves the decision to the profile.
    /// Whether `ask_agent` may put a question to this agent. `asker` is the asking agent's
    /// command; a thread without a task agent is you, who may ask any agent that takes
    /// questions.
    pub fn accepts_questions_from(&self, asker: Option<&str>) -> bool {
        self.enabled
            && !self.triggers.agents.is_empty()
            && asker.is_none_or(|asker| {
                asker != self.command && self.triggers.agents.iter().any(|agent| agent == asker)
            })
    }

    pub fn tool_override(&self, tool_name: &str, toolkit_id: Option<&str>) -> Option<bool> {
        if let Some(enabled) = self.tools.get(tool_name) {
            return Some(*enabled);
        }
        if toolkit_id.is_some_and(|toolkit_id| self.toolkits.iter().any(|id| id == toolkit_id)) {
            return Some(true);
        }
        None
    }

    /// The agent's rules for a tool: the tool's own entry wins over its toolkit's, and both
    /// win over the [`ALL_TOOLS_PERMISSION_KEY`] entry.
    pub fn permission_rules(
        &self,
        tool_name: &str,
        toolkit_id: Option<&str>,
    ) -> Option<&ToolPermissionRules> {
        self.permissions
            .get(tool_name)
            .or_else(|| toolkit_id.and_then(|toolkit_id| self.permissions.get(toolkit_id)))
            .or_else(|| self.permissions.get(ALL_TOOLS_PERMISSION_KEY))
    }

    pub fn to_markdown(&self) -> Result<String> {
        let frontmatter = FrontmatterOut {
            name: &self.name,
            command: &self.command,
            description: &self.description,
            profile: self.profile.as_deref(),
            model: self.model.as_deref(),
            subagent_model: self.subagent_model.as_deref(),
            subagent_effort: self
                .subagent_effort
                .and_then(subagent_effort_frontmatter_value),
            toolkits: &self.toolkits,
            tools: &self.tools,
            permissions: self
                .permissions
                .iter()
                .map(|(name, rules)| (name.as_str(), PermissionEntry::from(rules.clone())))
                .collect(),
            takes: &self.takes,
            context_servers: &self.context_servers,
            gives: &self.gives,
            enabled: self.enabled,
            triggers: (self.triggers != TaskAgentTriggers::default()).then(|| TriggersOut {
                composer: self.triggers.composer,
                repo_dock: self.triggers.repo_dock,
                shortcut: self.triggers.shortcut.as_deref(),
                schedule: &self.triggers.schedule,
                events: &self.triggers.events,
                agents: &self.triggers.agents,
            }),
            limits: &self.limits,
        };
        let yaml = serde_yaml_ng::to_string(&frontmatter)?;
        let instructions = self.instructions.trim();
        Ok(format!("---\n{yaml}---\n\n{instructions}\n"))
    }
}

/// Lowercase ASCII letters, digits and dashes, so the command survives the slash parser (which
/// treats `.` and `:` as scope separators).
pub fn command_slug(text: &str) -> String {
    let mut slug = String::new();
    for character in text.trim().trim_start_matches('/').chars() {
        let character = match character {
            'á' | 'à' | 'ã' | 'â' | 'Á' | 'À' | 'Ã' | 'Â' => 'a',
            'é' | 'ê' | 'É' | 'Ê' => 'e',
            'í' | 'Í' => 'i',
            'ó' | 'õ' | 'ô' | 'Ó' | 'Õ' | 'Ô' => 'o',
            'ú' | 'Ú' => 'u',
            'ç' | 'Ç' => 'c',
            other => other,
        };
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_string()
}

pub fn parse_task_agent(path: &Path, content: &str, source: TaskAgentSource) -> Result<TaskAgent> {
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .with_context(|| t!("task_agents.parse.no_name").to_string())?
        .to_string();
    let (frontmatter, body) = split_frontmatter(content)?;
    let frontmatter: Frontmatter = match frontmatter {
        Some(yaml) if !yaml.trim().is_empty() => serde_yaml_ng::from_str(yaml)
            .with_context(|| t!("task_agents.parse.invalid_yaml").to_string())?,
        _ => Frontmatter::default(),
    };

    let name = frontmatter
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| id.clone());
    let command = command_slug(frontmatter.command.as_deref().unwrap_or(&name));
    anyhow::ensure!(
        !command.is_empty(),
        t!("task_agents.parse.no_command", name = name).to_string()
    );

    let imported = matches!(source, TaskAgentSource::Imported { .. });
    let tools = match frontmatter.tools {
        // Claude Code tool names (Read, Bash, …) don't exist here; an imported agent keeps
        // the tools of its profile.
        _ if imported => BTreeMap::new(),
        Some(ToolsEntry::Map(map)) => map,
        Some(ToolsEntry::List(names)) => names.into_iter().map(|name| (name, true)).collect(),
        Some(ToolsEntry::Text(text)) => split_names(&text)
            .into_iter()
            .map(|name| (name, true))
            .collect(),
        None => BTreeMap::new(),
    };
    let names = |entry: Option<ToolkitsEntry>| match entry {
        Some(ToolkitsEntry::List(names)) => names,
        Some(ToolkitsEntry::Text(text)) => split_names(&text),
        None => Vec::new(),
    };
    let toolkits = names(frontmatter.toolkits);
    let takes = names(frontmatter.takes);
    let gives = names(frontmatter.gives);
    let context_servers = names(frontmatter.context_servers);
    let model = frontmatter
        .model
        .filter(|model| ModelReference::parse(model).is_some());
    let subagent_model = frontmatter
        .subagent_model
        .map(|model| model.trim().to_string())
        .filter(|model| model == AUTO_SUBAGENT_MODEL || ModelReference::parse(model).is_some());
    let subagent_effort = frontmatter
        .subagent_effort
        .as_deref()
        .map(str::trim)
        .and_then(|effort| {
            if effort == AUTO_SUBAGENT_EFFORT {
                Some(settings::SubagentThinkingEffort::Auto)
            } else {
                settings::SubagentThinkingEffort::from_value(effort)
            }
        });

    Ok(TaskAgent {
        id,
        name,
        command,
        description: frontmatter.description.trim().to_string(),
        profile: frontmatter.profile.filter(|profile| !profile.is_empty()),
        model,
        subagent_model,
        subagent_effort,
        toolkits,
        tools,
        permissions: frontmatter
            .permissions
            .into_iter()
            .map(|(name, entry)| (name, entry.into()))
            .collect(),
        takes,
        gives,
        context_servers,
        enabled: frontmatter.enabled.unwrap_or(true),
        triggers: TaskAgentTriggers {
            composer: frontmatter.triggers.composer.unwrap_or(true),
            repo_dock: frontmatter.triggers.repo_dock,
            shortcut: frontmatter
                .triggers
                .shortcut
                .map(|shortcut| shortcut.trim().to_string())
                .filter(|shortcut| !shortcut.is_empty()),
            schedule: frontmatter.triggers.schedule,
            events: frontmatter.triggers.events,
            agents: names(frontmatter.triggers.agents)
                .iter()
                .map(|command| command_slug(command))
                .filter(|command| !command.is_empty())
                .collect(),
        },
        limits: frontmatter.limits,
        instructions: body.trim().to_string(),
        source,
        file_path: path.to_path_buf(),
    })
}

/// Returns the YAML between the leading `---` lines and the rest of the file. A file without
/// frontmatter is all instructions.
pub fn split_frontmatter(content: &str) -> Result<(Option<&str>, &str)> {
    let content = content.trim_start_matches('\u{feff}');
    let Some(rest) = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))
    else {
        return Ok((None, content));
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Ok((Some(&rest[..offset]), &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    anyhow::bail!(t!("task_agents.parse.unclosed_frontmatter").to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAgentLoadError {
    pub path: PathBuf,
    pub message: String,
}

/// Reads every `*.md` directly inside `directory`. A missing directory yields nothing.
pub async fn load_task_agents_from_directory(
    fs: &Arc<dyn Fs>,
    directory: &Path,
    source: TaskAgentSource,
) -> Vec<Result<TaskAgent, TaskAgentLoadError>> {
    let Ok(mut entries) = fs.read_dir(directory).await else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    while let Some(entry) = entries.next().await {
        let Ok(path) = entry else {
            continue;
        };
        if path.extension().and_then(|extension| extension.to_str()) == Some(AGENT_FILE_EXTENSION) {
            paths.push(path);
        }
    }
    paths.sort();

    let mut results = Vec::new();
    for path in paths {
        let load_error = |message: String| TaskAgentLoadError {
            path: path.clone(),
            message,
        };
        match fs.metadata(&path).await {
            Ok(Some(metadata)) if metadata.is_dir => continue,
            Ok(Some(metadata)) if metadata.len > MAX_AGENT_FILE_SIZE => {
                results.push(Err(load_error(
                    t!(
                        "task_agents.load.too_large",
                        size = MAX_AGENT_FILE_SIZE / 1024
                    )
                    .to_string(),
                )));
                continue;
            }
            Ok(_) => {}
            Err(error) => {
                results.push(Err(load_error(error.to_string())));
                continue;
            }
        }
        let result = match fs.load(&path).await {
            Ok(content) => parse_task_agent(&path, &content, source.clone())
                .map_err(|error| load_error(format!("{error:#}"))),
            Err(error) => Err(load_error(error.to_string())),
        };
        results.push(result);
    }
    results
}

/// Loads the agents of a set of worktree roots plus the personal ones. When two agents claim the
/// same command, a project agent wins over a personal one, which wins over an imported one.
pub async fn load_task_agents(
    fs: Arc<dyn Fs>,
    worktree_roots: Vec<(Arc<str>, PathBuf)>,
) -> (Vec<TaskAgent>, Vec<TaskAgentLoadError>) {
    let mut results = Vec::new();
    for (root_name, root) in &worktree_roots {
        results.extend(
            load_task_agents_from_directory(
                &fs,
                &root.join(PROJECT_AGENTS_DIR),
                TaskAgentSource::Project {
                    worktree_root_name: root_name.clone(),
                },
            )
            .await,
        );
        results.extend(
            load_task_agents_from_directory(
                &fs,
                &root.join(CLAUDE_AGENTS_DIR),
                TaskAgentSource::Imported {
                    worktree_root_name: root_name.clone(),
                },
            )
            .await,
        );
    }
    results.extend(
        load_task_agents_from_directory(&fs, &personal_agents_dir(), TaskAgentSource::Personal)
            .await,
    );

    let mut agents: Vec<TaskAgent> = Vec::new();
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(agent) => {
                if let Some(existing) = agents
                    .iter_mut()
                    .find(|existing| existing.command == agent.command)
                {
                    if agent.source.precedence() > existing.source.precedence() {
                        *existing = agent;
                    }
                } else {
                    agents.push(agent);
                }
            }
            Err(error) => errors.push(error),
        }
    }
    (agents, errors)
}

/// Bumped whenever an agent file is created, saved or deleted from the app, so views that list
/// agents (the Agentes tab, the threads sidebar) reload without watching the folders.
#[derive(Default)]
pub struct TaskAgentsRevision(pub usize);

impl gpui::Global for TaskAgentsRevision {}

pub fn notify_task_agents_changed(cx: &mut gpui::App) {
    cx.default_global::<TaskAgentsRevision>().0 += 1;
}

/// The enabled agents of the active workspace, published by whoever loads them (the sidebar),
/// so the Repo dock can offer its buttons and the keymap can bind their shortcuts.
#[derive(Default)]
pub struct ActiveTaskAgents {
    pub agents: Vec<TaskAgent>,
    /// Rebinds the keymap; set by the app, which owns the keymap files.
    pub reload_keymap: Option<std::rc::Rc<dyn Fn(&mut gpui::App)>>,
}

impl gpui::Global for ActiveTaskAgents {}

impl ActiveTaskAgents {
    /// The active agents `asker` may put a question to with `ask_agent`.
    pub fn askable_by(asker: Option<&str>, cx: &gpui::App) -> Vec<TaskAgent> {
        cx.try_global::<Self>()
            .map(|active| {
                active
                    .agents
                    .iter()
                    .filter(|agent| agent.accepts_questions_from(asker))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `(keystroke, command)` of every enabled agent that has a shortcut.
    pub fn shortcuts(cx: &gpui::App) -> Vec<(String, String)> {
        cx.try_global::<Self>()
            .map(|active| {
                active
                    .agents
                    .iter()
                    .filter(|agent| agent.enabled)
                    .filter_map(|agent| {
                        agent
                            .triggers
                            .shortcut
                            .clone()
                            .map(|shortcut| (shortcut, agent.command.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

pub fn set_active_task_agents(agents: Vec<TaskAgent>, cx: &mut gpui::App) {
    let shortcuts_before = ActiveTaskAgents::shortcuts(cx);
    let active = cx.default_global::<ActiveTaskAgents>();
    if active.agents == agents {
        return;
    }
    active.agents = agents;
    let reload = active.reload_keymap.clone();
    if ActiveTaskAgents::shortcuts(cx) != shortcuts_before
        && let Some(reload) = reload
    {
        reload(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project_source() -> TaskAgentSource {
        TaskAgentSource::Project {
            worktree_root_name: "app".into(),
        }
    }

    #[test]
    fn test_parse_full_agent() {
        let content = "---\nname: Revisor de PR\ncommand: /revisar\ndescription: Revisa o PR\nprofile: ask\nmodel: anthropic/claude-opus-5-5\nsubagent_model: anthropic/claude-haiku-5-5\ntoolkits: [repo, clickup]\ntools:\n  edit_file: false\npermissions:\n  repo_pr_comment: confirm\n  terminal:\n    default: confirm\n    allow: ['^npm test']\n    deny: ['rm -rf']\n---\n\nVocê revisa o PR.\n";
        let agent = parse_task_agent(
            Path::new("/app/.asylum/agents/revisar-pr.md"),
            content,
            project_source(),
        )
        .expect("agent should parse");
        assert_eq!(agent.id, "revisar-pr");
        assert_eq!(agent.name, "Revisor de PR");
        assert_eq!(agent.command, "revisar");
        assert_eq!(agent.profile.as_deref(), Some("ask"));
        assert_eq!(
            agent.subagent_model_reference(),
            Some(ModelReference {
                provider: "anthropic".into(),
                model: "claude-haiku-5-5".into()
            })
        );
        assert_eq!(
            agent.model_reference(),
            Some(ModelReference {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into()
            })
        );
        assert_eq!(
            agent.toolkits,
            vec!["repo".to_string(), "clickup".to_string()]
        );
        assert_eq!(agent.tool_override("edit_file", None), Some(false));
        assert_eq!(
            agent.tool_override("repo_pr_diff", Some("repo")),
            Some(true)
        );
        assert_eq!(agent.tool_override("read_file", None), None);
        assert_eq!(
            agent
                .permission_rules("repo_pr_comment", Some("repo"))
                .and_then(|rules| rules.default),
            Some(PermissionMode::Confirm)
        );
        let terminal = agent.permission_rules("terminal", None).expect("rules");
        assert_eq!(terminal.allow, vec!["^npm test".to_string()]);
        assert_eq!(terminal.deny, vec!["rm -rf".to_string()]);
        assert_eq!(agent.instructions, "Você revisa o PR.");
    }

    #[test]
    fn test_portuguese_permission_aliases() {
        let content = "---\nname: QA\npermissions:\n  devices: livre\n  api_send: pede\n  database_query: nunca\n---\nTeste o app.";
        let agent = parse_task_agent(Path::new("/x/qa.md"), content, project_source())
            .expect("agent should parse");
        let mode = |name: &str| {
            agent
                .permission_rules(name, None)
                .and_then(|rules| rules.default)
        };
        assert_eq!(mode("devices"), Some(PermissionMode::Allow));
        assert_eq!(mode("api_send"), Some(PermissionMode::Confirm));
        assert_eq!(mode("database_query"), Some(PermissionMode::Deny));
    }

    #[test]
    fn test_all_tools_permission_is_the_last_fallback() {
        let content = "---\nname: Livre\npermissions:\n  '*': allow\n  repo: confirm\n  delete_path: deny\n---\nTrabalhe.";
        let agent = parse_task_agent(Path::new("/x/livre.md"), content, project_source())
            .expect("agent should parse");
        let mode = |name: &str, toolkit: Option<&str>| {
            agent
                .permission_rules(name, toolkit)
                .and_then(|rules| rules.default)
        };
        assert_eq!(mode("terminal", None), Some(PermissionMode::Allow));
        assert_eq!(
            mode("mcp:github:create_issue", None),
            Some(PermissionMode::Allow)
        );
        assert_eq!(
            mode("repo_pr_comment", Some("repo")),
            Some(PermissionMode::Confirm)
        );
        assert_eq!(mode("delete_path", None), Some(PermissionMode::Deny));

        let reparsed = parse_task_agent(
            Path::new("/x/livre.md"),
            &agent.to_markdown().expect("serializes"),
            project_source(),
        )
        .expect("round trip should parse");
        assert_eq!(reparsed.permissions, agent.permissions);
    }

    #[test]
    fn test_subagent_effort_round_trips_and_ignores_unknown_levels() {
        let path = Path::new("/app/.asylum/agents/explorar.md");
        let agent = parse_task_agent(
            path,
            "---\nname: Explorar\nsubagent_effort: xhigh\n---\nExplora.",
            project_source(),
        )
        .expect("agent should parse");
        assert_eq!(
            agent.subagent_effort,
            Some(settings::SubagentThinkingEffort::XHigh)
        );
        let reparsed = parse_task_agent(
            path,
            &agent.to_markdown().expect("serializes"),
            project_source(),
        )
        .expect("round trip should parse");
        assert_eq!(reparsed.subagent_effort, agent.subagent_effort);

        let unknown = parse_task_agent(
            path,
            "---\nname: Explorar\nsubagent_effort: turbo\n---\nExplora.",
            project_source(),
        )
        .expect("an unknown level should not break the agent");
        assert_eq!(unknown.subagent_effort, None);
    }

    #[test]
    fn test_automatic_subagent_model_and_effort_round_trip() {
        let path = Path::new("/app/.asylum/agents/explorar.md");
        let agent = parse_task_agent(
            path,
            "---\nname: Explorar\nsubagent_model: auto\nsubagent_effort: auto\n---\nExplora.",
            project_source(),
        )
        .expect("agent should parse");
        assert!(agent.subagent_model_is_auto());
        assert_eq!(agent.subagent_model_reference(), None);
        assert_eq!(
            agent.subagent_effort,
            Some(settings::SubagentThinkingEffort::Auto)
        );
        let markdown = agent.to_markdown().expect("serializes");
        assert!(markdown.contains("subagent_model: auto"));
        assert!(markdown.contains("subagent_effort: auto"));
        let reparsed =
            parse_task_agent(path, &markdown, project_source()).expect("round trip should parse");
        assert!(reparsed.subagent_model_is_auto());
        assert_eq!(reparsed.subagent_effort, agent.subagent_effort);
    }

    #[test]
    fn test_turned_off_agent_round_trips() {
        let path = Path::new("/app/.asylum/agents/revisar.md");
        let agent = parse_task_agent(path, "---\nname: Revisor\n---\nRevisa.", project_source())
            .expect("agent should parse");
        assert!(agent.enabled);
        assert!(!agent.to_markdown().expect("serializes").contains("enabled"));

        let off = TaskAgent {
            enabled: false,
            ..agent
        };
        let reparsed = parse_task_agent(
            path,
            &off.to_markdown().expect("serializes"),
            project_source(),
        )
        .expect("round trip should parse");
        assert!(!reparsed.enabled);
    }

    #[test]
    fn test_triggers_round_trip() {
        let path = Path::new("/app/.asylum/agents/revisar.md");
        let agent = parse_task_agent(path, "---\nname: Revisor\n---\nRevisa.", project_source())
            .expect("agent should parse");
        assert_eq!(agent.triggers, TaskAgentTriggers::default());
        assert!(
            !agent
                .to_markdown()
                .expect("serializes")
                .contains("triggers")
        );

        let triggers = TaskAgentTriggers {
            composer: false,
            repo_dock: true,
            shortcut: Some("alt-cmd-r".into()),
            ..Default::default()
        };
        let changed = TaskAgent {
            triggers: triggers.clone(),
            ..agent
        };
        let reparsed = parse_task_agent(
            path,
            &changed.to_markdown().expect("serializes"),
            project_source(),
        )
        .expect("round trip should parse");
        assert_eq!(reparsed.triggers, triggers);
    }

    #[test]
    fn test_routine_triggers_and_limits_round_trip() {
        let path = Path::new("/app/.asylum/agents/revisar.md");
        let content = "---\nname: Revisor de PR\ncommand: revisar\ntriggers:\n  schedule:\n    - cron: \"0 9,14 * * 1-5\"\n      prompt: Revise os PRs que pedem minha revisão\n  events:\n    - on: pr_review_requested\n      repo: trix_frontend_app\n      base: main\n      debounce: 10m\n  agents: [Triagem, ci]\nlimits:\n  where: worktree\n  repo: trx_backend_core\n  runs_per_day: 6\n  tokens_per_day: 300k\n  quiet: \"19:00-08:00, sat, sun\"\n  missed: skip\n  ask_turns: 2\n---\nRevisa.";
        let agent = parse_task_agent(path, content, project_source()).expect("agent should parse");
        assert!(agent.triggers.composer);
        assert!(agent.triggers.is_routine());
        assert_eq!(agent.triggers.schedule.len(), 1);
        assert_eq!(agent.triggers.schedule[0].cron, "0 9,14 * * 1-5");
        assert_eq!(
            agent.triggers.events[0].debounce_duration().expect("valid"),
            Some(chrono::Duration::minutes(10))
        );
        assert_eq!(agent.triggers.agents, vec!["triagem", "ci"]);
        assert_eq!(agent.limits.repo.as_deref(), Some("trx_backend_core"));
        assert_eq!(agent.limits.tokens_per_day, Some(300_000));
        assert_eq!(agent.limits.missed, MissedRuns::Skip);
        assert_eq!(agent.limits.ask_turns(), 2);
        assert!(agent.limits.quiet_hours().expect("valid").is_some());

        let markdown = agent.to_markdown().expect("serializes");
        let reparsed =
            parse_task_agent(path, &markdown, project_source()).expect("round trip should parse");
        assert_eq!(reparsed.triggers, agent.triggers);
        assert_eq!(reparsed.limits, agent.limits);

        let plain = parse_task_agent(path, "---\nname: Revisor\n---\nRevisa.", project_source())
            .expect("agent should parse");
        assert!(!plain.triggers.is_routine());
        assert!(!plain.to_markdown().expect("serializes").contains("limits"));
    }

    #[test]
    fn test_claude_code_agent_is_imported_without_tools() {
        let content = "---\nname: code-reviewer\ndescription: Reviews code\ntools: Read, Grep, Bash\nmodel: sonnet\n---\nYou review code.";
        let agent = parse_task_agent(
            Path::new("/app/.claude/agents/code-reviewer.md"),
            content,
            TaskAgentSource::Imported {
                worktree_root_name: "app".into(),
            },
        )
        .expect("agent should parse");
        assert_eq!(agent.command, "code-reviewer");
        assert!(agent.tools.is_empty());
        assert_eq!(agent.model, None);
        assert!(!agent.source.is_editable());
    }

    #[test]
    fn test_file_without_frontmatter_uses_file_name() {
        let agent = parse_task_agent(
            Path::new("/x/Escrever Testes.md"),
            "Escreva testes.",
            TaskAgentSource::Personal,
        )
        .expect("agent should parse");
        assert_eq!(agent.name, "Escrever Testes");
        assert_eq!(agent.command, "escrever-testes");
        assert_eq!(agent.instructions, "Escreva testes.");
    }

    #[test]
    fn test_unclosed_frontmatter_is_an_error() {
        assert!(
            parse_task_agent(Path::new("/x/a.md"), "---\nname: a\n", project_source()).is_err()
        );
    }

    #[test]
    fn test_command_slug() {
        assert_eq!(command_slug("/Virar US"), "virar-us");
        assert_eq!(command_slug("Descrição do PR"), "descricao-do-pr");
        assert_eq!(command_slug("qa.app:x"), "qa-app-x");
    }

    #[test]
    fn test_markdown_round_trip() {
        let content = "---\nname: QA do app\ncommand: qa\nprofile: write\ntoolkits: [devices]\npermissions:\n  devices: allow\n  terminal:\n    allow: ['^npx expo ']\ntakes: [PR, spec.md]\ngives: relatório\n---\nSuba o app.";
        let agent = parse_task_agent(Path::new("/x/qa.md"), content, project_source())
            .expect("agent should parse");
        assert_eq!(agent.takes, ["PR", "spec.md"]);
        assert_eq!(agent.gives, ["relatório"]);
        let written = agent.to_markdown().expect("agent should serialize");
        let reparsed = parse_task_agent(Path::new("/x/qa.md"), &written, project_source())
            .expect("written agent should parse");
        assert_eq!(agent, reparsed);
    }

    #[gpui::test]
    async fn test_load_prefers_project_agents(cx: &mut gpui::TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/app",
            serde_json::json!({
                ".asylum": { "agents": {
                    "revisar.md": "---\nname: Revisor\ncommand: revisar\n---\nProjeto.",
                    "notes.txt": "ignored",
                    "broken.md": "---\nname: [\n---\n",
                }},
                ".claude": { "agents": {
                    "revisar.md": "---\nname: revisar\n---\nImportado.",
                    "explain.md": "---\nname: explain\n---\nExplique.",
                }},
            }),
        )
        .await;
        let fs: Arc<dyn Fs> = fs;
        let (agents, errors) =
            load_task_agents(fs, vec![("app".into(), PathBuf::from("/app"))]).await;
        let commands = agents
            .iter()
            .map(|agent| (agent.command.as_str(), agent.instructions.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            commands,
            vec![("revisar", "Projeto."), ("explain", "Explique.")]
        );
        assert_eq!(errors.len(), 1);
        assert!(errors[0].path.ends_with("broken.md"));
    }
}
