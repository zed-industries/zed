use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use collections::{BTreeMap, HashMap};
use gpui::Rgba;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_json::parse_json_with_comments;
use settings_macros::{MergeFrom, with_fallible_options};
use util::serde::default_true;

use crate::{
    AllLanguageSettingsContent, DelayMs, ExtendingVec, ParseStatus, ProjectTerminalSettingsContent,
    RootUserSettings, SaturatingBool, SplicingVec, fallible_options,
};

#[with_fallible_options]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct LspSettingsMap(pub HashMap<Arc<str>, LspSettings>);

impl IntoIterator for LspSettingsMap {
    type Item = (Arc<str>, LspSettings);
    type IntoIter = std::collections::hash_map::IntoIter<Arc<str>, LspSettings>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl RootUserSettings for ProjectSettingsContent {
    fn parse_json(json: &str) -> (Option<Self>, ParseStatus) {
        fallible_options::parse_json(json)
    }
    fn parse_json_with_comments(json: &str) -> anyhow::Result<Self> {
        parse_json_with_comments(json)
    }
}

#[with_fallible_options]
#[derive(Debug, PartialEq, Clone, Default, Serialize, JsonSchema, MergeFrom)]
pub struct ProjectSettingsContent {
    #[serde(flatten)]
    pub all_languages: AllLanguageSettingsContent,

    #[serde(flatten)]
    pub worktree: WorktreeSettingsContent,

    /// Configuration for language servers.
    ///
    /// The following settings can be overridden for specific language servers:
    /// - initialization_options
    ///
    /// To override settings for a language, add an entry for that language server's
    /// name to the lsp value.
    /// Default: null
    #[serde(default)]
    pub lsp: LspSettingsMap,

    pub terminal: Option<ProjectTerminalSettingsContent>,

    /// Configuration for Debugger-related features
    #[serde(default)]
    pub dap: HashMap<Arc<str>, DapSettingsContent>,

    /// Settings for context servers used for AI-related features.
    #[serde(default)]
    pub context_servers: HashMap<Arc<str>, ContextServerSettingsContent>,

    /// Default timeout in seconds for context server tool calls.
    /// Can be overridden per-server in context_servers configuration.
    ///
    /// Default: 60
    pub context_server_timeout: Option<u64>,

    /// Configuration for how direnv configuration should be loaded
    pub load_direnv: Option<DirenvSettings>,

    /// The list of custom Git hosting providers.
    pub git_hosting_providers: Option<ExtendingVec<GitHostingProviderConfig>>,

