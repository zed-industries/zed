use std::{borrow::Cow, num::NonZeroU32};

use collections::{HashMap, HashSet};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};
use std::sync::Arc;

use crate::{
    DelayMs, DocumentFoldingRanges, DocumentSymbols, ExtendingSet, SemanticTokens, SplicingVec,
    merge_from,
};

/// The state of the modifier keys at some point in time
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct ModifiersContent {
    /// The control key
    #[serde(default)]
    pub control: bool,
    /// The alt key
    /// Sometimes also known as the 'meta' key
    #[serde(default)]
    pub alt: bool,
    /// The shift key
    #[serde(default)]
    pub shift: bool,
    /// The command key, on macos
    /// the windows key, on windows
    /// the super key, on linux
    #[serde(default)]
    pub platform: bool,
    /// The function key
    #[serde(default)]
    pub function: bool,
}

#[with_fallible_options]
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct AllLanguageSettingsContent {
    /// The edit prediction settings.
    pub edit_predictions: Option<EditPredictionSettingsContent>,
    /// The default language settings.
    #[serde(flatten)]
    pub defaults: LanguageSettingsContent,
    /// The settings for individual languages.
    #[serde(default)]
    pub languages: LanguageToSettingsMap,
    /// Settings for associating file extensions and filenames
    /// with languages.
    pub file_types: Option<FileTypeMap>,
}

crate::fallible_options::flattened_deserialize!(AllLanguageSettingsContent {
    sections: { defaults },
    options: { edit_predictions, file_types },
    defaults: { languages },
});

impl merge_from::MergeFrom for AllLanguageSettingsContent {
    fn merge_from(&mut self, other: &Self) {
        self.file_types.merge_from(&other.file_types);
        self.edit_predictions.merge_from(&other.edit_predictions);

        // A user's global settings override the default global settings and
        // all default language-specific settings.
        self.defaults.merge_from(&other.defaults);
        for language_settings in self.languages.0.values_mut() {
            let language_servers = language_settings.language_servers.take();
            language_settings.merge_from(&other.defaults);
            language_settings.language_servers = language_servers;
        }

        // A user's language-specific settings override default language-specific settings.
        for (language_name, user_language_settings) in &other.languages.0 {
            if let Some(existing) = self.languages.0.get_mut(language_name) {
                existing.merge_from(&user_language_settings);
            } else {
                let mut new_settings = self.defaults.clone();
                new_settings.language_servers = None;
                new_settings.merge_from(&user_language_settings);

                self.languages.0.insert(language_name.clone(), new_settings);
            }
        }
    }
}

/// The provider that supplies edit predictions.
#[derive(
    Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom,
)]
#[serde(rename_all = "snake_case")]
pub enum EditPredictionProvider {
    None,
    #[default]
    Copilot,
    Zed,
    Codestral,
    Ollama,
    OpenAiCompatibleApi,
    Mercury,
}

impl EditPredictionProvider {
    pub fn display_name(&self) -> Option<&'static str> {
        match self {
            EditPredictionProvider::Zed => Some("Zed AI"),
            EditPredictionProvider::Copilot => Some("GitHub Copilot"),
            EditPredictionProvider::Codestral => Some("Codestral"),
            EditPredictionProvider::Mercury => Some("Mercury"),
            EditPredictionProvider::None => None,
            EditPredictionProvider::Ollama => Some("Ollama"),
            EditPredictionProvider::OpenAiCompatibleApi => Some("OpenAI-Compatible API"),
        }
    }
}

