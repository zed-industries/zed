use anyhow::Context as _;
use collections::HashMap;
use context_server::ContextServerCommand;
use dap::adapters::DebugAdapterName;
use fs::{Fs, PathEventKind};
use futures::StreamExt as _;
use git::repository::DEFAULT_WORKTREE_DIRECTORY;
use gpui::{AsyncApp, BorrowAppContext, Context, Entity, EventEmitter, Subscription, Task};
use lsp::{DEFAULT_LSP_REQUEST_TIMEOUT_SECS, LanguageServerName};
use paths::{
    EDITORCONFIG_NAME, debug_task_file_name, local_debug_file_relative_path,
    local_settings_file_relative_path, local_tasks_file_relative_path,
    local_vscode_launch_file_relative_path, local_vscode_tasks_file_relative_path, task_file_name,
};
use rpc::{
    AnyProtoClient, TypedEnvelope,
    proto::{self, REMOTE_SERVER_PROJECT_ID},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
pub use settings::BinarySettings;
pub use settings::DirenvSettings;
pub use settings::LspSettings;
use settings::{
    DapSettingsContent, EditorconfigEvent, InvalidSettingsError, LocalSettingsKind,
    LocalSettingsPath, RegisterSetting, SemanticTokenRules, Settings, SettingsLocation,
    SettingsStore, parse_json_with_comments, watch_config_file,
};
use std::{cell::OnceCell, collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};
use task::{DebugTaskFile, TaskTemplates, VsCodeDebugTaskFile, VsCodeTaskFile};
use util::{ResultExt, rel_path::RelPath, serde::default_true};
use worktree::{PathChange, UpdatedEntriesSet, Worktree, WorktreeId};

use crate::{
    task_store::{TaskSettingsLocation, TaskStore},
    trusted_worktrees::{PathTrust, TrustedWorktrees, TrustedWorktreesEvent},
    worktree_store::{WorktreeStore, WorktreeStoreEvent},
};

#[derive(Debug, Clone, RegisterSetting)]
pub struct ProjectSettings {
    /// Configuration for language servers.
    ///
    /// The following settings can be overridden for specific language servers:
    /// - initialization_options
    ///
    /// To override settings for a language, add an entry for that language server's
    /// name to the lsp value.
    /// Default: null
    // todo(settings-follow-up)
    // We should change to use a non content type (settings::LspSettings is a content type)
    // Note: Will either require merging with defaults, which also requires deciding where the defaults come from,
    //       or case by case deciding which fields are optional and which are actually required.
    pub lsp: HashMap<LanguageServerName, settings::LspSettings>,

    /// Common language server settings.
    pub global_lsp_settings: GlobalLspSettings,

    /// Configuration for Debugger-related features
    pub dap: HashMap<DebugAdapterName, DapSettings>,

    /// Settings for context servers used for AI-related features.
    pub context_servers: HashMap<Arc<str>, ContextServerSettings>,

    /// Default timeout for context server requests in seconds.
    pub context_server_timeout: u64,

    /// Configuration for Diagnostics-related features.
    pub diagnostics: DiagnosticsSettings,

    /// Configuration for Git-related features
    pub git: GitSettings,

    /// Configuration for Node-related features
    pub node: NodeBinarySettings,

    /// Configuration for how direnv configuration should be loaded
    pub load_direnv: DirenvSettings,

    /// Configuration for session-related features
    pub session: SessionSettings,
}

#[derive(Copy, Clone, Debug)]
pub struct SessionSettings {
    /// Whether or not to restore unsaved buffers on restart.
    ///
    /// If this is true, user won't be prompted whether to save/discard
    /// dirty files when closing the application.
    ///
    /// Default: true
    pub restore_unsaved_buffers: bool,
    /// Whether or not to skip worktree trust checks.
    /// When trusted, project settings are synchronized automatically,
    /// language and MCP servers are downloaded and started automatically.
    ///
    /// Default: false
    pub trust_all_worktrees: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NodeBinarySettings {
    /// The path to the Node binary.
    pub path: Option<String>,
    /// The path to the npm binary Zed should use (defaults to `.path/../npm`).
    pub npm_path: Option<String>,
    /// If enabled, Zed will download its own copy of Node.
    pub ignore_system_version: bool,
}

impl From<settings::NodeBinarySettings> for NodeBinarySettings {
    fn from(settings: settings::NodeBinarySettings) -> Self {
        Self {
            path: settings.path,
            npm_path: settings.npm_path,
            ignore_system_version: settings.ignore_system_version.unwrap_or(false),
        }
    }
}

/// Common language server settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct GlobalLspSettings {
    /// Whether to show the LSP servers button in the status bar.
    ///
    /// Default: `true`
    pub button: bool,
    /// The maximum amount of time to wait for responses from language servers, in seconds.
    /// A value of `0` will result in no timeout being applied (causing all LSP responses to wait
    /// indefinitely until completed).
    /// This should not be used outside of serialization/de-serialization in favor of get_request_timeout.
    ///
    /// Default: `120`
    pub request_timeout: u64,
    /// The maximum line length a buffer may contain before language server features are disabled for the entire buffer.
    ///
    /// Default: `20000`
    pub max_buffer_line_length: u32,
    pub notifications: LspNotificationSettings,

    /// Rules for highlighting semantic tokens.
    pub semantic_token_rules: SemanticTokenRules,
}

impl Default for GlobalLspSettings {
    fn default() -> Self {
        Self {
            button: true,
            request_timeout: DEFAULT_LSP_REQUEST_TIMEOUT_SECS,
            max_buffer_line_length: 20_000,
            notifications: LspNotificationSettings::default(),
            semantic_token_rules: SemanticTokenRules::default(),
        }
    }
}

impl GlobalLspSettings {
    /// Returns the timeout duration for LSP-related interactions, or Duration::ZERO if no timeout should be applied.
    /// Zero durations are treated as no timeout by language servers, so code using this in an async context can
    /// simply call unwrap_or_default.
    pub const fn get_request_timeout(&self) -> Duration {
        Duration::from_secs(self.request_timeout)
    }
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, Debug)]
#[serde(tag = "source", rename_all = "snake_case")]
pub struct LspNotificationSettings {
    /// Timeout in milliseconds for automatically dismissing language server notifications.
    /// Set to 0 to disable auto-dismiss.
    ///
    /// Default: 5000
    pub dismiss_timeout_ms: Option<u64>,
}

impl Default for LspNotificationSettings {
    fn default() -> Self {
        Self {
            dismiss_timeout_ms: Some(5000),
        }
    }
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, Debug)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ContextServerSettings {
    Stdio {
        /// Whether the context server is enabled.
        #[serde(default = "default_true")]
        enabled: bool,
        /// If true, run this server on the remote server when using remote development.
        #[serde(default)]
        remote: bool,
        #[serde(flatten)]
        command: ContextServerCommand,
    },
    Http {
        /// Whether the context server is enabled.
        #[serde(default = "default_true")]
        enabled: bool,
        /// The URL of the remote context server.
        url: String,
        /// Optional authentication configuration for the remote server.
        #[serde(skip_serializing_if = "HashMap::is_empty", default)]
        headers: HashMap<String, String>,
        /// Timeout for tool calls in milliseconds.
        timeout: Option<u64>,
        /// Pre-registered OAuth client credentials for authorization servers that
        /// require out-of-band client registration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        oauth: Option<OAuthClientSettings>,
    },
    Extension {
        /// Whether the context server is enabled.
        #[serde(default = "default_true")]
        enabled: bool,
        /// If true, run this server on the remote server when using remote development.
        #[serde(default)]
        remote: bool,
        /// The settings for this context server specified by the extension.
        ///
        /// Consult the documentation for the context server to see what settings
        /// are supported.
        settings: serde_json::Value,
    },
}