    /// Whether to disable all AI features in Zed.
    ///
    /// Default: false
    pub disable_ai: Option<SaturatingBool>,
}

crate::fallible_options::flattened_deserialize!(ProjectSettingsContent {
    sections: { all_languages, worktree },
    options: {
        terminal, context_server_timeout, load_direnv, git_hosting_providers, disable_ai,
    },
    defaults: { lsp, dap, context_servers },
});

/// When to scan content of linked directories.
#[derive(
    Copy,
    Clone,
    Default,
    Debug,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum ScanSymlinksSetting {
    /// Always scan symlinked directories
    Always,
    /// Only scan symlinked directories when they've been expanded in the workspace
    #[default]
    Expanded,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct WorktreeSettingsContent {
    /// Whether to prevent this project from being shared in public channels.
    ///
    /// Default: false
    #[serde(default)]
    pub prevent_sharing_in_public_channels: bool,

    /// Exclude files matching these glob patterns from file scans, file searches,
    /// and the project file tree. Takes precedence over `file_scan_inclusions`.
    ///
    /// Default:
    ///
    /// ```json
    /// {
    ///   "file_scan_exclusions": [
    ///     "**/.git",
    ///     "**/.svn",
    ///     "**/.hg",
    ///     "**/.jj",
    ///     "**/.sl",
    ///     "**/.repo",
    ///     "**/CVS",
    ///     "**/.DS_Store",
    ///     "**/Thumbs.db",
    ///     "**/.classpath",
    ///     "**/.settings"
    ///   ]
    /// }
    /// ```
    ///
    /// Use `"..."` to add patterns without repeating Zed's defaults. In project
    /// settings, it extends the user or parent configuration value. Omit
    /// `"..."` to replace the inherited list.
    ///
    /// ```json
    /// {
    ///   "file_scan_exclusions": ["**/node_modules", "..."]
    /// }
    /// ```
    ///
    /// Inherited patterns are inserted at `"..."`, and duplicates keep their first
    /// occurrence.
    pub file_scan_exclusions: Option<SplicingVec>,

    /// Include files matching these glob patterns when scanning, even if ignored
    /// by Git. Note that broad patterns can slow file scanning.
    /// `file_scan_exclusions` takes precedence.
    ///
    /// Default:
    ///
    /// ```json
    /// {
    ///   "file_scan_inclusions": [".env*"]
    /// }
    /// ```
    ///
    /// Use `"..."` to add patterns without repeating Zed's defaults. In project
    /// settings, it extends the user or parent configuration value. Omit
    /// `"..."` to replace the inherited list.
    ///
    /// ```json
    /// {
    ///   "file_scan_inclusions": ["**/build/**", "..."]
    /// }
    /// ```
    ///
    /// Inherited patterns are inserted at `"..."`, and duplicates keep their first
    /// occurrence.
    pub file_scan_inclusions: Option<SplicingVec>,

    /// When to scan content of linked directories.
    ///
    /// Default: expanded
    pub scan_symlinks: Option<ScanSymlinksSetting>,

    /// Maximum directory depth to eagerly index outside of git repositories;
    /// contents of directories at this depth or deeper are indexed on demand.
    /// Repositories rooted shallower than this depth are always indexed fully.
    /// In projects that are not rooted at a git repository, repositories directly
    /// inside a root folder activate their git features immediately; deeper ones
    /// activate on first use.
    /// `0` means no limit and activates all git repositories immediately.
    ///
    /// Default: 5
    pub file_scan_depth: Option<u32>,

    /// Treat the files matching these globs as `.env` files.
    /// Default: ["**/.env*", "**/*.pem", "**/*.key", "**/*.cert", "**/*.crt", "**/secrets.yml"]
    pub private_files: Option<ExtendingVec<String>>,

    /// Treat files and folders matching these glob patterns as hidden, including
    /// files inside matching folders. To hide these entries, run
    /// `project panel: toggle hide hidden` from the command palette or set
    /// `project_panel.hide_hidden` to `true`.
    ///
    /// Default:
    ///
    /// ```json
    /// {
    ///   "hidden_files": ["**/.*"]
    /// }
    /// ```
    ///
    /// Use `"..."` to add patterns without repeating Zed's defaults. In project
    /// settings, it extends the user or parent configuration value. Omit
    /// `"..."` to replace the inherited list.
    ///
    /// ```json
    /// {
    ///   "hidden_files": ["**/*.log", "..."],
    ///   "project_panel": {
    ///     "hide_hidden": true
    ///   }
    /// }
    /// ```
    ///
    /// Inherited patterns are inserted at `"..."`, and duplicates keep their first
    /// occurrence.
    pub hidden_files: Option<SplicingVec>,

    /// Treat files matching these glob patterns as read-only when opened. You can
    /// view but not edit them, which is useful for build outputs, external
    /// dependencies, or generated files.
    ///
    /// Default:
    ///
    /// ```json
    /// {
    ///   "read_only_files": []
    /// }
    /// ```
    ///
    /// Use `"..."` to add patterns without repeating Zed's defaults. In project
    /// settings, it extends the user or parent configuration value. Omit
    /// `"..."` to replace the inherited list.
    ///
    /// ```json
    /// {
    ///   "read_only_files": ["**/build/**", "..."]
    /// }
    /// ```
    ///
    /// Inherited patterns are inserted at `"..."`, and duplicates keep their first
    /// occurrence.
    pub read_only_files: Option<SplicingVec>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom, Hash)]
#[serde(rename_all = "snake_case")]
pub struct LspSettings {
    pub binary: Option<BinarySettings>,
    /// Options passed to the language server at startup.
    ///
    /// Ref: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#initialize
    ///
    /// Consult the documentation for the specific language server to see which settings are supported.
    pub initialization_options: Option<serde_json::Value>,
    /// Language server settings.
    ///
    /// Ref: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#workspace_configuration
    ///
    /// Consult the documentation for the specific language server to see which settings are supported.
    pub settings: Option<serde_json::Value>,
    /// If the server supports sending tasks over LSP extensions,
    /// this setting can be used to enable or disable them in Zed.
    /// Default: true
    #[serde(default = "default_true")]
    pub enable_lsp_tasks: bool,
    pub fetch: Option<FetchSettings>,
}

impl Default for LspSettings {
    fn default() -> Self {
        Self {
            binary: None,
            initialization_options: None,
            settings: None,
            enable_lsp_tasks: true,
            fetch: None,
        }
    }
}

#[with_fallible_options]
#[derive(
    Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom, Hash,
)]
pub struct BinarySettings {
    pub path: Option<String>,
    pub arguments: Option<Vec<String>>,
    pub env: Option<BTreeMap<String, String>>,
    pub ignore_system_version: Option<bool>,
}

#[with_fallible_options]
#[derive(
    Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom, Hash,
)]
pub struct FetchSettings {
    // Whether to consider pre-releases for fetching
    pub pre_release: Option<bool>,
}

/// Common language server settings.
#[with_fallible_options]
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct GlobalLspSettingsContent {
    /// Whether to show the LSP servers button in the status bar.
    ///
    /// Default: `true`
    pub button: Option<bool>,
    /// The maximum amount of time to wait for responses from language servers, in seconds.
    /// A value of `0` will result in no timeout being applied (causing all LSP responses to wait indefinitely until completed).
    ///
    /// Default: `120`
    pub request_timeout: Option<u64>,
    /// The maximum line length a buffer may contain before language server features are disabled for the entire buffer.
    ///
    /// Default: `20000`
    #[schemars(range(min = 1))]
    pub max_buffer_line_length: Option<u32>,
    /// Settings for language server notifications
    pub notifications: Option<LspNotificationSettingsContent>,
    /// Rules for rendering LSP semantic tokens.
    pub semantic_token_rules: Option<SemanticTokenRules>,
}

#[with_fallible_options]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct LspNotificationSettingsContent {
    /// Timeout in milliseconds for automatically dismissing language server notifications.
    /// Set to 0 to disable auto-dismiss.
    ///
    /// Default: 5000
    pub dismiss_timeout_ms: Option<u64>,
}

/// Custom rules for rendering LSP semantic tokens.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(transparent)]
pub struct SemanticTokenRules {
    pub rules: Vec<SemanticTokenRule>,
}

impl SemanticTokenRules {
    pub const FILE_NAME: &'static str = "semantic_token_rules.json";