/// The contents of the edit prediction settings.
#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct EditPredictionSettingsContent {
    /// Whether to show the edit prediction button in the status bar.
    ///
    /// Default: true
    pub button: Option<bool>,
    /// Determines which edit prediction provider to use.
    pub provider: Option<EditPredictionProvider>,
    /// Disable edit predictions for files matching these glob patterns.
    ///
    /// Use `"..."` to add patterns without repeating Zed's defaults. In project
    /// settings, it extends the user or parent configuration value. Omit
    /// `"..."` to replace the inherited list.
    ///
    /// ```json
    /// {
    ///   "edit_predictions": {
    ///     "disabled_globs": ["**/build/**", "..."]
    ///   }
    /// }
    /// ```
    ///
    /// Inherited patterns are inserted at `"..."`, and duplicates keep their first
    /// occurrence.
    ///
    /// Set `[]` to clear the inherited list. Omit this setting to inherit it unchanged.
    ///
    /// Relative patterns are matched against paths relative to the worktree root.
    /// Absolute patterns are matched against absolute paths. A leading `~` is
    /// expanded to your home folder.
    pub disabled_globs: Option<SplicingVec>,
    /// The mode used to display edit predictions in the buffer.
    /// Provider support required.
    pub mode: Option<EditPredictionsMode>,
    /// Settings specific to GitHub Copilot.
    pub copilot: Option<CopilotEditPredictionSettingsContent>,
    /// Settings specific to Codestral.
    pub codestral: Option<CodestralSettingsContent>,
    /// Settings specific to Ollama.
    pub ollama: Option<OllamaEditPredictionSettingsContent>,
    /// Settings specific to using custom OpenAI-compatible servers for edit prediction.
    pub open_ai_compatible_api: Option<CustomEditPredictionProviderSettingsContent>,
    /// Settings specific to Zed's Edit Predictions provider.
    pub zed: Option<ZedEditPredictionSettingsContent>,
    /// Settings specific to the Mercury Edit Predictions provider.
    pub mercury: Option<MercuryEditPredictionSettingsContent>,
    /// Controls whether Zed may collect training data when using Zed's Edit Predictions.
    /// Data is only ever captured for files in projects that are detected as open source.
    ///
    /// - `"default"`: use the preference previously set via the status-bar toggle,
    ///   or false if no preference has been stored.
    /// - `"yes"`: allow data collection for files in open-source projects.
    /// - `"no"`: never allow data collection.
    pub allow_data_collection: Option<EditPredictionDataCollectionChoice>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct CustomEditPredictionProviderSettingsContent {
    /// Api URL to use for completions.
    ///
    /// Default: ""
    pub api_url: Option<String>,
    /// The prompt format to use for completions. Set to `""` to have the format be derived from the model name.
    ///
    /// Default: ""
    pub prompt_format: Option<EditPredictionPromptFormatContent>,
    /// The name of the model.
    ///
    /// Default: ""
    pub model: Option<String>,
    /// Maximum tokens to generate for FIM models and self-hosted Sweep rewrite responses.
    ///
    /// Default: 256
    pub max_output_tokens: Option<u32>,
    /// The debounce delay in milliseconds before automatically requesting a prediction
    /// after typing stops. Set to 0 to request predictions immediately.
    ///
    /// Default: 0
    pub prediction_debounce: Option<DelayMs>,
}

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum EditPredictionPromptFormatContent {
    #[default]
    Infer,
    Zeta,
    Zeta2,
    Zeta2_1,
    CodeLlama,
    StarCoder,
    DeepseekCoder,
    Qwen,
    CodeGemma,
    Codestral,
    Glm,
    Sweep,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct CopilotSettingsContent {
    /// Enterprise URI shared by Copilot Chat and edit predictions.
    ///
    /// Default: none
    pub enterprise_uri: Option<String>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct CopilotEditPredictionSettingsContent {
    /// HTTP/HTTPS proxy to use for Copilot.
    ///
    /// Default: none
    pub proxy: Option<String>,
    /// Disable certificate verification for the proxy (not recommended).
    ///
    /// Default: false
    pub proxy_no_verify: Option<bool>,
    /// Whether the Copilot Next Edit Suggestions feature is enabled.
    ///
    /// Default: true
    pub enable_next_edit_suggestions: Option<bool>,
    /// The debounce delay in milliseconds before automatically requesting a prediction
    /// after typing stops. Set to 0 to request predictions immediately.
    ///
    /// Default: 75
    pub prediction_debounce: Option<DelayMs>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct CodestralSettingsContent {
    /// Model to use for completions.
    ///
    /// Default: "codestral-latest"
    pub model: Option<String>,
    /// Maximum tokens to generate.
    ///
    /// Default: 150
    pub max_tokens: Option<u32>,
    /// Api URL to use for completions.
    ///
    /// Default: "https://codestral.mistral.ai"
    pub api_url: Option<String>,
    /// The debounce delay in milliseconds before automatically requesting a prediction
    /// after typing stops. Set to 0 to request predictions immediately.
    ///
    /// Default: 150
    pub prediction_debounce: Option<DelayMs>,
}

/// Settings specific to Zed's Edit Predictions provider.
#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct ZedEditPredictionSettingsContent {
    /// The debounce delay in milliseconds before automatically requesting a prediction
    /// after typing stops. Set to 0 to request predictions immediately.
    ///
    /// Default: 0
    pub prediction_debounce: Option<DelayMs>,
}

/// Settings specific to the Mercury Edit Predictions provider.
#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct MercuryEditPredictionSettingsContent {
    /// The debounce delay in milliseconds before automatically requesting a prediction
    /// after typing stops. Set to 0 to request predictions immediately.
    ///
    /// Default: 0
    pub prediction_debounce: Option<DelayMs>,
}

/// Ollama model name for edit predictions.
#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq)]
#[serde(transparent)]
pub struct OllamaModelName(pub String);

impl AsRef<str> for OllamaModelName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for OllamaModelName {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<OllamaModelName> for String {
    fn from(value: OllamaModelName) -> Self {
        value.0
    }
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct OllamaEditPredictionSettingsContent {
    /// Model to use for completions.
    ///
    /// Default: none
    pub model: Option<OllamaModelName>,
    /// Maximum tokens to generate for FIM models and self-hosted Sweep rewrite responses.
    ///
    /// Default: 256
    pub max_output_tokens: Option<u32>,
    /// Api URL to use for completions.
    ///
    /// Default: "http://localhost:11434"
    pub api_url: Option<String>,

    /// The prompt format to use for completions. Set to `""` to have the format be derived from the model name.
    ///
    /// Default: ""
    pub prompt_format: Option<EditPredictionPromptFormatContent>,
    /// The debounce delay in milliseconds before automatically requesting a prediction
    /// after typing stops. Set to 0 to request predictions immediately.
    ///
    /// Default: 0
    pub prediction_debounce: Option<DelayMs>,
}

/// Controls whether Zed collects training data when using Zed's Edit Predictions.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    Eq,
    PartialEq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum EditPredictionDataCollectionChoice {
    /// Use the preference previously set via the status-bar toggle, or false
    /// if no preference has been stored.
    #[default]
    Default,
    /// Allow Zed to collect training data from open-source projects.
    Yes,
    /// Never allow training data collection.
    No,
}

/// The mode in which edit predictions should be displayed.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    Eq,
    PartialEq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum EditPredictionsMode {
    /// If provider supports it, display inline when holding modifier key (e.g., alt).
    /// Otherwise, eager preview is used.
    #[serde(alias = "auto")]
    Subtle,
    /// Display inline when there are no language server completions available.
    #[default]
    #[serde(alias = "eager_preview")]
    Eager,
}

/// Controls the soft-wrapping behavior in the editor.
#[derive(
    Copy,
    Clone,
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
pub enum AutoIndentMode {
    /// Adjusts indentation based on syntax context when typing.
    /// Uses tree-sitter to analyze code structure and indent accordingly.
    SyntaxAware,
    /// Preserve the indentation of the current line when creating new lines,
    /// but don't adjust based on syntax context.
    PreserveIndent,
    /// No automatic indentation. New lines start at column 0.
    None,
}

/// Controls the soft-wrapping behavior in the editor.
#[derive(
    Copy,
    Clone,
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
pub enum SoftWrap {
    /// Prefer a single line generally, unless an overly long line is encountered.
    None,
    /// Deprecated: use None instead. Left to avoid breaking existing users' configs.
    /// Prefer a single line generally, unless an overly long line is encountered.
    PreferLine,
    /// Soft wrap lines that exceed the editor width.
    EditorWidth,
    /// Soft wrap line at the preferred line length or the editor width (whichever is smaller).
    #[serde(alias = "preferred_line_length")]
    Bounded,
}

pub const REST_OF_LANGUAGE_SERVERS: &str = "...";

#[derive(Clone, Debug, PartialEq, Eq, JsonSchema)]
#[schemars(with = "String")]
pub struct ConfiguredLanguageServer {
    pub name: Arc<str>,
    pub disabled: bool,
}

impl ConfiguredLanguageServer {
    const DISABLED_CHAR: char = '!';

    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Self {
            name: name.into(),
            disabled: false,
        }
    }

    pub fn new_disabled(name: impl Into<Arc<str>>) -> Self {
        Self {
            name: name.into(),
            disabled: true,
        }
    }
}

impl From<&str> for ConfiguredLanguageServer {
    fn from(value: &str) -> Self {
        match value.strip_prefix(Self::DISABLED_CHAR) {
            Some(name) => Self::new_disabled(name),
            None => Self::new(value),
        }
    }
}

impl Serialize for ConfiguredLanguageServer {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if self.disabled {
            serializer.collect_str(&format_args!("{}{}", Self::DISABLED_CHAR, self.name))
        } else {
            serializer.serialize_str(&self.name)
        }
    }
}

impl<'de> Deserialize<'de> for ConfiguredLanguageServer {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Cow::<'de, str>::deserialize(deserializer)?;
        Ok(Self::from(value.as_ref()))
    }
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    JsonSchema,
    MergeFrom,
    strum::EnumString,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum SoftWrapIndent {
    /// Continuation lines start at column 0.
    None,
    /// Continuation lines match the original line's indentation.
    #[default]
    Same,
    /// Continuation lines get 1 extra indent level beyond the original.
    ExtraOne,
    /// Continuation lines get 2 extra indent levels beyond the original.
    ExtraTwo,
}

/// The settings for a particular language.
#[with_fallible_options]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct LanguageSettingsContent {
    /// How many columns a tab should occupy.
    ///
    /// Default: 4
    #[schemars(range(min = 1, max = 128))]
    pub tab_size: Option<NonZeroU32>,
    /// Whether to indent lines using tab characters, as opposed to multiple
    /// spaces.
    ///
    /// Default: false
    pub hard_tabs: Option<bool>,
    /// How to soft-wrap long lines of text.
    ///
    /// Default: none
    pub soft_wrap: Option<SoftWrap>,
    /// How to indent soft-wrapped continuation lines.
    ///
    /// Default: same
    pub soft_wrap_indent: Option<SoftWrapIndent>,
    /// The column at which to soft-wrap lines, for buffers where soft-wrap
    /// is enabled. The `editor::Rewrap` action also wraps to this column by
    /// default, whether or not soft-wrap is enabled.
    ///
    /// Default: 80
    pub preferred_line_length: Option<u32>,
    /// Whether to show wrap guides in the editor. Setting this to true will
    /// show a guide at the 'preferred_line_length' value if softwrap is set to
    /// 'preferred_line_length', and will show any additional guides as specified
    /// by the 'wrap_guides' setting.
    ///
    /// Default: true
    pub show_wrap_guides: Option<bool>,
    /// Character counts at which to show wrap guides in the editor.
    ///
    /// Default: []
    pub wrap_guides: Option<Vec<usize>>,
    /// Indent guide related settings.
    pub indent_guides: Option<IndentGuideSettingsContent>,
    /// Bracket pair guide related settings.
    pub bracket_pair_guides: Option<BracketPairGuidesSettingsContent>,
    /// Whether or not to perform a buffer format before saving.
    ///
    /// Default: off
    pub format_on_save: Option<FormatOnSave>,
    /// Whether or not to remove any trailing whitespace from lines of a buffer
    /// before saving it.
    ///
    /// Default: true
    pub remove_trailing_whitespace_on_save: Option<bool>,
    /// Whether or not to ensure there's a single newline at the end of a buffer
    /// when saving it.
    ///
    /// Default: true
    pub ensure_final_newline_on_save: Option<bool>,
    /// How line endings should be handled for new files and during format and
    /// save operations.
    ///
    /// - `detect`: Detect existing line endings and otherwise use the platform
    ///   default (`lf` on Unix, `crlf` on Windows).
    /// - `prefer_lf`: Prefer LF for new files and files with no existing line
    ///   ending.
    /// - `prefer_crlf`: Prefer CRLF for new files and files with no existing
    ///   line ending.
    /// - `enforce_lf`: Enforce LF during format and save.
    /// - `enforce_crlf`: Enforce CRLF during format and save.
    ///
    /// The EditorConfig `end_of_line` property overrides this setting and
    /// behaves like `enforce_lf` or `enforce_crlf`.
    ///
    /// Default: detect
    pub line_ending: Option<LineEndingSetting>,
    /// How to perform a buffer format.
    ///
    /// Default: auto
    pub formatter: Option<FormatterList>,
    /// Zed's Prettier integration settings.
    /// Allows to enable/disable formatting with Prettier
    /// and configure default Prettier, used when no project-level Prettier installation is found.
    ///
    /// Default: off
    pub prettier: Option<PrettierSettingsContent>,
    /// Whether to automatically close JSX tags.
    pub jsx_tag_auto_close: Option<JsxTagAutoCloseSettingsContent>,
    /// Whether to use language servers to provide code intelligence.
    ///
    /// Default: true
    pub enable_language_server: Option<bool>,
    /// The list of language servers to use (or disable) for this language.
    ///
    /// This array should consist of language server IDs, as well as the following
    /// special tokens:
    /// - `"!<language_server_id>"` - A language server ID prefixed with a `!` will be disabled.
    /// - `"..."` - A placeholder to refer to the **rest** of the registered language servers for this language.
    ///
    /// Default: ["..."]
    pub language_servers: Option<Vec<ConfiguredLanguageServer>>,
    /// Controls how semantic tokens from language servers are used for syntax highlighting.
    ///
    /// Options:
    /// - "off": Do not request semantic tokens from language servers.
    /// - "combined": Use LSP semantic tokens together with tree-sitter highlighting.
    /// - "full": Use LSP semantic tokens exclusively, replacing tree-sitter highlighting.
    ///
    /// Default: "off"
    pub semantic_tokens: Option<SemanticTokens>,
    /// Controls whether folding ranges from language servers are used instead of
    /// tree-sitter and indent-based folding.
    ///
    /// Options:
    /// - "off": Use tree-sitter and indent-based folding (default).
    /// - "on": Use LSP folding wherever possible, falling back to tree-sitter and indent-based folding when no results were returned by the server.
    ///
    /// Default: "off"
    pub document_folding_ranges: Option<DocumentFoldingRanges>,
    /// Controls the source of document symbols used for outlines and breadcrumbs.
    ///
    /// Options:
    /// - "off": Use tree-sitter queries to compute document symbols (default).
    /// - "on": Use the language server's `textDocument/documentSymbol` LSP response. When enabled, tree-sitter is not used for document symbols.
    ///
    /// Default: "off"
    pub document_symbols: Option<DocumentSymbols>,
    /// Controls where the `editor::Rewrap` action is allowed for this language.
    ///
    /// Note: This setting has no effect in Vim mode, as rewrap is already
    /// allowed everywhere.
    ///
    /// Default: "in_comments"
    pub allow_rewrap: Option<RewrapBehavior>,
    /// Controls whether edit predictions are shown immediately (true)
    /// or manually by triggering `editor::ShowEditPrediction` (false).
    ///
    /// Default: true
    pub show_edit_predictions: Option<bool>,
    /// Disable edit predictions in these language scopes, such as "comment" and
    /// "string".
    ///
    /// Default:
    ///
    /// ```json
    /// {
    ///   "edit_predictions_disabled_in": []
    /// }
    /// ```
    ///
    /// Use `"..."` to add scopes without repeating the inherited list. In project
    /// settings, it extends the user or parent configuration value. In
    /// language-specific settings, it extends the scopes inherited by that
    /// language. Omit `"..."` to replace the inherited list.
    ///
    /// ```json
    /// {
    ///   "edit_predictions_disabled_in": ["comment"],
    ///   "languages": {
    ///     "Go": {
    ///       "edit_predictions_disabled_in": ["string", "..."]
    ///     }
    ///   }
    /// }
    /// ```
    ///
    /// Inherited scopes are inserted at `"..."`, and duplicates keep their first
    /// occurrence.
    ///
    /// Set `[]` to clear the inherited list. Omit this setting to inherit it unchanged.
    pub edit_predictions_disabled_in: Option<SplicingVec>,
    /// Whether to show tabs and spaces in the editor.
    pub show_whitespaces: Option<ShowWhitespaceSetting>,
    /// Visible characters used to render whitespace when show_whitespaces is enabled.
    ///
    /// Default: "•" for spaces, "→" for tabs.
    pub whitespace_map: Option<WhitespaceMapContent>,
    /// Whether to start a new line with a comment when a previous line is a comment as well.
    ///
    /// Default: true
    pub extend_comment_on_newline: Option<bool>,
    /// Whether to continue markdown lists when pressing enter.
    ///
    /// Default: true
    pub extend_list_on_newline: Option<bool>,
    /// Whether to indent list items when pressing tab after a list marker.
    ///
    /// Default: true
    pub indent_list_on_tab: Option<bool>,
    /// Inlay hint related settings.
    pub inlay_hints: Option<InlayHintSettingsContent>,
    /// Whether to automatically type closing characters for you. For example,
    /// when you type '(', Zed will automatically add a closing ')' at the correct position.
    ///
    /// Default: true
    pub use_autoclose: Option<bool>,
    /// Whether to automatically surround text with characters for you. For example,
    /// when you select text and type '(', Zed will automatically surround text with ().
    ///
    /// Default: true
    pub use_auto_surround: Option<bool>,
    /// Controls how the editor handles the autoclosed characters.
    /// When set to `false`(default), skipping over and auto-removing of the closing characters
    /// happen only for auto-inserted characters.
    /// Otherwise(when `true`), the closing characters are always skipped over and auto-removed
    /// no matter how they were inserted.
    ///
    /// Default: false
    pub always_treat_brackets_as_autoclosed: Option<bool>,
    /// Whether to use additional LSP queries to format (and amend) the code after
    /// every "trigger" symbol input, defined by LSP server capabilities.
    ///
    /// Default: true
    pub use_on_type_format: Option<bool>,
    /// Which code actions to run on save before the formatter.
    /// These are not run if formatting is off.
    ///
    /// Default: {} (or {"source.organizeImports": true} for Go).
    pub code_actions_on_format: Option<HashMap<String, bool>>,
    /// Whether to perform linked edits of associated ranges, if the language server supports it.
    /// For example, when editing opening <html> tag, the contents of the closing </html> tag will be edited as well.
    ///
    /// Default: true
    pub linked_edits: Option<bool>,
    /// Controls automatic indentation behavior when typing.
    ///
    /// - "syntax_aware": Adjusts indentation based on syntax context (default)
    /// - "preserve_indent": Preserves current line's indentation on new lines
    /// - "none": No automatic indentation
    ///
    /// Default: syntax_aware
    pub auto_indent: Option<AutoIndentMode>,
    /// Whether indentation of pasted content should be adjusted based on the context.
    ///
    /// Default: true
    pub auto_indent_on_paste: Option<bool>,
    /// Task configuration for this language.
    ///
    /// Default: {}
    pub tasks: Option<LanguageTaskSettingsContent>,
    /// Whether to pop the completions menu while typing in an editor without
    /// explicitly requesting it.
    ///
    /// Default: true
    pub show_completions_on_input: Option<bool>,
    /// Whether to display inline and alongside documentation for items in the
    /// completions menu.
    ///
    /// Default: true
    pub show_completion_documentation: Option<bool>,
    /// Controls how completions are processed for this language.
    pub completions: Option<CompletionSettingsContent>,
    /// Preferred debuggers for this language.
    ///
    /// Default: []
    pub debuggers: Option<Vec<String>>,
    /// Whether to enable word diff highlighting in the editor.
    ///
    /// When enabled, changed words within modified lines are highlighted
    /// to show exactly what changed.
    ///
    /// Default: true
    pub word_diff_enabled: Option<bool>,
    /// Whether to use tree-sitter bracket queries to detect and colorize the brackets in the editor.
    ///
    /// Default: false
    pub colorize_brackets: Option<bool>,
}