impl From<settings::ContextServerSettingsContent> for ContextServerSettings {
    fn from(value: settings::ContextServerSettingsContent) -> Self {
        match value {
            settings::ContextServerSettingsContent::Stdio {
                enabled,
                remote,
                command,
            } => ContextServerSettings::Stdio {
                enabled,
                remote,
                command,
            },
            settings::ContextServerSettingsContent::Extension {
                enabled,
                remote,
                settings,
            } => ContextServerSettings::Extension {
                enabled,
                remote,
                settings,
            },
            settings::ContextServerSettingsContent::Http {
                enabled,
                url,
                headers,
                timeout,
                oauth,
            } => ContextServerSettings::Http {
                enabled,
                url,
                headers,
                timeout,
                oauth: oauth.map(|o| OAuthClientSettings {
                    client_id: o.client_id,
                    client_secret: o.client_secret,
                }),
            },
        }
    }
}
impl Into<settings::ContextServerSettingsContent> for ContextServerSettings {
    fn into(self) -> settings::ContextServerSettingsContent {
        match self {
            ContextServerSettings::Stdio {
                enabled,
                remote,
                command,
            } => settings::ContextServerSettingsContent::Stdio {
                enabled,
                remote,
                command,
            },
            ContextServerSettings::Extension {
                enabled,
                remote,
                settings,
            } => settings::ContextServerSettingsContent::Extension {
                enabled,
                remote,
                settings,
            },
            ContextServerSettings::Http {
                enabled,
                url,
                headers,
                timeout,
                oauth,
            } => settings::ContextServerSettingsContent::Http {
                enabled,
                url,
                headers,
                timeout,
                oauth: oauth.map(|o| settings::OAuthClientSettings {
                    client_id: o.client_id,
                    client_secret: o.client_secret,
                }),
            },
        }
    }
}

/// Pre-registered OAuth client credentials for MCP servers that don't support
/// Dynamic Client Registration.
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, Debug)]
pub struct OAuthClientSettings {
    /// The OAuth client ID obtained from out-of-band registration with the
    /// authorization server.
    pub client_id: String,
    /// The OAuth client secret, if this is a confidential client. For security,
    /// prefer providing this interactively; we will prompt and store it in
    /// the system keychain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

impl ContextServerSettings {
    pub fn default_extension() -> Self {
        Self::Extension {
            enabled: true,
            remote: false,
            settings: serde_json::json!({}),
        }
    }