    pub fn load(file_path: &Path) -> anyhow::Result<Self> {
        let rules_content = std::fs::read_to_string(file_path).with_context(|| {
            anyhow::anyhow!(
                "Could not read semantic token rules from {}",
                file_path.display()
            )
        })?;

        Self::parse(&rules_content).with_context(|| {
            anyhow::anyhow!(
                "Failed to parse semantic token rules from {}",
                file_path.display()
            )
        })
    }

    pub fn parse(file_content: &str) -> anyhow::Result<Self> {
        serde_json_lenient::from_str::<SemanticTokenRules>(file_content)
            .context("failed to parse semantic token rules")
    }
}

impl crate::merge_from::MergeFrom for SemanticTokenRules {
    fn merge_from(&mut self, other: &Self) {
        self.rules.splice(0..0, other.rules.iter().cloned());
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct SemanticTokenRule {
    pub token_type: Option<String>,
    #[serde(default)]
    pub token_modifiers: Vec<String>,
    #[serde(default)]
    pub style: Vec<String>,
    pub foreground_color: Option<Rgba>,
    pub background_color: Option<Rgba>,
    pub underline: Option<SemanticTokenColorOverride>,
    pub strikethrough: Option<SemanticTokenColorOverride>,
    pub font_weight: Option<SemanticTokenFontWeight>,
    pub font_style: Option<SemanticTokenFontStyle>,
}

impl SemanticTokenRule {
    pub fn no_style_defined(&self) -> bool {
        self.style.is_empty()
            && self.foreground_color.is_none()
            && self.background_color.is_none()
            && self.underline.is_none()
            && self.strikethrough.is_none()
            && self.font_weight.is_none()
            && self.font_style.is_none()
    }
}

#[derive(Copy, Clone, Debug, Serialize, Deserialize, PartialEq, JsonSchema, MergeFrom)]
#[serde(untagged)]
pub enum SemanticTokenColorOverride {
    InheritForeground(bool),
    Replace(Rgba),
}

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum SemanticTokenFontWeight {
    #[default]
    Normal,
    Bold,
}

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum SemanticTokenFontStyle {
    #[default]
    Normal,
    Italic,
}

#[with_fallible_options]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct DapSettingsContent {
    pub binary: Option<String>,
    pub args: Option<Vec<String>>,
    pub env: Option<HashMap<String, String>>,
}

#[with_fallible_options]
#[derive(
    Default, Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize, JsonSchema, MergeFrom,
)]
pub struct SessionSettingsContent {
    /// Whether or not to restore unsaved buffers on restart.
    ///
    /// If this is true, user won't be prompted whether to save/discard
    /// dirty files when closing the application.
    ///
    /// Default: true
    pub restore_unsaved_buffers: Option<bool>,
    /// Whether or not to skip worktree trust checks.
    /// When trusted, project settings are synchronized automatically,
    /// language and MCP servers are downloaded and started automatically.
    ///
    /// Default: false
    pub trust_all_worktrees: Option<bool>,
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, MergeFrom, Debug)]
#[serde(untagged, rename_all = "snake_case")]
pub enum ContextServerSettingsContent {
    Stdio {
        /// Whether the context server is enabled.
        #[serde(default = "default_true")]
        enabled: bool,
        /// Whether to run the context server on the remote server when using remote development.
        ///
        /// If this is false, the context server will always run on the local machine.
        ///
        /// Default: false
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
        /// Version approved when installing from the MCP registry. The server key is
        /// the registry ID; the URL is used directly without consulting the registry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registry_version: Option<String>,
        /// Identifies secret headers in the credential store, not their values.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registry_credentials: Option<String>,
        /// Optional headers to send.
        #[serde(skip_serializing_if = "HashMap::is_empty", default)]
        headers: HashMap<String, String>,
        /// Timeout for tool calls in seconds. Defaults to global context_server_timeout if not specified.
        timeout: Option<u64>,
        /// Pre-registered OAuth client credentials for authorization servers that
        /// require out-of-band client registration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        oauth: Option<OAuthClientSettings>,
    },
    Npm(NpmContextServerSettings),
    Mcpb(McpbContextServerSettings),
    Extension {
        /// Whether the context server is enabled.
        #[serde(default = "default_true")]
        enabled: bool,
        /// Whether to run the context server on the remote server when using remote development.
        ///
        /// If this is false, the context server will always run on the local machine.
        ///
        /// Default: false
        #[serde(default)]
        remote: bool,
        /// The settings for this context server specified by the extension.
        ///
        /// Consult the documentation for the context server to see what settings
        /// are supported.
        #[serde(default)]
        settings: serde_json::Value,
    },
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, MergeFrom, Debug)]
pub struct NpmContextServerSettings {
    /// Whether to run this MCP server locally.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Exact npm package and version approved by the user, e.g. `@scope/server@1.2.3`.
    /// Only user settings can install packages from the MCP registry.
    pub npm: String,
    /// Version of the registry listing, which may differ from the package version.
    pub registry_version: String,
    /// Arguments passed to the server, not to Node.js or npm.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    /// Identifies secret environment variables in the credential store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_credentials: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, MergeFrom, Debug)]
pub struct McpbContextServerSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Bundle approved for local execution. Only user settings can authorize a bundle.
    pub mcpb: McpbPackage,
    /// Version of the registry listing, not the bundle's manifest version.
    pub registry_version: String,
    /// Non-sensitive values for the bundle manifest's `user_config` fields.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub user_config: HashMap<String, String>,
    /// Identifies secret environment variables in the credential store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_credentials: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, MergeFrom, Debug)]
pub struct McpbPackage {
    /// HTTPS download URL of the bundle.
    pub url: String,
    /// SHA-256 digest of the archive, verified before extraction.
    pub sha256: String,
}

impl ProjectSettingsContent {
    /// Save a server from either configuration form. A rename or URL change
    /// makes a registry installation a custom server, but must not re-enable it.
    pub fn set_context_server(
        &mut self,
        original_id: Option<Arc<str>>,
        id: Arc<str>,
        mut server: ContextServerSettingsContent,
    ) {
        if let Some(original_id) = original_id
            && let Some(ContextServerSettingsContent::Http {
                url: original_url,
                registry_version: Some(version),
                registry_credentials: original_credentials,
                enabled: original_enabled,
                ..
            }) = self.context_servers.remove(&original_id)
            && let ContextServerSettingsContent::Http {
                url,
                registry_version,
                registry_credentials,
                enabled,
                ..
            } = &mut server
        {
            *enabled = original_enabled;
            if id == original_id && *url == original_url {
                *registry_version = Some(version);
                *registry_credentials = original_credentials;
            }
        }
        self.context_servers.insert(id, server);
    }
}

impl ContextServerSettingsContent {
    pub fn set_enabled(&mut self, enabled: bool) {
        match self {
            Self::Stdio { enabled: value, .. }
            | Self::Http { enabled: value, .. }
            | Self::Extension { enabled: value, .. } => *value = enabled,
            Self::Npm(server) => server.enabled = enabled,
            Self::Mcpb(server) => server.enabled = enabled,
        }
    }
}

/// Pre-registered OAuth client credentials for MCP servers that don't support
/// Dynamic Client Registration.
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, MergeFrom, Debug)]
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