/// Controls how whitespace should be displayedin the editor.
#[derive(
    Copy,
    Clone,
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
pub enum ShowWhitespaceSetting {
    /// Draw whitespace only for the selected text.
    Selection,
    /// Do not draw any tabs or spaces.
    None,
    /// Draw all invisible symbols.
    All,
    /// Draw whitespaces at boundaries only.
    ///
    /// For a whitespace to be on a boundary, any of the following conditions need to be met:
    /// - It is a tab
    /// - It is adjacent to an edge (start or end)
    /// - It is adjacent to a whitespace (left or right)
    Boundary,
    /// Draw whitespaces only after non-whitespace characters.
    Trailing,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq)]
pub struct WhitespaceMapContent {
    pub space: Option<char>,
    pub tab: Option<char>,
}

/// The behavior of `editor::Rewrap`.
#[derive(
    Debug,
    PartialEq,
    Clone,
    Copy,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum RewrapBehavior {
    /// Only rewrap within comments.
    #[default]
    InComments,
    /// Only rewrap within the current selection(s).
    InSelections,
    /// Allow rewrapping anywhere.
    Anywhere,
}

#[with_fallible_options]
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct JsxTagAutoCloseSettingsContent {
    /// Enables or disables auto-closing of JSX tags.
    pub enabled: Option<bool>,
}