    pub fn enabled(&self) -> bool {
        match self {
            ContextServerSettings::Stdio { enabled, .. } => *enabled,
            ContextServerSettings::Http { enabled, .. } => *enabled,
            ContextServerSettings::Extension { enabled, .. } => *enabled,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        match self {
            ContextServerSettings::Stdio { enabled: e, .. } => *e = enabled,
            ContextServerSettings::Http { enabled: e, .. } => *e = enabled,
            ContextServerSettings::Extension { enabled: e, .. } => *e = enabled,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum DiagnosticSeverity {
    // No diagnostics are shown.
    Off,
    Error,
    Warning,
    Info,
    Hint,
}

impl DiagnosticSeverity {
    pub fn into_lsp(self) -> Option<lsp::DiagnosticSeverity> {
        match self {
            DiagnosticSeverity::Off => None,
            DiagnosticSeverity::Error => Some(lsp::DiagnosticSeverity::ERROR),
            DiagnosticSeverity::Warning => Some(lsp::DiagnosticSeverity::WARNING),
            DiagnosticSeverity::Info => Some(lsp::DiagnosticSeverity::INFORMATION),
            DiagnosticSeverity::Hint => Some(lsp::DiagnosticSeverity::HINT),
        }
    }
}

impl From<settings::DiagnosticSeverityContent> for DiagnosticSeverity {
    fn from(severity: settings::DiagnosticSeverityContent) -> Self {
        match severity {
            settings::DiagnosticSeverityContent::Off => DiagnosticSeverity::Off,
            settings::DiagnosticSeverityContent::Error => DiagnosticSeverity::Error,
            settings::DiagnosticSeverityContent::Warning => DiagnosticSeverity::Warning,
            settings::DiagnosticSeverityContent::Info => DiagnosticSeverity::Info,
            settings::DiagnosticSeverityContent::Hint => DiagnosticSeverity::Hint,
            settings::DiagnosticSeverityContent::All => DiagnosticSeverity::Hint,
        }
    }
}

/// Determines the severity of the diagnostic that should be moved to.
#[derive(PartialEq, PartialOrd, Clone, Copy, Debug, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoToDiagnosticSeverity {
    /// Errors
    Error = 3,
    /// Warnings
    Warning = 2,
    /// Information
    Information = 1,
    /// Hints
    Hint = 0,
}

impl From<lsp::DiagnosticSeverity> for GoToDiagnosticSeverity {
    fn from(severity: lsp::DiagnosticSeverity) -> Self {
        match severity {
            lsp::DiagnosticSeverity::ERROR => Self::Error,
            lsp::DiagnosticSeverity::WARNING => Self::Warning,
            lsp::DiagnosticSeverity::INFORMATION => Self::Information,
            lsp::DiagnosticSeverity::HINT => Self::Hint,
            _ => Self::Error,
        }
    }
}

impl GoToDiagnosticSeverity {
    pub fn min() -> Self {
        Self::Hint
    }

    pub fn max() -> Self {
        Self::Error
    }
}

/// Allows filtering diagnostics that should be moved to.
#[derive(PartialEq, Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum GoToDiagnosticSeverityFilter {
    /// Move to diagnostics of a specific severity.
    Only(GoToDiagnosticSeverity),

    /// Specify a range of severities to include.
    Range {
        /// Minimum severity to move to. Defaults no "error".
        #[serde(default = "GoToDiagnosticSeverity::min")]
        min: GoToDiagnosticSeverity,
        /// Maximum severity to move to. Defaults to "hint".
        #[serde(default = "GoToDiagnosticSeverity::max")]
        max: GoToDiagnosticSeverity,
    },
}

impl Default for GoToDiagnosticSeverityFilter {
    fn default() -> Self {
        Self::Range {
            min: GoToDiagnosticSeverity::min(),
            max: GoToDiagnosticSeverity::max(),
        }
    }
}

impl GoToDiagnosticSeverityFilter {
    pub fn matches(&self, severity: lsp::DiagnosticSeverity) -> bool {
        let severity: GoToDiagnosticSeverity = severity.into();
        match self {
            Self::Only(target) => *target == severity,
            Self::Range { min, max } => severity >= *min && severity <= *max,
        }
    }
}

#[derive(Clone, Debug)]
pub struct GitSettings {
    /// How absolute dates are shown across Git views.
    ///
    /// Default: locale
    pub date_format: GitDateFormat,
    /// Whether or not git integration is enabled.
    ///
    /// Default: true
    pub enabled: GitEnabledSettings,
    /// Whether or not to show the git gutter.
    ///
    /// Default: tracked_files
    pub git_gutter: settings::GitGutterSetting,
    /// Sets the debounce threshold (in milliseconds) after which changes are reflected in the git gutter.
    ///
    /// Default: 0
    pub gutter_debounce: u64,
    /// Whether or not to show git blame data inline in
    /// the currently focused line.
    ///
    /// Default: on
    pub inline_blame: InlineBlameSettings,
    /// Git blame settings.
    pub blame: BlameSettings,
    /// Which information to show in the branch picker.
    ///
    /// Default: on
    pub branch_picker: BranchPickerSettings,
    /// Stash picker configuration.
    pub stash_picker: StashPickerSettings,
    /// How hunks are displayed visually in the editor.
    ///
    /// Default: staged_hollow
    pub hunk_style: settings::GitHunkStyleSetting,
    /// Which base git features diff against.
    ///
    /// Default: head
    pub diff_base: settings::GitDiffBaseSetting,
    /// How file paths are displayed in the git gutter.
    ///
    /// Default: file_name_first
    pub path_style: GitPathStyle,
    /// Whether to show the stage and restore buttons on diff hunks.
    ///
    /// Default: true
    pub show_stage_restore_buttons: bool,
    /// Directory where git worktrees are created, relative to the repository
    /// working directory. When the resolved directory is outside the project
    /// root, the project's directory name is automatically appended so that
    /// sibling repos don't collide.
    ///
    /// Default: ../worktrees
    pub worktree_directory: String,
    /// Settings for automatically fetching the default branch's remote and the current branch's upstream remote.
    pub auto_fetch: AutoFetchSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoFetchSettings {
    /// Whether to automatically fetch in the background.
    ///
    /// Default: false
    pub enabled: bool,
    /// How long to wait between automatic fetches, in seconds.
    /// Only applies when `enabled` is true. (min: 15)
    ///
    /// Default: 60
    pub interval_secs: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct GitEnabledSettings {
    /// Whether git integration is enabled for showing git status.
    ///
    /// Default: true
    pub status: bool,
    /// Whether git integration is enabled for showing diffs.
    ///
    /// Default: true
    pub diff: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum GitPathStyle {
    #[default]
    FileNameFirst,
    FilePathFirst,
}

impl From<settings::GitPathStyle> for GitPathStyle {
    fn from(style: settings::GitPathStyle) -> Self {
        match style {
            settings::GitPathStyle::FileNameFirst => GitPathStyle::FileNameFirst,
            settings::GitPathStyle::FilePathFirst => GitPathStyle::FilePathFirst,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InlineBlameLocation {
    #[default]
    Inline,
    StatusBar,
}

impl From<settings::InlineBlameLocation> for InlineBlameLocation {
    fn from(location: settings::InlineBlameLocation) -> Self {
        match location {
            settings::InlineBlameLocation::Inline => InlineBlameLocation::Inline,
            settings::InlineBlameLocation::StatusBar => InlineBlameLocation::StatusBar,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct InlineBlameSettings {
    /// Whether dates are shown as relative or absolute.
    ///
    /// Default: relative
    pub date_style: settings::GitDateStyle,
    /// Whether or not to show git blame data inline in
    /// the currently focused line.
    ///
    /// Default: true
    pub enabled: bool,
    /// Whether to only show the inline blame information
    /// after a delay once the cursor stops moving.
    ///
    /// Default: 0
    pub delay_ms: settings::DelayMs,
    /// Where to render the blame information when enabled.
    ///
    /// Default: inline
    pub location: InlineBlameLocation,
    /// The amount of padding between the end of the source line and the start
    /// of the inline blame in units of columns.
    ///
    /// Default: 7
    pub padding: u32,
    /// The minimum column number to show the inline blame information at
    ///
    /// Default: 0
    pub min_column: u32,
    /// Whether to show commit summary as part of the inline blame.
    ///
    /// Default: false
    pub show_commit_summary: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct BlameSettings {
    /// Whether dates are shown as relative or absolute.
    ///
    /// Default: relative
    pub date_style: settings::GitDateStyle,
    /// Whether to show the avatar of the author of the commit.
    ///
    /// Default: true
    pub show_avatar: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct StashPickerSettings {
    /// Whether dates are shown as relative or absolute.
    ///
    /// Default: relative
    pub date_style: settings::GitDateStyle,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GitDateFormat {
    #[default]
    Locale,
    Iso,
    Custom(Arc<time::format_description::OwnedFormatItem>),
}

impl GitDateFormat {
    pub fn parse(format: &str) -> Self {
        match format {
            "locale" => Self::Locale,
            format if format.trim().is_empty() => Self::Locale,
            "iso" => Self::Iso,
            format => match time::format_description::parse_strftime_owned(format) {
                Ok(format) => Self::Custom(Arc::new(format)),
                Err(error) => {
                    log::warn!("Invalid git.date_format: {error}");
                    Self::Locale
                }
            },
        }
    }

    pub fn format(&self, timestamp: time::OffsetDateTime) -> Option<String> {
        let result = match self {
            Self::Locale => return None,
            Self::Iso => timestamp.format(time::macros::format_description!(
                "[year]-[month]-[day] [hour]:[minute]"
            )),
            Self::Custom(format) => timestamp.format(format.as_ref()),
        };
        result.log_err()
    }
}

impl GitSettings {
    pub fn inline_blame_delay(&self) -> Option<Duration> {
        if self.inline_blame.delay_ms.0 > 0 {
            Some(Duration::from_millis(self.inline_blame.delay_ms.0))
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct BranchPickerSettings {
    #[serde(default)]
    /// Whether dates are shown as relative or absolute.
    ///
    /// Default: relative
    pub date_style: settings::GitDateStyle,
    /// Whether to show author name as part of the commit information.
    ///
    /// Default: false
    #[serde(default)]
    pub show_author_name: bool,
}

impl Default for BranchPickerSettings {
    fn default() -> Self {
        Self {
            show_author_name: true,
            date_style: settings::GitDateStyle::Relative,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiagnosticsSettings {
    /// Whether to show the project diagnostics button in the status bar.
    pub button: bool,

    /// Whether or not to include warning diagnostics.
    pub include_warnings: bool,

    /// Settings for using LSP pull diagnostics mechanism in Zed.
    pub lsp_pull_diagnostics: LspPullDiagnosticsSettings,

    /// Settings for showing inline diagnostics.
    pub inline: InlineDiagnosticsSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineDiagnosticsSettings {
    /// Whether or not to show inline diagnostics
    ///
    /// Default: false
    pub enabled: bool,
    /// Whether to only show the inline diagnostics after a delay after the
    /// last editor event.
    ///
    /// Default: 150
    pub update_debounce_ms: u64,
    /// The amount of padding between the end of the source line and the start
    /// of the inline diagnostic in units of columns.
    ///
    /// Default: 4
    pub padding: u32,
    /// The minimum column to display inline diagnostics. This setting can be
    /// used to horizontally align inline diagnostics at some position. Lines
    /// longer than this value will still push diagnostics further to the right.
    ///
    /// Default: 0
    pub min_column: u32,

    pub max_severity: Option<DiagnosticSeverity>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct LspPullDiagnosticsSettings {
    /// Whether to pull for diagnostics or not.
    ///
    /// Default: true
    pub enabled: bool,
    /// Minimum time to wait before pulling diagnostics from the language server(s).
    /// 0 turns the debounce off.
    ///
    /// Default: 50
    pub debounce_ms: u64,
}

impl Settings for ProjectSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let project = &content.project.clone();
        let diagnostics = content.diagnostics.as_ref().unwrap();
        let lsp_pull_diagnostics = diagnostics.lsp_pull_diagnostics.as_ref().unwrap();
        let inline_diagnostics = diagnostics.inline.as_ref().unwrap();

        let git = content.git.as_ref().unwrap();
        let git_enabled = {
            GitEnabledSettings {
                status: git.enabled.as_ref().unwrap().is_git_status_enabled(),
                diff: git.enabled.as_ref().unwrap().is_git_diff_enabled(),
            }
        };
        let git_settings = GitSettings {
            date_format: GitDateFormat::parse(git.date_format.as_deref().unwrap()),
            enabled: git_enabled,
            git_gutter: git.git_gutter.unwrap(),
            gutter_debounce: git.gutter_debounce.unwrap_or_default(),
            inline_blame: {
                let inline = git.inline_blame.unwrap();
                InlineBlameSettings {
                    date_style: inline.date_style.unwrap(),
                    enabled: inline.enabled.unwrap(),
                    delay_ms: inline.delay_ms.unwrap(),
                    location: inline.location.unwrap().into(),
                    padding: inline.padding.unwrap(),
                    min_column: inline.min_column.unwrap(),
                    show_commit_summary: inline.show_commit_summary.unwrap(),
                }
            },
            blame: {
                let blame = git.blame.unwrap();
                BlameSettings {
                    date_style: blame.date_style.unwrap(),
                    show_avatar: blame.show_avatar.unwrap(),
                }
            },
            branch_picker: {
                let branch_picker = git.branch_picker.unwrap();
                BranchPickerSettings {
                    date_style: branch_picker.date_style.unwrap(),
                    show_author_name: branch_picker.show_author_name.unwrap(),
                }
            },
            stash_picker: StashPickerSettings {
                date_style: git.stash_picker.unwrap().date_style.unwrap(),
            },
            hunk_style: git.hunk_style.unwrap(),
            diff_base: git.diff_base.unwrap_or_default(),
            path_style: git.path_style.unwrap().into(),
            show_stage_restore_buttons: git.show_stage_restore_buttons.unwrap_or(true),
            worktree_directory: git
                .worktree_directory
                .clone()
                .unwrap_or_else(|| DEFAULT_WORKTREE_DIRECTORY.to_string()),
            auto_fetch: {
                let auto_fetch = git.auto_fetch.unwrap_or_default();
                AutoFetchSettings {
                    enabled: auto_fetch.enabled.unwrap_or(false),
                    interval_secs: auto_fetch.interval_secs.unwrap_or(60).max(15),
                }
            },
        };
        Self {
            context_servers: project
                .context_servers
                .clone()
                .into_iter()
                .map(|(key, value)| (key, value.into()))
                .collect(),
            context_server_timeout: project.context_server_timeout.unwrap_or(60),
            lsp: project
                .lsp
                .clone()
                .into_iter()
                .map(|(key, value)| (LanguageServerName(key.into()), value))
                .collect(),
            global_lsp_settings: GlobalLspSettings {
                button: content
                    .global_lsp_settings
                    .as_ref()
                    .unwrap()
                    .button
                    .unwrap(),
                request_timeout: content
                    .global_lsp_settings
                    .as_ref()
                    .unwrap()
                    .request_timeout
                    .unwrap(),
                max_buffer_line_length: content
                    .global_lsp_settings
                    .as_ref()
                    .unwrap()
                    .max_buffer_line_length
                    .unwrap(),
                notifications: LspNotificationSettings {
                    dismiss_timeout_ms: content
                        .global_lsp_settings
                        .as_ref()
                        .unwrap()
                        .notifications
                        .as_ref()
                        .unwrap()
                        .dismiss_timeout_ms,
                },
                semantic_token_rules: content
                    .global_lsp_settings
                    .as_ref()
                    .unwrap()
                    .semantic_token_rules
                    .as_ref()
                    .unwrap()
                    .clone(),
            },
            dap: project
                .dap
                .clone()
                .into_iter()
                .map(|(key, value)| (DebugAdapterName(key.into()), DapSettings::from(value)))
                .collect(),
            diagnostics: DiagnosticsSettings {
                button: diagnostics.button.unwrap(),
                include_warnings: diagnostics.include_warnings.unwrap(),
                lsp_pull_diagnostics: LspPullDiagnosticsSettings {
                    enabled: lsp_pull_diagnostics.enabled.unwrap(),
                    debounce_ms: lsp_pull_diagnostics.debounce_ms.unwrap().0,
                },
                inline: InlineDiagnosticsSettings {
                    enabled: inline_diagnostics.enabled.unwrap(),
                    update_debounce_ms: inline_diagnostics.update_debounce_ms.unwrap().0,
                    padding: inline_diagnostics.padding.unwrap(),
                    min_column: inline_diagnostics.min_column.unwrap(),
                    max_severity: inline_diagnostics.max_severity.map(Into::into),
                },
            },
            git: git_settings,
            node: content.node.clone().unwrap().into(),
            load_direnv: project.load_direnv.clone().unwrap(),
            session: SessionSettings {
                restore_unsaved_buffers: content.session.unwrap().restore_unsaved_buffers.unwrap(),
                trust_all_worktrees: content.session.unwrap().trust_all_worktrees.unwrap(),
            },
        }
    }
}

pub enum SettingsObserverMode {
    Local(Arc<dyn Fs>),
    Remote { via_collab: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub enum SettingsObserverEvent {
    LocalSettingsUpdated(Result<PathBuf, InvalidSettingsError>),
    LocalTasksUpdated(Result<PathBuf, InvalidSettingsError>),
    LocalDebugScenariosUpdated(Result<PathBuf, InvalidSettingsError>),
    GlobalTasksUpdated(Result<PathBuf, InvalidSettingsError>),
    GlobalDebugScenariosUpdated(Result<PathBuf, InvalidSettingsError>),
}

impl EventEmitter<SettingsObserverEvent> for SettingsObserver {}

pub struct SettingsObserver {
    mode: SettingsObserverMode,
    downstream_client: Option<AnyProtoClient>,
    worktree_store: Entity<WorktreeStore>,
    project_id: u64,
    task_store: Entity<TaskStore>,
    pending_local_settings: HashMap<
        PathTrust,
        BTreeMap<(WorktreeId, Arc<RelPath>), HashMap<LocalSettingsKind, Option<String>>>,
    >,
    _trusted_worktrees_watcher: Option<Subscription>,
    _user_settings_watcher: Option<Subscription>,
    _editorconfig_watcher: Option<Subscription>,
    _global_task_config_watcher: Task<()>,
    _global_debug_config_watcher: Task<()>,
    excluded_settings_watchers: HashMap<(WorktreeId, Arc<RelPath>), Task<()>>,
}

impl SettingsObserver {
    pub fn init(client: &AnyProtoClient) {
        client.add_entity_message_handler(Self::handle_update_worktree_settings);
        client.add_entity_message_handler(Self::handle_update_user_settings);
    }

    pub fn new_local(
        fs: Arc<dyn Fs>,
        worktree_store: Entity<WorktreeStore>,
        task_store: Entity<TaskStore>,
        watch_global_configs: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&worktree_store, Self::on_worktree_store_event)
            .detach();

        let _trusted_worktrees_watcher =
            TrustedWorktrees::try_get_global(cx).map(|trusted_worktrees| {
                cx.subscribe(
                    &trusted_worktrees,
                    move |settings_observer, _, e, cx| match e {
                        TrustedWorktreesEvent::Trusted(_, trusted_paths) => {
                            for trusted_path in trusted_paths {
                                if let Some(pending_local_settings) = settings_observer
                                    .pending_local_settings
                                    .remove(trusted_path)
                                {
                                    for ((worktree_id, directory_path), settings_contents) in
                                        pending_local_settings
                                    {
                                        let Some(worktree) = settings_observer
                                            .worktree_store
                                            .read(cx)
                                            .worktree_for_id(worktree_id, cx)
                                        else {
                                            continue;
                                        };
                                        settings_observer.update_settings(
                                            worktree,
                                            settings_contents.into_iter().map(|(kind, content)| {
                                                (
                                                    LocalSettingsPath::InWorktree(
                                                        directory_path.clone(),
                                                    ),
                                                    kind,
                                                    content,
                                                )
                                            }),
                                            false,
                                            cx,
                                        );
                                    }
                                }
                            }
                        }
                        TrustedWorktreesEvent::Restricted(..) => {}
                    },
                )
            });

        let editorconfig_store = cx.global::<SettingsStore>().editorconfig_store.clone();
        let _editorconfig_watcher = cx.subscribe(
            &editorconfig_store,
            |this, _, event: &EditorconfigEvent, cx| {
                let EditorconfigEvent::ExternalConfigChanged {
                    path,
                    content,
                    affected_worktree_ids,
                } = event;
                for worktree_id in affected_worktree_ids {
                    if let Some(worktree) = this
                        .worktree_store
                        .read(cx)
                        .worktree_for_id(*worktree_id, cx)
                    {
                        this.update_settings(
                            worktree,
                            [(
                                path.clone(),
                                LocalSettingsKind::Editorconfig,
                                content.clone(),
                            )],
                            false,
                            cx,
                        );
                    }
                }
            },
        );

        Self {
            worktree_store,
            task_store,
            mode: SettingsObserverMode::Local(fs.clone()),
            downstream_client: None,
            _trusted_worktrees_watcher,
            pending_local_settings: HashMap::default(),
            _user_settings_watcher: None,
            _editorconfig_watcher: Some(_editorconfig_watcher),
            project_id: REMOTE_SERVER_PROJECT_ID,
            _global_task_config_watcher: if watch_global_configs {
                Self::subscribe_to_global_task_file_changes(
                    fs.clone(),
                    paths::tasks_file().clone(),
                    cx,
                )
            } else {
                Task::ready(())
            },
            _global_debug_config_watcher: if watch_global_configs {
                Self::subscribe_to_global_debug_scenarios_changes(
                    fs.clone(),
                    paths::debug_scenarios_file().clone(),
                    cx,
                )
            } else {
                Task::ready(())
            },
            excluded_settings_watchers: HashMap::default(),
        }
    }

    pub fn new_remote(
        fs: Arc<dyn Fs>,
        worktree_store: Entity<WorktreeStore>,
        task_store: Entity<TaskStore>,
        upstream_client: Option<AnyProtoClient>,
        via_collab: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut user_settings_watcher = None;
        if cx.try_global::<SettingsStore>().is_some() {
            if let Some(upstream_client) = upstream_client {
                let mut user_settings = None;
                user_settings_watcher = Some(cx.observe_global::<SettingsStore>(move |_, cx| {
                    if let Some(new_settings) = cx.global::<SettingsStore>().raw_user_settings() {
                        if Some(new_settings) != user_settings.as_ref() {
                            if let Some(new_settings_string) =
                                serde_json::to_string(new_settings).ok()
                            {
                                user_settings = Some(new_settings.clone());
                                upstream_client
                                    .send(proto::UpdateUserSettings {
                                        project_id: REMOTE_SERVER_PROJECT_ID,
                                        contents: new_settings_string,
                                    })
                                    .log_err();
                            }
                        }
                    }
                }));
            }
        };

        Self {
            worktree_store,
            task_store,
            mode: SettingsObserverMode::Remote { via_collab },
            downstream_client: None,
            project_id: REMOTE_SERVER_PROJECT_ID,
            _trusted_worktrees_watcher: None,
            pending_local_settings: HashMap::default(),
            _user_settings_watcher: user_settings_watcher,
            _editorconfig_watcher: None,
            _global_task_config_watcher: Self::subscribe_to_global_task_file_changes(
                fs.clone(),
                paths::tasks_file().clone(),
                cx,
            ),
            _global_debug_config_watcher: Self::subscribe_to_global_debug_scenarios_changes(
                fs.clone(),
                paths::debug_scenarios_file().clone(),
                cx,
            ),
            excluded_settings_watchers: HashMap::default(),
        }
    }

    pub fn shared(
        &mut self,
        project_id: u64,
        downstream_client: AnyProtoClient,
        cx: &mut Context<Self>,
    ) {
        self.project_id = project_id;
        self.downstream_client = Some(downstream_client.clone());

        let store = cx.global::<SettingsStore>();
        for worktree in self.worktree_store.read(cx).worktrees() {
            let worktree_id = worktree.read(cx).id().to_proto();
            for (path, content) in store.local_settings(worktree.read(cx).id()) {
                let content = serde_json::to_string(&content).unwrap();
                downstream_client
                    .send(proto::UpdateWorktreeSettings {
                        project_id,
                        worktree_id,
                        path: path.as_unix_str().to_owned(),
                        content: Some(content),
                        kind: Some(
                            local_settings_kind_to_proto(LocalSettingsKind::Settings).into(),
                        ),
                        outside_worktree: Some(false),
                    })
                    .log_err();
            }
            for (path, content, _) in store
                .editorconfig_store
                .read(cx)
                .local_editorconfig_settings(worktree.read(cx).id())
            {
                downstream_client
                    .send(proto::UpdateWorktreeSettings {
                        project_id,
                        worktree_id,
                        path: path.to_proto(),
                        content: Some(content.to_owned()),
                        kind: Some(
                            local_settings_kind_to_proto(LocalSettingsKind::Editorconfig).into(),
                        ),
                        outside_worktree: Some(path.is_outside_worktree()),
                    })
                    .log_err();
            }
        }
    }

    pub fn unshared(&mut self, _: &mut Context<Self>) {
        self.downstream_client = None;
    }

    async fn handle_update_worktree_settings(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateWorktreeSettings>,
        mut cx: AsyncApp,
    ) -> anyhow::Result<()> {
        let kind = match envelope.payload.kind {
            Some(kind) => proto::LocalSettingsKind::try_from(kind)
                .ok()
                .with_context(|| format!("unknown kind {kind}"))?,
            None => proto::LocalSettingsKind::Settings,
        };

        let path = LocalSettingsPath::from_proto(
            &envelope.payload.path,
            envelope.payload.outside_worktree.unwrap_or(false),
        )?;

        this.update(&mut cx, |this, cx| {
            let is_via_collab = match &this.mode {
                SettingsObserverMode::Local(..) => false,
                SettingsObserverMode::Remote { via_collab } => *via_collab,
            };
            let worktree_id = WorktreeId::from_proto(envelope.payload.worktree_id);
            let Some(worktree) = this
                .worktree_store
                .read(cx)
                .worktree_for_id(worktree_id, cx)
            else {
                return;
            };

            this.update_settings(
                worktree,
                [(
                    path,
                    local_settings_kind_from_proto(kind),
                    envelope.payload.content,
                )],
                is_via_collab,
                cx,
            );
        });
        Ok(())
    }

    async fn handle_update_user_settings(
        _: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateUserSettings>,
        cx: AsyncApp,
    ) -> anyhow::Result<()> {
        cx.update_global(|settings_store: &mut SettingsStore, cx| {
            settings_store
                .set_user_settings(&envelope.payload.contents, cx)
                .result()
                .context("setting new user settings")?;
            anyhow::Ok(())
        })?;
        Ok(())
    }

    fn on_worktree_store_event(
        &mut self,
        _: Entity<WorktreeStore>,
        event: &WorktreeStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorktreeStoreEvent::WorktreeAdded(worktree) => cx
                .subscribe(worktree, |this, worktree, event, cx| {
                    if let worktree::Event::UpdatedEntries(changes) = event {
                        this.update_local_worktree_settings(&worktree, changes, cx)
                    }
                })
                .detach(),
            WorktreeStoreEvent::WorktreeRemoved(_, worktree_id) => {
                self.excluded_settings_watchers
                    .retain(|(observed_worktree_id, _), _| observed_worktree_id != worktree_id);
                if cx
                    .global::<SettingsStore>()
                    .has_local_settings(*worktree_id, cx)
                {
                    cx.update_global::<SettingsStore, _>(|store, cx| {
                        store.clear_local_settings(*worktree_id, cx).log_err();
                    });
                }
            }
            _ => {}
        }
    }

    fn update_local_worktree_settings(
        &mut self,
        worktree: &Entity<Worktree>,
        changes: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        let SettingsObserverMode::Local(fs) = &self.mode else {
            return;
        };
        let fs_for_watchers = fs.clone();

        let mut settings_contents = Vec::new();
        for (path, _, change) in changes.iter() {
            let (settings_dir, kind) = if path.ends_with(local_settings_file_relative_path()) {
                let settings_dir = path
                    .ancestors()
                    .nth(local_settings_file_relative_path().components().count())
                    .unwrap()
                    .into();
                (settings_dir, LocalSettingsKind::Settings)
            } else if path.ends_with(local_tasks_file_relative_path()) {
                let settings_dir = path
                    .ancestors()
                    .nth(
                        local_tasks_file_relative_path()
                            .components()
                            .count()
                            .saturating_sub(1),
                    )
                    .unwrap()
                    .into();
                (settings_dir, LocalSettingsKind::Tasks)
            } else if path.ends_with(local_vscode_tasks_file_relative_path()) {
                let settings_dir = path
                    .ancestors()
                    .nth(
                        local_vscode_tasks_file_relative_path()
                            .components()
                            .count()
                            .saturating_sub(1),
                    )
                    .unwrap()
                    .into();
                (settings_dir, LocalSettingsKind::Tasks)
            } else if path.ends_with(local_debug_file_relative_path()) {
                let settings_dir = path
                    .ancestors()
                    .nth(
                        local_debug_file_relative_path()
                            .components()
                            .count()
                            .saturating_sub(1),
                    )
                    .unwrap()
                    .into();
                (settings_dir, LocalSettingsKind::Debug)
            } else if path.ends_with(local_vscode_launch_file_relative_path()) {
                let settings_dir = path
                    .ancestors()
                    .nth(
                        local_vscode_tasks_file_relative_path()
                            .components()
                            .count()
                            .saturating_sub(1),
                    )
                    .unwrap()
                    .into();
                (settings_dir, LocalSettingsKind::Debug)
            } else if path.ends_with(RelPath::from_unix_str(EDITORCONFIG_NAME).unwrap()) {
                let Some(settings_dir) = path.parent().map(Arc::from) else {
                    continue;
                };
                if matches!(change, PathChange::Loaded) || matches!(change, PathChange::Added) {
                    let worktree_id = worktree.read(cx).id();
                    let worktree_path = worktree.read(cx).abs_path();
                    let fs = fs.clone();
                    cx.update_global::<SettingsStore, _>(|store, cx| {
                        store
                            .editorconfig_store
                            .update(cx, |editorconfig_store, cx| {
                                editorconfig_store.discover_local_external_configs_chain(
                                    worktree_id,
                                    worktree_path,
                                    fs,
                                    cx,
                                );
                            });
                    });
                }
                (settings_dir, LocalSettingsKind::Editorconfig)
            } else {
                continue;
            };

            let entry_removed = change == &PathChange::Removed;
            let fs = fs.clone();
            let abs_path = worktree.read(cx).absolutize(path);
            let abs_path_for_watcher = abs_path.clone();
            settings_contents.push(async move {
                let file_exists = fs.is_file(&abs_path).await;
                let preserve_excluded_settings = entry_removed
                    && kind == LocalSettingsKind::Settings
                    && file_exists;
                let settings_deleted = entry_removed && !preserve_excluded_settings;
                (
                    settings_dir,
                    kind,
                    if settings_deleted {
                        None
                    } else {
                        Some(
                            async move {
                                anyhow::ensure!(file_exists, "{abs_path:?} is not a file");
                                let content = fs.load(&abs_path).await?;
                                if abs_path.ends_with(local_vscode_tasks_file_relative_path().as_std_path()) {
                                    let vscode_tasks =
                                        parse_json_with_comments::<VsCodeTaskFile>(&content)
                                            .with_context(|| {
                                                format!("parsing VSCode tasks, file {abs_path:?}")
                                            })?;
                                    let zed_tasks = TaskTemplates::try_from(vscode_tasks)
                                        .with_context(|| {
                                            format!(
                                        "converting VSCode tasks into Zed ones, file {abs_path:?}"
                                    )
                                        })?;
                                    serde_json::to_string(&zed_tasks).with_context(|| {
                                        format!(
                                            "serializing Zed tasks into JSON, file {abs_path:?}"
                                        )
                                    })
                                } else if abs_path.ends_with(local_vscode_launch_file_relative_path().as_std_path()) {
                                    let vscode_tasks =
                                        parse_json_with_comments::<VsCodeDebugTaskFile>(&content)
                                            .with_context(|| {
                                                format!("parsing VSCode debug tasks, file {abs_path:?}")
                                            })?;
                                    let zed_tasks = DebugTaskFile::try_from(vscode_tasks)
                                        .with_context(|| {
                                            format!(
                                        "converting VSCode debug tasks into Zed ones, file {abs_path:?}"
                                    )
                                        })?;
                                    serde_json::to_string(&zed_tasks).with_context(|| {
                                        format!(
                                            "serializing Zed tasks into JSON, file {abs_path:?}"
                                        )
                                    })
                                } else {
                                    Ok(content)
                                }
                            }
                            .await,
                        )
                    },
                    preserve_excluded_settings.then_some(abs_path_for_watcher),
                )
            });
        }

        if settings_contents.is_empty() {
            return;
        }

        let worktree = worktree.clone();
        let worktree_id = worktree.read(cx).id();
        cx.spawn(async move |this, cx| {
            let settings_contents: Vec<(Arc<RelPath>, _, _, _)> =
                futures::future::join_all(settings_contents).await;
            cx.update(|cx| {
                this.update(cx, |this, cx| {
                    let mut watched_settings = Vec::new();
                    for (settings_dir, kind, content, watch_path) in settings_contents {
                        if kind == LocalSettingsKind::Settings {
                            if let Some(abs_path) = watch_path {
                                watched_settings.push((settings_dir.clone(), abs_path));
                            } else {
                                this.excluded_settings_watchers
                                    .remove(&(worktree_id, settings_dir.clone()));
                            }
                        }
                        this.update_settings(
                            worktree.clone(),
                            [(
                                LocalSettingsPath::InWorktree(settings_dir),
                                kind,
                                content.and_then(|c| c.log_err()),
                            )],
                            false,
                            cx,
                        );
                    }
                    for (settings_dir, abs_path) in watched_settings {
                        this.watch_excluded_settings_file(
                            fs_for_watchers.clone(),
                            worktree_id,
                            settings_dir,
                            abs_path,
                            cx,
                        );
                    }
                })
            })
        })
        .detach();
    }

    fn watch_excluded_settings_file(
        &mut self,
        fs: Arc<dyn Fs>,
        worktree_id: WorktreeId,
        settings_dir: Arc<RelPath>,
        abs_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let key = (worktree_id, settings_dir.clone());
        if self.excluded_settings_watchers.contains_key(&key) {
            return;
        }
        let Some(dir_path) = abs_path.parent().map(|path| path.to_path_buf()) else {
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            loop {
                let canonical_abs_path = fs.canonicalize(&abs_path).await.ok();
                let canonical_dir_path = fs.canonicalize(&dir_path).await.ok();
                let (dir_events, _dir_watcher) =
                    fs.watch(&dir_path, Duration::from_millis(100)).await;
                let (parent_events, _parent_watcher) =
                    if let Some(parent_dir_path) = dir_path.parent() {
                        let (events, watcher) =
                            fs.watch(parent_dir_path, Duration::from_millis(100)).await;
                        (Some(events), Some(watcher))
                    } else {
                        (None, None)
                    };
                let mut events = if let Some(parent_events) = parent_events {
                    futures::stream::select(dir_events, parent_events).boxed()
                } else {
                    dir_events
                };
                let mut received_any = false;
                while let Some(event_batch) = events.next().await {
                    received_any = true;
                    let should_update = event_batch.iter().any(|event| {
                        if event.path == abs_path || event.path == dir_path {
                            return true;
                        }
                        if canonical_abs_path
                            .as_ref()
                            .is_some_and(|path| *path == event.path)
                        {
                            return true;
                        }
                        if canonical_dir_path
                            .as_ref()
                            .is_some_and(|path| *path == event.path)
                        {
                            return true;
                        }
                        if abs_path.file_name().is_some_and(|name| {
                            event.path.file_name() == Some(name)
                                && (event
                                    .path
                                    .parent()
                                    .is_some_and(|parent| parent == dir_path.as_path())
                                    || canonical_dir_path.as_ref().is_some_and(|path| {
                                        event.path.parent() == Some(path.as_path())
                                    }))
                        }) {
                            return true;
                        }
                        if event.kind == Some(PathEventKind::Rescan)
                            && event
                                .path
                                .parent()
                                .is_some_and(|parent| parent == dir_path.as_path())
                        {
                            return true;
                        }
                        false
                    });
                    if !should_update {
                        continue;
                    }
                    let Some(worktree) = this
                        .read_with(cx, |this, cx| {
                            this.worktree_store
                                .read(cx)
                                .worktree_for_id(worktree_id, cx)
                        })
                        .ok()
                        .flatten()
                    else {
                        return;
                    };
                    let content = if fs.is_file(&abs_path).await {
                        match fs.load(&abs_path).await {
                            Ok(content) => Some(content),
                            Err(error) => {
                                log::error!("{error}");
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    this.update(cx, |this, cx| {
                        this.update_settings(
                            worktree,
                            [(
                                LocalSettingsPath::InWorktree(settings_dir.clone()),
                                LocalSettingsKind::Settings,
                                content,
                            )],
                            false,
                            cx,
                        );
                    })
                    .log_err();
                }
                if !received_any {
                    return;
                }
            }
        });
        self.excluded_settings_watchers.insert(key, task);
    }

    fn update_settings(
        &mut self,
        worktree: Entity<Worktree>,
        settings_contents: impl IntoIterator<
            Item = (LocalSettingsPath, LocalSettingsKind, Option<String>),
        >,
        is_via_collab: bool,
        cx: &mut Context<Self>,
    ) {
        let worktree_id = worktree.read(cx).id();
        let remote_worktree_id = worktree.read(cx).id();
        let task_store = self.task_store.clone();
        let can_trust_worktree = if is_via_collab {
            OnceCell::from(true)
        } else {
            OnceCell::new()
        };
        for (directory_path, kind, file_content) in settings_contents {
            if kind != LocalSettingsKind::Editorconfig
                && !*can_trust_worktree.get_or_init(|| {
                    if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
                        trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                            trusted_worktrees.can_trust(&self.worktree_store, worktree_id, cx)
                        })
                    } else {
                        true
                    }
                })
            {
                if let LocalSettingsPath::InWorktree(directory) = directory_path {
                    self.pending_local_settings
                        .entry(PathTrust::Worktree(worktree_id))
                        .or_default()
                        .entry((worktree_id, directory))
                        .or_default()
                        .insert(kind, file_content);
                }
                continue;
            }

            match (&directory_path, kind) {
                (LocalSettingsPath::InWorktree(directory), LocalSettingsKind::Settings) => {
                    apply_local_settings(
                        worktree_id,
                        LocalSettingsPath::InWorktree(directory.clone()),
                        kind,
                        &file_content,
                        cx,
                    )
                }
                (LocalSettingsPath::InWorktree(directory), LocalSettingsKind::Tasks) => {
                    let result = task_store.update(cx, |task_store, cx| {
                        task_store.update_user_tasks(
                            TaskSettingsLocation::Worktree(SettingsLocation {
                                worktree_id,
                                path: directory.as_ref(),
                            }),
                            file_content.as_deref(),
                            cx,
                        )
                    });

                    match result {
                        Err(InvalidSettingsError::Tasks { path, message }) => {
                            log::error!("Failed to set local tasks in {path:?}: {message:?}");
                            cx.emit(SettingsObserverEvent::LocalTasksUpdated(Err(
                                InvalidSettingsError::Tasks { path, message },
                            )));
                        }
                        Err(e) => {
                            log::error!("Failed to set local tasks: {e}");
                        }
                        Ok(()) => {
                            cx.emit(SettingsObserverEvent::LocalTasksUpdated(Ok(directory
                                .as_std_path()
                                .join(task_file_name()))));
                        }
                    }
                }
                (LocalSettingsPath::InWorktree(directory), LocalSettingsKind::Debug) => {
                    let result = task_store.update(cx, |task_store, cx| {
                        task_store.update_user_debug_scenarios(
                            TaskSettingsLocation::Worktree(SettingsLocation {
                                worktree_id,
                                path: directory.as_ref(),
                            }),
                            file_content.as_deref(),
                            cx,
                        )
                    });

                    match result {
                        Err(InvalidSettingsError::Debug { path, message }) => {
                            log::error!(
                                "Failed to set local debug scenarios in {path:?}: {message:?}"
                            );
                            cx.emit(SettingsObserverEvent::LocalDebugScenariosUpdated(Err(
                                InvalidSettingsError::Debug { path, message },
                            )));
                        }
                        Err(e) => {
                            log::error!("Failed to set local debug scenarios: {e}");
                        }
                        Ok(()) => {
                            cx.emit(SettingsObserverEvent::LocalDebugScenariosUpdated(Ok(
                                directory.as_std_path().join(debug_task_file_name()),
                            )));
                        }
                    }
                }
                (directory, LocalSettingsKind::Editorconfig) => {
                    apply_local_settings(worktree_id, directory.clone(), kind, &file_content, cx);
                }
                (LocalSettingsPath::OutsideWorktree(path), kind) => {
                    log::error!(
                        "OutsideWorktree path {:?} with kind {:?} is only supported by editorconfig",
                        path,
                        kind
                    );
                    continue;
                }
            };

            if let Some(downstream_client) = &self.downstream_client {
                downstream_client
                    .send(proto::UpdateWorktreeSettings {
                        project_id: self.project_id,
                        worktree_id: remote_worktree_id.to_proto(),
                        path: directory_path.to_proto(),
                        content: file_content.clone(),
                        kind: Some(local_settings_kind_to_proto(kind).into()),
                        outside_worktree: Some(directory_path.is_outside_worktree()),
                    })
                    .log_err();
            }
        }
    }

    fn subscribe_to_global_task_file_changes(
        fs: Arc<dyn Fs>,
        file_path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let (mut user_tasks_file_rx, watcher_task) =
            watch_config_file(cx.background_executor(), fs, file_path.clone());
        let user_tasks_content = cx.foreground_executor().block_on(user_tasks_file_rx.next());
        cx.spawn(async move |settings_observer, cx| {
            let _watcher_task = watcher_task;
            let Ok(task_store) = settings_observer.read_with(cx, |settings_observer, _| {
                settings_observer.task_store.downgrade()
            }) else {
                return;
            };
            let mut user_tasks_contents =
                futures::stream::iter(user_tasks_content).chain(user_tasks_file_rx);
            while let Some(user_tasks_content) = user_tasks_contents.next().await {
                let Ok(result) = task_store.update(cx, |task_store, cx| {
                    task_store.update_user_tasks(
                        TaskSettingsLocation::Global(&file_path),
                        Some(&user_tasks_content),
                        cx,
                    )
                }) else {
                    continue;
                };

                settings_observer
                    .update(cx, |_, cx| match result {
                        Ok(()) => cx.emit(SettingsObserverEvent::GlobalTasksUpdated(Ok(
                            file_path.clone()
                        ))),
                        Err(err) => cx.emit(SettingsObserverEvent::GlobalTasksUpdated(Err(err))),
                    })
                    .ok();
            }
        })
    }

    fn subscribe_to_global_debug_scenarios_changes(
        fs: Arc<dyn Fs>,
        file_path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let (mut user_tasks_file_rx, watcher_task) =
            watch_config_file(cx.background_executor(), fs, file_path.clone());
        let user_tasks_content = cx.foreground_executor().block_on(user_tasks_file_rx.next());
        cx.spawn(async move |settings_observer, cx| {
            let _watcher_task = watcher_task;
            let Ok(task_store) = settings_observer.read_with(cx, |settings_observer, _| {
                settings_observer.task_store.downgrade()
            }) else {
                return;
            };
            let mut user_tasks_contents =
                futures::stream::iter(user_tasks_content).chain(user_tasks_file_rx);
            while let Some(user_tasks_content) = user_tasks_contents.next().await {
                let Ok(result) = task_store.update(cx, |task_store, cx| {
                    task_store.update_user_debug_scenarios(
                        TaskSettingsLocation::Global(&file_path),
                        Some(&user_tasks_content),
                        cx,
                    )
                }) else {
                    continue;
                };

                settings_observer
                    .update(cx, |_, cx| match result {
                        Ok(()) => cx.emit(SettingsObserverEvent::GlobalDebugScenariosUpdated(Ok(
                            file_path.clone(),
                        ))),
                        Err(err) => {
                            cx.emit(SettingsObserverEvent::GlobalDebugScenariosUpdated(Err(err)))
                        }
                    })
                    .ok();
            }
        })
    }
}

fn apply_local_settings(
    worktree_id: WorktreeId,
    path: LocalSettingsPath,
    kind: LocalSettingsKind,
    file_content: &Option<String>,
    cx: &mut Context<'_, SettingsObserver>,
) {
    cx.update_global::<SettingsStore, _>(|store, cx| {
        let result =
            store.set_local_settings(worktree_id, path.clone(), kind, file_content.as_deref(), cx);

        match result {
            Err(InvalidSettingsError::LocalSettings { path, message }) => {
                log::error!("Failed to set local settings in {path:?}: {message}");
                cx.emit(SettingsObserverEvent::LocalSettingsUpdated(Err(
                    InvalidSettingsError::LocalSettings { path, message },
                )));
            }
            Err(e) => log::error!("Failed to set local settings: {e}"),
            Ok(()) => {
                let settings_path = match &path {
                    LocalSettingsPath::InWorktree(rel_path) => rel_path
                        .as_std_path()
                        .join(local_settings_file_relative_path().as_std_path()),
                    LocalSettingsPath::OutsideWorktree(abs_path) => abs_path.to_path_buf(),
                };
                cx.emit(SettingsObserverEvent::LocalSettingsUpdated(Ok(
                    settings_path,
                )))
            }
        }
    })
}

pub fn local_settings_kind_from_proto(kind: proto::LocalSettingsKind) -> LocalSettingsKind {
    match kind {
        proto::LocalSettingsKind::Settings => LocalSettingsKind::Settings,
        proto::LocalSettingsKind::Tasks => LocalSettingsKind::Tasks,
        proto::LocalSettingsKind::Editorconfig => LocalSettingsKind::Editorconfig,
        proto::LocalSettingsKind::Debug => LocalSettingsKind::Debug,
    }
}

pub fn local_settings_kind_to_proto(kind: LocalSettingsKind) -> proto::LocalSettingsKind {
    match kind {
        LocalSettingsKind::Settings => proto::LocalSettingsKind::Settings,
        LocalSettingsKind::Tasks => proto::LocalSettingsKind::Tasks,
        LocalSettingsKind::Editorconfig => proto::LocalSettingsKind::Editorconfig,
        LocalSettingsKind::Debug => proto::LocalSettingsKind::Debug,
    }
}

#[derive(Debug, Clone)]
pub struct DapSettings {
    pub binary: DapBinary,
    pub args: Option<Vec<String>>,
    pub env: Option<HashMap<String, String>>,
}

impl From<DapSettingsContent> for DapSettings {
    fn from(content: DapSettingsContent) -> Self {
        DapSettings {
            binary: content
                .binary
                .map_or_else(|| DapBinary::Default, |binary| DapBinary::Custom(binary)),
            args: content.args,
            env: content.env,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DapBinary {
    Default,
    Custom(String),
}