#[with_fallible_options]
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema, MergeFrom)]
pub struct ContextServerCommand {
    #[serde(rename = "command")]
    pub path: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    pub env: Option<HashMap<String, String>>,
    /// Timeout for tool calls in seconds. Defaults to 60 if not specified.
    pub timeout: Option<u64>,
}

impl std::fmt::Debug for ContextServerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let filtered_env = self.env.as_ref().map(|env| {
            env.iter()
                .map(|(k, v)| {
                    (
                        k,
                        if util::redact::should_redact(k) {
                            "[REDACTED]"
                        } else {
                            v
                        },
                    )
                })
                .collect::<Vec<_>>()
        });

        f.debug_struct("ContextServerCommand")
            .field("path", &self.path)
            .field("args", &self.args)
            .field("env", &filtered_env)
            .finish()
    }
}

#[with_fallible_options]
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct GitSettings {
    /// Format for absolute Git dates: "locale", "iso", or a strftime format
    /// such as "%Y-%m-%d %H:%M" or "%b %d, %Y". Invalid formats fall back to "locale".
    ///
    /// Default: locale
    #[schemars(extend("examples" = ["locale", "iso", "%Y-%m-%d %H:%M", "%b %d, %Y"]))]
    pub date_format: Option<String>,
    /// Whether or not to enable git integration.
    ///
    /// Default: true
    #[serde(flatten)]
    pub enabled: Option<GitEnabledSettings>,
    /// Whether or not to show the git gutter.
    ///
    /// Default: tracked_files
    pub git_gutter: Option<GitGutterSetting>,
    /// Sets the debounce threshold (in milliseconds) after which changes are reflected in the git gutter.
    ///
    /// Default: 0
    pub gutter_debounce: Option<u64>,
    /// Whether or not to show git blame data inline in
    /// the currently focused line.
    ///
    /// Default: on
    pub inline_blame: Option<InlineBlameSettings>,
    /// Git blame settings.
    pub blame: Option<BlameSettings>,
    /// Which information to show in the branch picker.
    ///
    /// Default: on
    pub branch_picker: Option<BranchPickerSettingsContent>,
    /// Stash picker settings.
    pub stash_picker: Option<StashPickerSettings>,
    /// Commit view settings.
    pub commit_view: Option<CommitViewSettingsContent>,
    /// File diff settings.
    pub file_diff: Option<FileDiffSettingsContent>,
    /// How hunks are displayed visually in the editor.
    ///
    /// Default: staged_hollow
    pub hunk_style: Option<GitHunkStyleSetting>,
    /// Which base git features (gutter, file colors, git::Diff) diff against.
    ///
    /// Default: head
    pub diff_base: Option<GitDiffBaseSetting>,
    /// How file paths are displayed in the git gutter.
    ///
    /// Default: file_name_first
    pub path_style: Option<GitPathStyle>,
    /// Whether to show the stage and restore buttons on diff hunks.
    ///
    /// Default: true
    pub show_stage_restore_buttons: Option<bool>,
    /// Directory where git worktrees are created, relative to the repository
    /// working directory.
    ///
    /// When the resolved directory is outside the project root, the
    /// project's directory name is automatically appended so that
    /// sibling repos don't collide. For example, with the default
    /// `"../worktrees"` and a project at `~/code/zed`, worktrees are
    /// created under `~/code/worktrees/zed/`.
    ///
    /// When the resolved directory is inside the project root, no
    /// extra component is added (it's already project-scoped).
    ///
    /// Examples:
    /// - `"../worktrees"` — `~/code/worktrees/<project>/` (default)
    /// - `".git/zed-worktrees"` — `<project>/.git/zed-worktrees/`
    /// - `"my-worktrees"` — `<project>/my-worktrees/`
    ///
    /// Trailing slashes are ignored.
    ///
    /// Default: ../worktrees
    pub worktree_directory: Option<String>,
    /// Settings for automatically fetching the default branch's remote and the current branch's upstream remote.
    pub auto_fetch: Option<AutoFetchSettingsContent>,
}