/// The settings for inlay hints.
#[with_fallible_options]
#[derive(Clone, Default, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq)]
pub struct InlayHintSettingsContent {
    /// Global switch to toggle hints on and off.
    ///
    /// Default: false
    pub enabled: Option<bool>,
    /// Global switch to toggle inline values on and off when debugging.
    ///
    /// Default: true
    pub show_value_hints: Option<bool>,
    /// Whether type hints should be shown.
    ///
    /// Default: true
    pub show_type_hints: Option<bool>,
    /// Whether parameter hints should be shown.
    ///
    /// Default: true
    pub show_parameter_hints: Option<bool>,
    /// Whether other hints should be shown.
    ///
    /// Default: true
    pub show_other_hints: Option<bool>,
    /// Whether to show a background for inlay hints.
    ///
    /// If set to `true`, the background will use the `hint.background` color
    /// from the current theme.
    ///
    /// Default: false
    pub show_background: Option<bool>,
    /// Whether or not to debounce inlay hints updates after buffer edits.
    ///
    /// Set to 0 to disable debouncing.
    ///
    /// Default: 700
    pub edit_debounce_ms: Option<u64>,
    /// Whether or not to debounce inlay hints updates after buffer scrolls.
    ///
    /// Set to 0 to disable debouncing.
    ///
    /// Default: 50
    pub scroll_debounce_ms: Option<u64>,
    /// Toggles inlay hints (hides or shows) when the user presses the modifiers specified.
    /// If only a subset of the modifiers specified is pressed, hints are not toggled.
    /// If no modifiers are specified, this is equivalent to `null`.
    ///
    /// Default: null
    pub toggle_on_modifiers_press: Option<ModifiersContent>,
}