#[with_fallible_options]
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct AutoFetchSettingsContent {
    /// Whether to automatically fetch in the background.
    ///
    /// Default: false
    pub enabled: Option<bool>,
    /// How long to wait between automatic fetches, in seconds.
    /// Only used when `enabled` is true. (min: 15)
    ///
    /// Default: 60
    pub interval_secs: Option<u64>,
}

#[with_fallible_options]
#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct GitEnabledSettings {
    pub disable_git: Option<bool>,
    pub enable_status: Option<bool>,
    pub enable_diff: Option<bool>,
}

impl GitEnabledSettings {
    pub fn is_git_status_enabled(&self) -> bool {
        !self.disable_git.unwrap_or(false) && self.enable_status.unwrap_or(true)
    }

    pub fn is_git_diff_enabled(&self) -> bool {
        !self.disable_git.unwrap_or(false) && self.enable_diff.unwrap_or(true)
    }
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum GitGutterSetting {
    /// Show git gutter in tracked files.
    #[default]
    TrackedFiles,
    /// Hide git gutter
    Hide,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum InlineBlameLocation {
    /// Show git blame inline at the current line.
    #[default]
    Inline,
    /// Show git blame in the status bar at the bottom of the window.
    StatusBar,
}

#[with_fallible_options]
#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct InlineBlameSettings {
    /// Whether to show relative or absolute dates.
    ///
    /// Default: relative
    pub date_style: Option<GitDateStyle>,
    /// Whether or not to show git blame data inline in
    /// the currently focused line.
    ///
    /// Default: true
    pub enabled: Option<bool>,
    /// Whether to only show the inline blame information
    /// after a delay once the cursor stops moving.
    ///
    /// Default: 0
    pub delay_ms: Option<DelayMs>,
    /// Where to render the blame information when enabled.
    ///
    /// Default: inline
    pub location: Option<InlineBlameLocation>,
    /// The amount of padding between the end of the source line and the start
    /// of the inline blame in units of columns.
    ///
    /// Default: 7
    pub padding: Option<u32>,
    /// The minimum column number to show the inline blame information at
    ///
    /// Default: 0
    pub min_column: Option<u32>,
    /// Whether to show commit summary as part of the inline blame.
    ///
    /// Default: false
    pub show_commit_summary: Option<bool>,
}

#[with_fallible_options]
#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct BlameSettings {
    /// Whether to show relative or absolute dates in the blame gutter.
    ///
    /// Default: relative
    pub date_style: Option<GitDateStyle>,
    /// Whether to show the avatar of the author of the commit.
    ///
    /// Default: true
    pub show_avatar: Option<bool>,
}

#[with_fallible_options]
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct BranchPickerSettingsContent {
    /// Whether to show relative or absolute dates.
    ///
    /// Default: relative
    pub date_style: Option<GitDateStyle>,
    /// Whether to show author name as part of the commit information.
    ///
    /// Default: true
    pub show_author_name: Option<bool>,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum GitDateStyle {
    #[default]
    Relative,
    Absolute,
}

#[with_fallible_options]
#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct StashPickerSettings {
    /// Whether to show relative or absolute dates.
    ///
    /// Default: relative
    pub date_style: Option<GitDateStyle>,
}

#[with_fallible_options]
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct CommitViewSettingsContent {
    /// Whether newly opened commit views show the full commit description.
    ///
    /// Default: false
    pub expand_description: Option<bool>,
    /// Whether newly opened commit views expand every changed file.
    ///
    /// Default: true
    pub expand_files: Option<bool>,
}

#[with_fallible_options]
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub struct FileDiffSettingsContent {
    /// Whether newly opened file diffs show the full file instead of changes only.
    ///
    /// Default: true
    pub show_full_file: Option<bool>,
}

#[derive(
    Clone,
    Copy,
    PartialEq,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum GitHunkStyleSetting {
    /// Show unstaged hunks with a filled background and staged hunks hollow.
    #[default]
    StagedHollow,
    /// Show unstaged hunks hollow and staged hunks with a filled background.
    UnstagedHollow,
}

#[derive(
    Clone,
    Copy,
    PartialEq,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum GitDiffBaseSetting {
    /// Diff against HEAD: show working (uncommitted) changes.
    #[default]
    Head,
    /// Diff against the merge base between HEAD and the repository's
    /// default branch: show all changes on the branch.
    ///
    /// Repositories where no default branch can be resolved fall back
    /// to `head` behavior.
    DefaultBranch,
}

#[with_fallible_options]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum GitPathStyle {
    /// Show file name first, then path
    #[default]
    FileNameFirst,
    /// Show full path first
    FilePathFirst,
}

#[with_fallible_options]
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct DiagnosticsSettingsContent {
    /// Whether to show the project diagnostics button in the status bar.
    pub button: Option<bool>,

    /// Whether or not to include warning diagnostics.
    ///
    /// Default: true
    pub include_warnings: Option<bool>,

    /// Settings for using LSP pull diagnostics mechanism in Zed.
    pub lsp_pull_diagnostics: Option<LspPullDiagnosticsSettingsContent>,

    /// Settings for showing inline diagnostics.
    pub inline: Option<InlineDiagnosticsSettingsContent>,
}

#[with_fallible_options]
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq,
)]
pub struct LspPullDiagnosticsSettingsContent {
    /// Whether to pull for diagnostics or not.
    ///
    /// Default: true
    pub enabled: Option<bool>,
    /// Minimum time to wait before pulling diagnostics from the language server(s).
    /// 0 turns the debounce off.
    ///
    /// Default: 50
    pub debounce_ms: Option<DelayMs>,
}

#[with_fallible_options]
#[derive(
    Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom, Eq,
)]
pub struct InlineDiagnosticsSettingsContent {
    /// Whether or not to show inline diagnostics
    ///
    /// Default: false
    pub enabled: Option<bool>,
    /// Whether to only show the inline diagnostics after a delay after the
    /// last editor event.
    ///
    /// Default: 150
    pub update_debounce_ms: Option<DelayMs>,
    /// The amount of padding between the end of the source line and the start
    /// of the inline diagnostic in units of columns.
    ///
    /// Default: 4
    pub padding: Option<u32>,
    /// The minimum column to display inline diagnostics. This setting can be
    /// used to horizontally align inline diagnostics at some position. Lines
    /// longer than this value will still push diagnostics further to the right.
    ///
    /// Default: 0
    pub min_column: Option<u32>,

    pub max_severity: Option<DiagnosticSeverityContent>,
}

#[with_fallible_options]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct NodeBinarySettings {
    /// The path to the Node binary.
    pub path: Option<String>,
    /// The path to the npm binary Zed should use (defaults to `.path/../npm`).
    pub npm_path: Option<String>,
    /// If enabled, Zed will download its own copy of Node.
    pub ignore_system_version: Option<bool>,
}

#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub enum DirenvSettings {
    /// Load direnv configuration through a shell hook
    ShellHook,
    /// Load direnv configuration directly using `direnv export json`
    #[default]
    Direct,
    /// Do not load direnv configuration
    Disabled,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverityContent {
    // No diagnostics are shown.
    Off,
    Error,
    Warning,
    Info,
    Hint,
    All,
}