/// The kind of an inlay hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InlayHintKind {
    /// An inlay hint for a type.
    Type,
    /// An inlay hint for a parameter.
    Parameter,
}

impl InlayHintKind {
    /// Returns the [`InlayHintKind`]fromthe given name.
    ///
    /// Returns `None` if `name` does not match any of the expected
    /// string representations.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "type" => Some(InlayHintKind::Type),
            "parameter" => Some(InlayHintKind::Parameter),
            _ => None,
        }
    }

    /// Returns the name of this [`InlayHintKind`].
    pub fn name(&self) -> &'static str {
        match self {
            InlayHintKind::Type => "type",
            InlayHintKind::Parameter => "parameter",
        }
    }
}

/// Controls how completions are processed for this language.
#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, JsonSchema, MergeFrom, Default)]
#[serde(rename_all = "snake_case")]
pub struct CompletionSettingsContent {
    /// Controls how words are completed.
    /// For large documents, not all words may be fetched for completion.
    ///
    /// Default: `fallback`
    pub words: Option<WordsCompletionMode>,
    /// How many characters has to be in the completions query to automatically show the words-based completions.
    /// Before that value, it's still possible to trigger the words-based completion manually with the corresponding editor command.
    ///
    /// Default: 3
    pub words_min_length: Option<u32>,
    /// Whether to fetch LSP completions or not.
    ///
    /// Default: true
    pub lsp: Option<bool>,
    /// When fetching LSP completions, determines how long to wait for a response of a particular server.
    /// When set to 0, waits indefinitely.
    ///
    /// Default: 0
    pub lsp_fetch_timeout_ms: Option<u64>,
    /// Controls how LSP completions are inserted.
    ///
    /// Default: "replace_suffix"
    pub lsp_insert_mode: Option<LspInsertMode>,
}

#[derive(
    Copy,
    Clone,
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
pub enum LspInsertMode {
    /// Replaces text before the cursor, using the `insert` range described in the LSP specification.
    Insert,
    /// Replaces text before and after the cursor, using the `replace` range described in the LSP specification.
    Replace,
    /// Behaves like `"replace"` if the text that would be replaced is a subsequence of the completion text,
    /// and like `"insert"` otherwise.
    ReplaceSubsequence,
    /// Behaves like `"replace"` if the text after the cursor is a suffix of the completion, and like
    /// `"insert"` otherwise.
    ReplaceSuffix,
}

/// Controls how document's words are completed.
#[derive(
    Copy,
    Clone,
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
pub enum WordsCompletionMode {
    /// Always fetch document's words for completions along with LSP completions.
    Enabled,
    /// Only if LSP response errors or times out,
    /// use document's words to show completions.
    Fallback,
    /// Never fetch or complete document's words for completions.
    /// (Word-based completions can still be queried via a separate action)
    Disabled,
}

/// Allows to enable/disable formatting with Prettier
/// and configure default Prettier, used when no project-level Prettier installation is found.
/// Prettier formatting is disabled by default.
#[with_fallible_options]
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct PrettierSettingsContent {
    /// Enables or disables formatting with Prettier for a given language.
    pub allowed: Option<bool>,

    /// Forces Prettier integration to use a specific parser name when formatting files with the language.
    pub parser: Option<String>,

    /// Forces Prettier integration to use specific plugins when formatting files with the language.
    /// The default Prettier will be installed with these plugins.
    pub plugins: Option<HashSet<String>>,

    /// Default Prettier options, in the format as in package.json section for Prettier.
    /// If project installs Prettier via its package.json, these options will be ignored.
    #[serde(flatten)]
    pub options: Option<HashMap<String, serde_json::Value>>,
}

/// TODO: this should just be a bool
/// Controls the behavior of formatting files when they are saved.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum FormatOnSave {
    /// Files should be formatted on save.
    On,
    /// Files should not be formatted on save.
    Off,
    /// Only lines with unstaged changes are formatted on save.
    /// Requires source control and LSP range formatting support.
    /// If no git diff is available or if the LSP doesn't support
    /// range formatting, formatting is skipped.
    Modifications,
    /// Only lines with unstaged changes are formatted on save.
    /// If no git diff is available (e.g., when source control is
    /// unavailable) or if the LSP doesn't support range formatting,
    /// falls back to formatting the whole file.
    ModificationsIfAvailable,
}

/// Controls how line endings are normalized when a buffer is saved.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum LineEndingSetting {
    /// Preserve the existing line endings of the file. New files use the
    /// platform default line ending.
    #[strum(serialize = "Detect")]
    Detect,
    /// Use LF for new files and files with no existing line-ending
    /// convention, while preserving existing LF or CRLF files.
    #[strum(serialize = "Prefer LF")]
    PreferLf,
    /// Use CRLF for new files and files with no existing line-ending
    /// convention, while preserving existing LF or CRLF files.
    #[strum(serialize = "Prefer CRLF")]
    PreferCrlf,
    /// Normalize line endings to LF (`\n`) during format and save.
    #[strum(serialize = "Enforce LF")]
    EnforceLf,
    /// Normalize line endings to CRLF (`\r\n`) during format and save.
    #[strum(serialize = "Enforce CRLF")]
    EnforceCrlf,
}

/// Controls which formatters should be used when formatting code.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom)]
#[serde(untagged)]
pub enum FormatterList {
    Single(Formatter),
    Vec(Vec<Formatter>),
}

impl Default for FormatterList {
    fn default() -> Self {
        Self::Single(Formatter::default())
    }
}

impl AsRef<[Formatter]> for FormatterList {
    fn as_ref(&self) -> &[Formatter] {
        match &self {
            Self::Single(single) => std::slice::from_ref(single),
            Self::Vec(v) => v,
        }
    }
}

/// Controls which formatter should be used when formatting code. If there are multiple formatters, they are executed in the order of declaration.
#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub enum Formatter {
    /// Format files using Zed's Prettier integration (if applicable),
    /// or falling back to formatting via language server.
    #[default]
    Auto,
    /// Do not format code.
    None,
    /// Format code using Zed's Prettier integration.
    Prettier,
    /// Format code using an external command.
    External {
        /// The external program to run.
        command: String,
        /// The arguments to pass to the program.
        arguments: Option<Vec<String>>,
    },
    /// Files should be formatted using a code action executed by language servers.
    CodeAction(String),
    /// Format code using a language server.
    #[serde(untagged)]
    LanguageServer(LanguageServerFormatterSpecifier),
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom)]
#[serde(
    rename_all = "snake_case",
    // allow specifying language servers as "language_server" or {"language_server": {"name": ...}}
    from = "LanguageServerVariantContent",
    into = "LanguageServerVariantContent"
)]
pub enum LanguageServerFormatterSpecifier {
    Specific {
        name: String,
    },
    #[default]
    Current,
}

impl From<LanguageServerVariantContent> for LanguageServerFormatterSpecifier {
    fn from(value: LanguageServerVariantContent) -> Self {
        match value {
            LanguageServerVariantContent::Specific {
                language_server: LanguageServerSpecifierContent { name: Some(name) },
            } => Self::Specific { name },
            _ => Self::Current,
        }
    }
}

impl From<LanguageServerFormatterSpecifier> for LanguageServerVariantContent {
    fn from(value: LanguageServerFormatterSpecifier) -> Self {
        match value {
            LanguageServerFormatterSpecifier::Specific { name } => Self::Specific {
                language_server: LanguageServerSpecifierContent { name: Some(name) },
            },
            LanguageServerFormatterSpecifier::Current => {
                Self::Current(CurrentLanguageServerContent::LanguageServer)
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case", untagged)]
enum LanguageServerVariantContent {
    /// Format code using a specific language server.
    Specific {
        language_server: LanguageServerSpecifierContent,
    },
    /// Format code using the current language server.
    Current(CurrentLanguageServerContent),
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
enum CurrentLanguageServerContent {
    #[default]
    LanguageServer,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
struct LanguageServerSpecifierContent {
    /// The name of the language server to format with
    name: Option<String>,
}

/// The settings for indent guides.
#[with_fallible_options]
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct IndentGuideSettingsContent {
    /// Whether to display indent guides in the editor.
    ///
    /// Default: true
    pub enabled: Option<bool>,
    /// The width of the indent guides in pixels, between 1 and 10.
    ///
    /// Default: 1
    pub line_width: Option<u32>,
    /// The width of the active indent guide in pixels, between 1 and 10.
    ///
    /// Default: 1
    pub active_line_width: Option<u32>,
    /// Determines how indent guides are colored.
    ///
    /// Default: Fixed
    pub coloring: Option<IndentGuideColoring>,
    /// Determines how indent guide backgrounds are colored.
    ///
    /// Default: Disabled
    pub background_coloring: Option<IndentGuideBackgroundColoring>,
}

/// The task settings for a particular language.
#[with_fallible_options]
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Serialize, JsonSchema, MergeFrom)]
pub struct LanguageTaskSettingsContent {
    /// Extra task variables to set for a particular language.
    pub variables: Option<HashMap<String, String>>,
    pub enabled: Option<bool>,
    /// Use LSP tasks over Zed language extension ones.
    /// If no LSP tasks are returned due to error/timeout or regular execution,
    /// Zed language extension tasks will be used instead.
    ///
    /// Other Zed tasks will still be shown:
    /// * Zed task from either of the task config file
    /// * Zed task from history (e.g. one-off task was spawned before)
    pub prefer_lsp: Option<bool>,
}

/// Map from language name to settings.
#[with_fallible_options]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct LanguageToSettingsMap(pub HashMap<String, LanguageSettingsContent>);

/// Map from language name to file patterns.
#[with_fallible_options]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct FileTypeMap(pub HashMap<Arc<str>, ExtendingSet<String>>);

impl<'a> IntoIterator for &'a FileTypeMap {
    type Item = (&'a Arc<str>, &'a ExtendingSet<String>);
    type IntoIter = std::collections::hash_map::Iter<'a, Arc<str>, ExtendingSet<String>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Determines how indent guides are colored.
#[derive(
    Default,
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum IndentGuideColoring {
    /// Do not render any lines for indent guides.
    Disabled,
    /// Use the same color for all indentation levels.
    #[default]
    Fixed,
    /// Use a different color for each indentation level.
    IndentAware,
}

/// Determines how indent guide backgrounds are colored.
#[derive(
    Default,
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum IndentGuideBackgroundColoring {
    /// Do not render any background for indent guides.
    #[default]
    Disabled,
    /// Use a different color for each indentation level.
    IndentAware,
}

/// The settings for bracket pair guides.
#[with_fallible_options]
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct BracketPairGuidesSettingsContent {
    /// Controls whether vertical bracket pair guides are shown.
    ///
    /// `true` shows guides for all multi-line bracket pairs, `"active"` only
    /// shows the guide for the bracket pair containing the cursor, and `false`
    /// disables bracket pair guides entirely.
    ///
    /// Default: false
    pub bracket_pairs: Option<BracketPairGuidesMode>,
    /// Controls whether horizontal bracket pair guides are shown.
    ///
    /// Horizontal guides connect the brackets of a pair to its vertical guide, and
    /// underline pairs that are closed on the line they open. This setting is
    /// ignored when `bracket_pairs` is `false`.
    ///
    /// Default: active
    pub bracket_pairs_horizontal: Option<BracketPairGuidesMode>,
    /// Whether the bracket pair containing the cursor is highlighted.
    ///
    /// Default: true
    pub highlight_active_bracket_pair: Option<bool>,
}

/// Controls which bracket pair guides are rendered.
#[derive(
    Default, Debug, Copy, Clone, PartialEq, Eq, MergeFrom, strum::VariantArray, strum::VariantNames,
)]
pub enum BracketPairGuidesMode {
    /// Do not render bracket pair guides.
    #[default]
    Disabled,
    /// Only render the guide of the bracket pair containing the cursor.
    Active,
    /// Render the guides of all bracket pairs.
    All,
}

impl Serialize for BracketPairGuidesMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Disabled => serializer.serialize_bool(false),
            Self::Active => serializer.serialize_str("active"),
            Self::All => serializer.serialize_bool(true),
        }
    }
}

impl<'de> Deserialize<'de> for BracketPairGuidesMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BracketPairGuidesMode;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(r#"a boolean or the string "active""#)
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    BracketPairGuidesMode::All
                } else {
                    BracketPairGuidesMode::Disabled
                })
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "active" => Ok(BracketPairGuidesMode::Active),
                    "all" | "true" => Ok(BracketPairGuidesMode::All),
                    "disabled" | "false" => Ok(BracketPairGuidesMode::Disabled),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(value), &self)),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl JsonSchema for BracketPairGuidesMode {
    fn schema_name() -> Cow<'static, str> {
        "BracketPairGuidesMode".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        use schemars::json_schema;
        json_schema!({
            "type": ["boolean", "string"],
            "enum": [true, false, "active"],
        })
    }
}