/// A custom Git hosting provider.
#[with_fallible_options]
#[derive(Debug, PartialEq, Clone, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct GitHostingProviderConfig {
    /// The type of the provider.
    ///
    /// Must be one of `github`, `gitlab`, `bitbucket`, `gitea`, `forgejo`, `gerrit`, `sourcehut`, `tangled`, or `gitiles`.
    pub provider: GitHostingProviderKind,

    /// The base URL for the provider (e.g., "https://code.corp.big.com").
    pub base_url: String,

    /// The display name for the provider (e.g., "BigCorp GitHub").
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub enum GitHostingProviderKind {
    Github,
    Gitlab,
    Bitbucket,
    Gitea,
    Forgejo,
    Gerrit,
    SourceHut,
    Tangled,
    Gitiles,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge_from::MergeFrom;

    fn exclusions(globs: &[&str]) -> WorktreeSettingsContent {
        WorktreeSettingsContent {
            file_scan_exclusions: Some(SplicingVec::from(
                globs
                    .iter()
                    .map(|glob| glob.to_string())
                    .collect::<Vec<_>>(),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn test_file_scan_exclusions_splice_rest_of_list() {
        let defaults = exclusions(&["**/.git", "**/.DS_Store"]);

        let mut extended = defaults.clone();
        extended.merge_from(&exclusions(&["**/node_modules", SplicingVec::REST]));
        assert_eq!(
            extended.file_scan_exclusions.unwrap().0,
            vec!["**/node_modules", "**/.git", "**/.DS_Store"]
        );

        let mut replaced = defaults;
        replaced.merge_from(&exclusions(&["**/node_modules"]));
        assert_eq!(
            replaced.file_scan_exclusions.unwrap().0,
            vec!["**/node_modules"]
        );
    }

    #[test]
    fn test_file_scan_exclusions_splice_each_layer() {
        let mut settings = exclusions(&["**/.git"]);
        settings.merge_from(&exclusions(&[SplicingVec::REST, "**/target"]));
        settings.merge_from(&exclusions(&[SplicingVec::REST, "**/dist"]));

        assert_eq!(
            settings.file_scan_exclusions.unwrap().0,
            vec!["**/.git", "**/target", "**/dist"]
        );
    }

    #[test]
    fn test_file_scan_exclusions_splice_edge_cases() {
        let mut repeated = exclusions(&["**/.git"]);
        repeated.merge_from(&exclusions(&[SplicingVec::REST, SplicingVec::REST]));
        assert_eq!(repeated.file_scan_exclusions.unwrap().0, vec!["**/.git"]);

        let mut relisted = exclusions(&["**/.git", "**/.DS_Store"]);
        relisted.merge_from(&exclusions(&["**/.git", SplicingVec::REST]));
        assert_eq!(
            relisted.file_scan_exclusions.unwrap().0,
            vec!["**/.git", "**/.DS_Store"]
        );

        let mut cleared = exclusions(&["**/.git"]);
        cleared.merge_from(&exclusions(&[]));
        assert!(cleared.file_scan_exclusions.unwrap().0.is_empty());

        let mut unchanged = exclusions(&["**/.git", "**/.DS_Store"]);
        unchanged.merge_from(&exclusions(&[SplicingVec::REST]));
        assert_eq!(
            unchanged.file_scan_exclusions.unwrap().0,
            vec!["**/.git", "**/.DS_Store"]
        );
    }

    #[test]
    fn test_file_scan_exclusions_splice_without_a_base_layer() {
        let mut settings = WorktreeSettingsContent::default();
        settings.merge_from(&exclusions(&[SplicingVec::REST, "**/target"]));

        // `Option::merge_from` replaces a `None` base outright rather than
        // splicing, so the sentinel survives here. `assets/settings/default.json`
        // always populates this field, and `WorktreeSettings::from_settings`
        // unwraps it, so no glob is ever compiled from this state.
        assert_eq!(
            settings.file_scan_exclusions.unwrap().0,
            vec![SplicingVec::REST, "**/target"]
        );
    }

    fn inclusions(globs: &[&str]) -> WorktreeSettingsContent {
        WorktreeSettingsContent {
            file_scan_inclusions: Some(SplicingVec::from(
                globs
                    .iter()
                    .map(|glob| glob.to_string())
                    .collect::<Vec<_>>(),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn test_file_scan_inclusions_splice_each_layer() {
        let mut settings = inclusions(&[".env*"]);
        settings.merge_from(&inclusions(&[SplicingVec::REST, "**/*.user"]));
        assert_eq!(settings, inclusions(&[".env*", "**/*.user"]));

        settings.merge_from(&inclusions(&["**/*.project", SplicingVec::REST]));
        assert_eq!(
            settings,
            inclusions(&["**/*.project", ".env*", "**/*.user"])
        );
    }

    #[test]
    fn test_file_scan_inclusions_replace_and_clear() {
        let mut settings = inclusions(&[".env*"]);
        settings.merge_from(&inclusions(&["**/*.user"]));
        assert_eq!(settings, inclusions(&["**/*.user"]));

        settings.merge_from(&inclusions(&["**/*.project"]));
        assert_eq!(settings, inclusions(&["**/*.project"]));

        settings.merge_from(&inclusions(&[]));
        assert_eq!(settings, inclusions(&[]));

        settings.merge_from(&inclusions(&[SplicingVec::REST, "**/*.next"]));
        assert_eq!(settings, inclusions(&["**/*.next"]));
    }

    #[test]
    fn test_file_scan_inclusions_splice_preserves_first_occurrence() {
        let inherited = inclusions(&[".env*", "**/*.user"]);
        let mut settings = inherited.clone();
        settings.merge_from(&WorktreeSettingsContent::default());
        assert_eq!(settings, inherited);

        settings.merge_from(&inclusions(&[SplicingVec::REST, SplicingVec::REST]));
        assert_eq!(settings, inherited);

        settings.merge_from(&inclusions(&[
            "**/*.user",
            SplicingVec::REST,
            ".env*",
            "**/*.project",
            SplicingVec::REST,
            "**/*.project",
        ]));
        assert_eq!(
            settings,
            inclusions(&["**/*.user", ".env*", "**/*.project"])
        );

        settings.merge_from(&inclusions(&["**/*.project", "**/*.user", "**/*.project"]));
        assert_eq!(settings, inclusions(&["**/*.project", "**/*.user"]));
    }

    fn hidden_files(globs: &[&str]) -> WorktreeSettingsContent {
        WorktreeSettingsContent {
            hidden_files: Some(SplicingVec::from(
                globs
                    .iter()
                    .map(|glob| glob.to_string())
                    .collect::<Vec<_>>(),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn test_hidden_files_splice_each_layer() {
        let mut settings = hidden_files(&["**/.*"]);
        settings.merge_from(&hidden_files(&[SplicingVec::REST, "**/*.user"]));
        assert_eq!(settings, hidden_files(&["**/.*", "**/*.user"]));

        settings.merge_from(&hidden_files(&["**/*.project", SplicingVec::REST]));
        assert_eq!(
            settings,
            hidden_files(&["**/*.project", "**/.*", "**/*.user"])
        );

        settings.merge_from(&hidden_files(&[
            "**/*.before",
            SplicingVec::REST,
            "**/*.after",
        ]));
        assert_eq!(
            settings,
            hidden_files(&[
                "**/*.before",
                "**/*.project",
                "**/.*",
                "**/*.user",
                "**/*.after",
            ])
        );
    }

    #[test]
    fn test_hidden_files_replace_and_clear() {
        let mut settings = hidden_files(&["**/.*"]);
        settings.merge_from(&hidden_files(&["**/*.user"]));
        assert_eq!(settings, hidden_files(&["**/*.user"]));

        settings.merge_from(&hidden_files(&["**/*.project"]));
        assert_eq!(settings, hidden_files(&["**/*.project"]));

        settings.merge_from(&hidden_files(&[]));
        assert_eq!(settings, hidden_files(&[]));

        settings.merge_from(&hidden_files(&[SplicingVec::REST, "**/*.next"]));
        assert_eq!(settings, hidden_files(&["**/*.next"]));
    }

    #[test]
    fn test_hidden_files_splice_preserves_first_occurrence() {
        let inherited = hidden_files(&["**/.*", "**/*.user"]);
        let mut settings = inherited.clone();
        settings.merge_from(&WorktreeSettingsContent::default());
        assert_eq!(settings, inherited);

        settings.merge_from(&hidden_files(&[SplicingVec::REST]));
        assert_eq!(settings, inherited);

        settings.merge_from(&hidden_files(&[SplicingVec::REST, SplicingVec::REST]));
        assert_eq!(settings, inherited);

        settings.merge_from(&hidden_files(&[
            "**/*.user",
            SplicingVec::REST,
            "**/.*",
            "**/*.project",
            SplicingVec::REST,
            "**/*.project",
        ]));
        assert_eq!(
            settings,
            hidden_files(&["**/*.user", "**/.*", "**/*.project"])
        );

        settings.merge_from(&hidden_files(&[
            "**/*.project",
            "**/*.user",
            "**/*.project",
        ]));
        assert_eq!(settings, hidden_files(&["**/*.project", "**/*.user"]));
    }

    fn read_only_files(globs: &[&str]) -> WorktreeSettingsContent {
        WorktreeSettingsContent {
            read_only_files: Some(SplicingVec::from(
                globs
                    .iter()
                    .map(|glob| glob.to_string())
                    .collect::<Vec<_>>(),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn test_read_only_files_splice_rest_of_list() {
        let inherited = read_only_files(&["**/*.lock"]);
        let mut extended = inherited.clone();
        extended.merge_from(&read_only_files(&["**/generated/**", SplicingVec::REST]));
        assert_eq!(extended, read_only_files(&["**/generated/**", "**/*.lock"]));

        let mut replaced = inherited;
        replaced.merge_from(&read_only_files(&["**/generated/**"]));
        assert_eq!(replaced, read_only_files(&["**/generated/**"]));
    }

    #[test]
    fn test_read_only_files_splice_each_layer() {
        let mut settings = read_only_files(&[]);
        settings.merge_from(&read_only_files(&[SplicingVec::REST, "**/*.lock"]));
        settings.merge_from(&read_only_files(&[SplicingVec::REST, "**/generated/**"]));
        settings.merge_from(&read_only_files(&[SplicingVec::REST, "**/vendor/**"]));
        assert_eq!(
            settings,
            read_only_files(&["**/*.lock", "**/generated/**", "**/vendor/**"])
        );
    }

    #[test]
    fn test_read_only_files_splice_edge_cases() {
        let inherited = read_only_files(&["**/*.gen.rs", "**/*.lock"]);
        let mut repeated = inherited.clone();
        repeated.merge_from(&read_only_files(&[SplicingVec::REST, SplicingVec::REST]));
        assert_eq!(repeated, inherited);

        let mut relisted = inherited.clone();
        relisted.merge_from(&read_only_files(&["**/*.lock", SplicingVec::REST]));
        assert_eq!(relisted, read_only_files(&["**/*.lock", "**/*.gen.rs"]));

        let mut cleared = inherited.clone();
        cleared.merge_from(&read_only_files(&[]));
        assert_eq!(cleared, read_only_files(&[]));

        let mut unchanged = inherited.clone();
        unchanged.merge_from(&read_only_files(&[SplicingVec::REST]));
        assert_eq!(unchanged, inherited);
        unchanged.merge_from(&WorktreeSettingsContent::default());
        assert_eq!(unchanged, inherited);
    }

    #[test]
    fn test_read_only_files_splice_without_a_base_layer() {
        let mut settings = WorktreeSettingsContent::default();
        settings.merge_from(&read_only_files(&[SplicingVec::REST, "**/generated/**"]));
        assert_eq!(
            settings,
            read_only_files(&[SplicingVec::REST, "**/generated/**"])
        );
    }

    #[test]
    fn editing_registry_http_settings_preserves_only_the_approved_identity() {
        const ID: &str = "org.example/tools";
        const URL: &str = "https://example.org/mcp";
        for (id, url, expected_version) in [
            (ID, URL, Some("2")),
            ("renamed", URL, None),
            (ID, "https://other.example.org/mcp", None),
        ] {
            let mut settings = ProjectSettingsContent::default();
            let original = serde_json::from_value(serde_json::json!({
                "url": URL, "registry_version": "2", "registry_credentials": "ref", "enabled": false
            }))
            .expect("registry entry");
            settings.context_servers.insert(ID.into(), original);
            let edit = serde_json::from_value(serde_json::json!({"url": url, "timeout": 120}))
                .expect("updated HTTP settings");
            settings.set_context_server(Some(ID.into()), id.into(), edit);
            assert!(matches!(
                settings.context_servers.get(id),
                Some(ContextServerSettingsContent::Http {
                    registry_version, registry_credentials, enabled: false, timeout: Some(120), ..
                }) if registry_version.as_deref() == expected_version
                    && registry_credentials.as_deref() == expected_version.map(|_| "ref")
            ));
        }
    }

    #[test]
    fn test_stdio_context_server_without_args() {
        let settings: ContextServerSettingsContent =
            serde_json::from_str(r#"{ "command": "echo" }"#)
                .expect("stdio context server without `args` should parse");
        let ContextServerSettingsContent::Stdio { command, .. } = settings else {
            panic!("expected Stdio variant, got {settings:?}");
        };
        assert_eq!(command.path, PathBuf::from("echo"));
        assert!(command.args.is_empty());

        let settings: ContextServerSettingsContent =
            serde_json::from_str(r#"{ "command": "echo", "args": ["hello"] }"#).unwrap();
        let ContextServerSettingsContent::Stdio { command, .. } = settings else {
            panic!("expected Stdio variant, got {settings:?}");
        };
        assert_eq!(command.args, vec!["hello".to_string()]);
    }
}