#[cfg(test)]
mod test {

    use crate::{ParseStatus, fallible_options, merge_from::MergeFrom};

    use super::*;

    #[test]
    fn test_bracket_pair_guides_mode_deserialization() {
        // The documented values are a boolean or the string "active".
        let settings: LanguageSettingsContent =
            serde_json::from_str(r#"{"bracket_pair_guides": {"bracket_pairs": true}}"#).unwrap();
        let bracket_pair_guides = settings.bracket_pair_guides.unwrap();
        assert_eq!(
            bracket_pair_guides.bracket_pairs,
            Some(BracketPairGuidesMode::All)
        );

        let settings: LanguageSettingsContent = serde_json::from_str(
            r#"{"bracket_pair_guides": {"bracket_pairs": "active", "bracket_pairs_horizontal": false, "highlight_active_bracket_pair": false}}"#,
        )
        .unwrap();
        let bracket_pair_guides = settings.bracket_pair_guides.unwrap();
        assert_eq!(
            bracket_pair_guides.bracket_pairs,
            Some(BracketPairGuidesMode::Active)
        );
        assert_eq!(
            bracket_pair_guides.bracket_pairs_horizontal,
            Some(BracketPairGuidesMode::Disabled)
        );
        assert_eq!(
            bracket_pair_guides.highlight_active_bracket_pair,
            Some(false)
        );

        // These are the defaults documented in `assets/settings/default.json`.
        let settings: LanguageSettingsContent = serde_json::from_str(
            r#"{"bracket_pair_guides": {"bracket_pairs": false, "bracket_pairs_horizontal": "active", "highlight_active_bracket_pair": true}}"#,
        )
        .unwrap();
        let bracket_pair_guides = settings.bracket_pair_guides.unwrap();
        assert_eq!(
            bracket_pair_guides.bracket_pairs,
            Some(BracketPairGuidesMode::Disabled)
        );
        assert_eq!(
            bracket_pair_guides.bracket_pairs_horizontal,
            Some(BracketPairGuidesMode::Active)
        );
        assert_eq!(
            bracket_pair_guides.highlight_active_bracket_pair,
            Some(true)
        );
    }

    #[test]
    fn test_formatter_deserialization() {
        let raw_auto = "{\"formatter\": \"auto\"}";
        let settings: LanguageSettingsContent = serde_json::from_str(raw_auto).unwrap();
        assert_eq!(
            settings.formatter,
            Some(FormatterList::Single(Formatter::Auto))
        );
        let raw_none = "{\"formatter\": \"none\"}";
        let settings: LanguageSettingsContent = serde_json::from_str(raw_none).unwrap();
        assert_eq!(
            settings.formatter,
            Some(FormatterList::Single(Formatter::None))
        );
        let raw = "{\"formatter\": \"language_server\"}";
        let settings: LanguageSettingsContent = serde_json::from_str(raw).unwrap();
        assert_eq!(
            settings.formatter,
            Some(FormatterList::Single(Formatter::LanguageServer(
                LanguageServerFormatterSpecifier::Current
            )))
        );

        let raw = "{\"formatter\": [{\"language_server\": {\"name\": null}}]}";
        let settings: LanguageSettingsContent = serde_json::from_str(raw).unwrap();
        assert_eq!(
            settings.formatter,
            Some(FormatterList::Vec(vec![Formatter::LanguageServer(
                LanguageServerFormatterSpecifier::Current
            )]))
        );
        let raw = "{\"formatter\": [{\"language_server\": {\"name\": null}}, \"language_server\", \"prettier\"]}";
        let settings: LanguageSettingsContent = serde_json::from_str(raw).unwrap();
        assert_eq!(
            settings.formatter,
            Some(FormatterList::Vec(vec![
                Formatter::LanguageServer(LanguageServerFormatterSpecifier::Current),
                Formatter::LanguageServer(LanguageServerFormatterSpecifier::Current),
                Formatter::Prettier
            ]))
        );

        let raw = "{\"formatter\": [{\"language_server\": {\"name\": \"ruff\"}}, \"prettier\"]}";
        let settings: LanguageSettingsContent = serde_json::from_str(raw).unwrap();
        assert_eq!(
            settings.formatter,
            Some(FormatterList::Vec(vec![
                Formatter::LanguageServer(LanguageServerFormatterSpecifier::Specific {
                    name: "ruff".to_string()
                }),
                Formatter::Prettier
            ]))
        );

        assert_eq!(
            serde_json::to_string(&LanguageServerFormatterSpecifier::Current).unwrap(),
            "\"language_server\"",
        );
    }

    #[test]
    fn test_formatter_deserialization_invalid() {
        let raw_auto = "{\"formatter\": {}}";
        let (_, result) = fallible_options::parse_json::<LanguageSettingsContent>(raw_auto);
        assert!(matches!(result, ParseStatus::Failed { .. }));
    }

    #[test]
    fn test_configured_language_server_serialization() {
        let enabled = ConfiguredLanguageServer::new("rust-analyzer");
        let disabled = ConfiguredLanguageServer::new_disabled("rust-analyzer");

        assert_eq!(
            serde_json::to_string(&enabled).expect("enabled server should serialize"),
            "\"rust-analyzer\""
        );
        assert_eq!(
            serde_json::to_string(&disabled).expect("disabled server should serialize"),
            "\"!rust-analyzer\""
        );
        assert_eq!(
            serde_json::from_str::<ConfiguredLanguageServer>("\"rust-analyzer\"")
                .expect("enabled server should deserialize"),
            enabled
        );
        assert_eq!(
            serde_json::from_str::<ConfiguredLanguageServer>("\"!rust-analyzer\"")
                .expect("disabled server should deserialize"),
            disabled
        );
    }

    #[test]
    fn test_language_servers_merge_keeps_per_language_lists_pure() {
        let default_typescript_servers = vec![
            ConfiguredLanguageServer::new_disabled("typescript-language-server"),
            ConfiguredLanguageServer::new("vtsls"),
            ConfiguredLanguageServer::new(REST_OF_LANGUAGE_SERVERS),
        ];
        let mut base = AllLanguageSettingsContent {
            defaults: LanguageSettingsContent {
                language_servers: Some(vec![REST_OF_LANGUAGE_SERVERS.into()]),
                ..LanguageSettingsContent::default()
            },
            languages: LanguageToSettingsMap(
                [(
                    "TypeScript".into(),
                    LanguageSettingsContent {
                        language_servers: Some(default_typescript_servers.clone()),
                        ..LanguageSettingsContent::default()
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..AllLanguageSettingsContent::default()
        };

        let user = AllLanguageSettingsContent {
            defaults: LanguageSettingsContent {
                language_servers: Some(vec!["!vtsls".into(), REST_OF_LANGUAGE_SERVERS.into()]),
                ..LanguageSettingsContent::default()
            },
            ..AllLanguageSettingsContent::default()
        };
        base.merge_from(&user);
        assert_eq!(
            base.languages.0["TypeScript"].language_servers.as_ref(),
            Some(&default_typescript_servers),
            "a global list must not rewrite per-language lists"
        );
        assert_eq!(
            base.defaults.language_servers.as_ref(),
            Some(&vec![
                ConfiguredLanguageServer::new_disabled("vtsls"),
                ConfiguredLanguageServer::new(REST_OF_LANGUAGE_SERVERS),
            ])
        );

        let project = AllLanguageSettingsContent {
            languages: LanguageToSettingsMap(
                [(
                    "TypeScript".into(),
                    LanguageSettingsContent {
                        language_servers: Some(vec![
                            "vtsls".into(),
                            REST_OF_LANGUAGE_SERVERS.into(),
                        ]),
                        ..LanguageSettingsContent::default()
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..AllLanguageSettingsContent::default()
        };
        base.merge_from(&project);
        assert_eq!(
            base.languages.0["TypeScript"].language_servers.as_ref(),
            Some(&vec![
                ConfiguredLanguageServer::new("vtsls"),
                ConfiguredLanguageServer::new(REST_OF_LANGUAGE_SERVERS),
            ]),
            "a per-language list must replace the older one wholesale"
        );
    }

    #[test]
    fn test_language_servers_merge_no_per_language_config_stays_unset() {
        let mut base = AllLanguageSettingsContent {
            defaults: LanguageSettingsContent {
                language_servers: Some(vec![REST_OF_LANGUAGE_SERVERS.into()]),
                ..LanguageSettingsContent::default()
            },
            languages: LanguageToSettingsMap(
                [(
                    "Rust".into(),
                    LanguageSettingsContent {
                        tab_size: Some(std::num::NonZeroU32::new(4).unwrap()),
                        ..LanguageSettingsContent::default()
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..AllLanguageSettingsContent::default()
        };

        let user = AllLanguageSettingsContent {
            defaults: LanguageSettingsContent {
                language_servers: Some(vec!["!eslint".into(), REST_OF_LANGUAGE_SERVERS.into()]),
                ..LanguageSettingsContent::default()
            },
            ..AllLanguageSettingsContent::default()
        };

        base.merge_from(&user);

        assert_eq!(
            base.languages.0["Rust"].language_servers, None,
            "languages without their own list must not get a stale copy of the global one"
        );
        assert_eq!(
            base.defaults.language_servers.as_ref(),
            Some(&vec![
                ConfiguredLanguageServer::new_disabled("eslint"),
                ConfiguredLanguageServer::new(REST_OF_LANGUAGE_SERVERS),
            ])
        );
    }

    #[test]
    fn test_language_servers_merge_user_per_language_overrides() {
        let mut base = AllLanguageSettingsContent {
            defaults: LanguageSettingsContent {
                language_servers: Some(vec![REST_OF_LANGUAGE_SERVERS.into()]),
                ..LanguageSettingsContent::default()
            },
            languages: LanguageToSettingsMap(
                [(
                    "TypeScript".into(),
                    LanguageSettingsContent {
                        language_servers: Some(vec![
                            "!typescript-language-server".into(),
                            "vtsls".into(),
                            REST_OF_LANGUAGE_SERVERS.into(),
                        ]),
                        ..LanguageSettingsContent::default()
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..AllLanguageSettingsContent::default()
        };

        let user = AllLanguageSettingsContent {
            defaults: LanguageSettingsContent {
                language_servers: Some(vec!["!eslint".into(), REST_OF_LANGUAGE_SERVERS.into()]),
                ..LanguageSettingsContent::default()
            },
            languages: LanguageToSettingsMap(
                [(
                    "TypeScript".into(),
                    LanguageSettingsContent {
                        language_servers: Some(vec![
                            "deno".into(),
                            "!vtsls".into(),
                            REST_OF_LANGUAGE_SERVERS.into(),
                        ]),
                        ..LanguageSettingsContent::default()
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..AllLanguageSettingsContent::default()
        };

        base.merge_from(&user);

        let ts_servers = base.languages.0["TypeScript"]
            .language_servers
            .as_ref()
            .unwrap();
        assert_eq!(
            ts_servers,
            &vec![
                ConfiguredLanguageServer::new("deno"),
                ConfiguredLanguageServer::new_disabled("vtsls"),
                ConfiguredLanguageServer::new(REST_OF_LANGUAGE_SERVERS),
            ]
        );
    }

    #[test]
    fn test_user_per_language_config_overrides_default_disables() {
        let mut base = AllLanguageSettingsContent {
            defaults: LanguageSettingsContent {
                language_servers: Some(vec![REST_OF_LANGUAGE_SERVERS.into()]),
                ..LanguageSettingsContent::default()
            },
            languages: LanguageToSettingsMap(
                [(
                    "TypeScript".into(),
                    LanguageSettingsContent {
                        language_servers: Some(vec![
                            "!typescript-language-server".into(),
                            "vtsls".into(),
                            REST_OF_LANGUAGE_SERVERS.into(),
                        ]),
                        ..LanguageSettingsContent::default()
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..AllLanguageSettingsContent::default()
        };

        let user = AllLanguageSettingsContent {
            languages: LanguageToSettingsMap(
                [(
                    "TypeScript".into(),
                    LanguageSettingsContent {
                        language_servers: Some(vec![
                            "typescript-language-server".into(),
                            REST_OF_LANGUAGE_SERVERS.into(),
                        ]),
                        ..LanguageSettingsContent::default()
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..AllLanguageSettingsContent::default()
        };

        base.merge_from(&user);

        let ts_servers = base.languages.0["TypeScript"]
            .language_servers
            .as_ref()
            .unwrap();
        assert_eq!(
            ts_servers,
            &vec![
                ConfiguredLanguageServer::new("typescript-language-server"),
                ConfiguredLanguageServer::new(REST_OF_LANGUAGE_SERVERS),
            ]
        );
    }

    #[test]
    fn test_prettier_options() {
        let raw_prettier = r#"{"allowed": false, "tabWidth": 4, "semi": false}"#;
        let result = serde_json::from_str::<PrettierSettingsContent>(raw_prettier)
            .expect("Failed to parse prettier options");
        assert!(
            result
                .options
                .as_ref()
                .expect("options were flattened")
                .contains_key("semi")
        );
        assert!(
            result
                .options
                .as_ref()
                .expect("options were flattened")
                .contains_key("tabWidth")
        );
    }
}
