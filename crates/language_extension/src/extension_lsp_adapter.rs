use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use collections::{HashMap, HashSet};
use extension::{Extension, ExtensionLanguageServerProxy, WorktreeDelegate};
use futures::{FutureExt, future::join_all, lock::OwnedMutexGuard};
use gpui::{App, AppContext, AsyncApp, Task};
use language::{
    BinaryStatus, ClientCommand, CodeLabel, DynLspInstaller, HighlightId, Language, LanguageName,
    LanguageServerBinaryLocations, LspAdapter, LspAdapterDelegate, Toolchain,
};
use lsp::{
    CodeActionKind, LanguageServerBinary, LanguageServerBinaryOptions, LanguageServerName,
    LanguageServerSelector, Uri,
};
use serde::Serialize;
use serde_json::Value;
use util::{ResultExt, maybe, paths::PathStyle, rel_path::RelPath};

use crate::{LanguageServerRegistryProxy, LspAccess};

/// An adapter that allows an [`LspAdapterDelegate`] to be used as a [`WorktreeDelegate`].
struct WorktreeDelegateAdapter(pub Arc<dyn LspAdapterDelegate>);

#[async_trait]
impl WorktreeDelegate for WorktreeDelegateAdapter {
    fn id(&self) -> u64 {
        self.0.worktree_id().to_proto()
    }

    fn root_path(&self) -> String {
        self.0.worktree_root_path().to_string_lossy().into_owned()
    }

    async fn read_text_file(&self, path: &RelPath) -> Result<String> {
        self.0.read_text_file(path).await
    }

    async fn which(&self, binary_name: String) -> Option<String> {
        self.0
            .which(binary_name.as_ref())
            .await
            .map(|path| path.to_string_lossy().into_owned())
    }

    async fn shell_env(&self) -> Vec<(String, String)> {
        self.0.shell_env().await.into_iter().collect()
    }
}

impl ExtensionLanguageServerProxy for LanguageServerRegistryProxy {
    fn register_language_server(
        &self,
        extension: Arc<dyn Extension>,
        language_server_id: LanguageServerName,
        language: LanguageName,
    ) {
        self.language_registry.register_lsp_adapter(
            language.clone(),
            Arc::new(ExtensionLspAdapter::new(
                extension,
                language_server_id,
                language,
            )),
        );
    }

    fn remove_language_server(
        &self,
        language: &LanguageName,
        language_server_name: &LanguageServerName,
        cx: &mut App,
    ) -> Task<Result<()>> {
        self.language_registry
            .remove_lsp_adapter(language, language_server_name);

        let mut tasks = Vec::new();
        match &self.lsp_access {
            LspAccess::ViaLspStore(lsp_store) => {
                if let Ok(stop_task) = lsp_store.update(cx, |lsp_store, cx| {
                    lsp_store.stop_language_servers_for_buffers(
                        Vec::new(),
                        HashSet::from_iter([LanguageServerSelector::Name(
                            language_server_name.clone(),
                        )]),
                        cx,
                    )
                }) {
                    tasks.push(stop_task);
                }
            }
            LspAccess::ViaWorkspaces(lsp_store_provider) => {
                if let Ok(lsp_stores) = lsp_store_provider(cx) {
                    for lsp_store in lsp_stores {
                        lsp_store.update(cx, |lsp_store, cx| {
                            let stop_task = lsp_store.stop_language_servers_for_buffers(
                                Vec::new(),
                                HashSet::from_iter([LanguageServerSelector::Name(
                                    language_server_name.clone(),
                                )]),
                                cx,
                            );
                            tasks.push(stop_task);
                        });
                    }
                }
            }
            LspAccess::Noop => {}
        }

        cx.background_spawn(async move {
            let results = join_all(tasks).await;
            for result in results {
                result?;
            }
            Ok(())
        })
    }

    fn update_language_server_status(
        &self,
        source: Option<gpui::EntityId>,
        language_server_id: LanguageServerName,
        status: BinaryStatus,
    ) {
        log::debug!(
            "updating binary status for {} to {:?}",
            language_server_id,
            status
        );
        if let Some(source) = source {
            self.language_registry.update_lsp_binary_status_for_entity(
                source,
                language_server_id,
                status,
            );
        } else {
            self.language_registry
                .update_lsp_binary_status(language_server_id, status);
        }
    }
}

struct ExtensionLspAdapter {
    extension: Arc<dyn Extension>,
    language_server_id: LanguageServerName,
    language_name: LanguageName,
}

impl ExtensionLspAdapter {
    fn new(
        extension: Arc<dyn Extension>,
        language_server_id: LanguageServerName,
        language_name: LanguageName,
    ) -> Self {
        Self {
            extension,
            language_server_id,
            language_name,
        }
    }
}

#[async_trait(?Send)]
impl DynLspInstaller for ExtensionLspAdapter {
    fn get_language_server_command(
        self: Arc<Self>,
        delegate: Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: LanguageServerBinaryOptions,
        _: OwnedMutexGuard<Option<(bool, LanguageServerBinary)>>,
        _: AsyncApp,
    ) -> LanguageServerBinaryLocations {
        async move {
            let ret = maybe!(async move {
                let language_server_status_source = delegate.status_source_id();
                let delegate = Arc::new(WorktreeDelegateAdapter(delegate.clone())) as _;
                let command = self
                    .extension
                    .language_server_command(
                        self.language_server_id.clone(),
                        self.language_name.clone(),
                        delegate,
                        language_server_status_source,
                    )
                    .await?;

                // on windows, extensions might produce weird paths
                // that start with a leading slash due to WASI
                // requiring that for PWD and friends so account for
                // that here and try to transform those paths back
                // to windows paths
                //
                // if we don't do this, std will interpret the path as relative,
                // which changes join behavior
                let command_path: &Path = if cfg!(windows)
                    && let Some(command) = command.command.to_str()
                {
                    let mut chars = command.chars();
                    if chars.next().is_some_and(|c| c == '/')
                        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                        && chars.next().is_some_and(|c| c == ':')
                        && chars.next().is_some_and(|c| c == '\\' || c == '/')
                    {
                        // looks like a windows path with a leading slash, so strip it
                        command.trim_prefix('/').as_ref()
                    } else {
                        command.as_ref()
                    }
                } else {
                    command.command.as_ref()
                };
                let path = self.extension.path_from_extension(command_path);

                Ok(LanguageServerBinary {
                    path,
                    arguments: command
                        .args
                        .into_iter()
                        .map(|arg| {
                            // on windows, extensions might produce weird paths
                            // that start with a leading slash due to WASI
                            // requiring that for PWD and friends so account for
                            // that here and try to transform those paths back
                            // to windows paths
                            if cfg!(windows) {
                                let mut chars = arg.chars();
                                if chars.next().is_some_and(|c| c == '/')
                                    && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                                    && chars.next().is_some_and(|c| c == ':')
                                    && chars.next().is_some_and(|c| c == '\\' || c == '/')
                                {
                                    // looks like a windows path with a leading slash, so strip it
                                    arg.trim_prefix('/').into()
                                } else {
                                    arg.into()
                                }
                            } else {
                                arg.into()
                            }
                        })
                        .collect(),
                    env: Some(command.env.into_iter().collect()),
                })
            })
            .await;
            (ret, None)
        }
        .boxed_local()
    }

    async fn try_fetch_server_binary(
        &self,
        _: &Arc<dyn LspAdapterDelegate>,
        _: PathBuf,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<LanguageServerBinary> {
        unreachable!("get_language_server_command is overridden")
    }
}

#[async_trait(?Send)]
impl LspAdapter for ExtensionLspAdapter {
    fn name(&self) -> LanguageServerName {
        self.language_server_id.clone()
    }

    fn code_action_kinds(&self) -> Option<Vec<CodeActionKind>> {
        let code_action_kinds = self
            .extension
            .manifest()
            .language_servers
            .get(&self.language_server_id)
            .and_then(|server| server.code_action_kinds.clone());

        code_action_kinds.or(Some(vec![
            CodeActionKind::EMPTY,
            CodeActionKind::QUICKFIX,
            CodeActionKind::REFACTOR,
            CodeActionKind::REFACTOR_EXTRACT,
            CodeActionKind::SOURCE,
        ]))
    }

    fn language_ids(&self) -> HashMap<LanguageName, String> {
        self.extension
            .manifest()
            .language_servers
            .get(&self.language_server_id)
            .map(|server| server.language_ids.clone())
            .unwrap_or_default()
    }

    fn is_opt_in_for(&self, language: &LanguageName) -> bool {
        self.extension
            .manifest()
            .language_servers
            .get(&self.language_server_id)
            .is_some_and(|server| server.is_opt_in_for(language))
    }

    async fn initialization_options(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: &mut AsyncApp,
    ) -> Result<Option<serde_json::Value>> {
        let language_server_status_source = delegate.status_source_id();
        let delegate = Arc::new(WorktreeDelegateAdapter(delegate.clone())) as _;
        let json_options = self
            .extension
            .language_server_initialization_options(
                self.language_server_id.clone(),
                self.language_name.clone(),
                delegate,
                language_server_status_source,
            )
            .await?;
        Ok(if let Some(json_options) = json_options {
            serde_json::from_str(&json_options).with_context(|| {
                format!("failed to parse initialization_options from extension: {json_options}")
            })?
        } else {
            None
        })
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        _cx: &mut AsyncApp,
    ) -> Result<Value> {
        let language_server_status_source = delegate.status_source_id();
        let delegate = Arc::new(WorktreeDelegateAdapter(delegate.clone())) as _;
        let json_options: Option<String> = self
            .extension
            .language_server_workspace_configuration(
                self.language_server_id.clone(),
                delegate,
                language_server_status_source,
            )
            .await?;
        Ok(if let Some(json_options) = json_options {
            serde_json::from_str(&json_options).with_context(|| {
                format!("failed to parse workspace_configuration from extension: {json_options}")
            })?
        } else {
            serde_json::json!({})
        })
    }

    async fn initialization_options_schema(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _cached_binary: OwnedMutexGuard<Option<(bool, LanguageServerBinary)>>,
        _cx: &mut AsyncApp,
    ) -> Option<serde_json::Value> {
        let language_server_status_source = delegate.status_source_id();
        let delegate = Arc::new(WorktreeDelegateAdapter(delegate.clone())) as _;
        let json_schema: Option<String> = self
            .extension
            .language_server_initialization_options_schema(
                self.language_server_id.clone(),
                delegate,
                language_server_status_source,
            )
            .await
            .ok()
            .flatten();
        json_schema.and_then(|s| serde_json::from_str(&s).ok())
    }

    async fn settings_schema(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _cached_binary: OwnedMutexGuard<Option<(bool, LanguageServerBinary)>>,
        _cx: &mut AsyncApp,
    ) -> Option<serde_json::Value> {
        let language_server_status_source = delegate.status_source_id();
        let delegate = Arc::new(WorktreeDelegateAdapter(delegate.clone())) as _;
        let json_schema: Option<String> = self
            .extension
            .language_server_workspace_configuration_schema(
                self.language_server_id.clone(),
                delegate,
                language_server_status_source,
            )
            .await
            .ok()
            .flatten();
        json_schema.and_then(|s| serde_json::from_str(&s).ok())
    }

    async fn additional_initialization_options(
        self: Arc<Self>,
        target_language_server_id: LanguageServerName,
        delegate: &Arc<dyn LspAdapterDelegate>,
    ) -> Result<Option<serde_json::Value>> {
        let language_server_status_source = delegate.status_source_id();
        let delegate = Arc::new(WorktreeDelegateAdapter(delegate.clone())) as _;
        let json_options: Option<String> = self
            .extension
            .language_server_additional_initialization_options(
                self.language_server_id.clone(),
                target_language_server_id.clone(),
                delegate,
                language_server_status_source,
            )
            .await?;
        Ok(if let Some(json_options) = json_options {
            serde_json::from_str(&json_options).with_context(|| {
                format!(
                    "failed to parse additional_initialization_options from extension: {json_options}"
                )
            })?
        } else {
            None
        })
    }

    async fn additional_workspace_configuration(
        self: Arc<Self>,
        target_language_server_id: LanguageServerName,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _cx: &mut AsyncApp,
    ) -> Result<Option<serde_json::Value>> {
        let language_server_status_source = delegate.status_source_id();
        let delegate = Arc::new(WorktreeDelegateAdapter(delegate.clone())) as _;
        let json_options: Option<String> = self
            .extension
            .language_server_additional_workspace_configuration(
                self.language_server_id.clone(),
                target_language_server_id.clone(),
                delegate,
                language_server_status_source,
            )
            .await?;
        Ok(if let Some(json_options) = json_options {
            serde_json::from_str(&json_options).with_context(|| {
                format!("failed to parse additional_workspace_configuration from extension: {json_options}")
            })?
        } else {
            None
        })
    }

    async fn labels_for_completions(
        self: Arc<Self>,
        completions: &[lsp::CompletionItem],
        language: &Arc<Language>,
    ) -> Result<Vec<Option<CodeLabel>>> {
        let completions = completions
            .iter()
            .cloned()
            .map(lsp_completion_to_extension)
            .collect::<Vec<_>>();

        let labels = self
            .extension
            .labels_for_completions(self.language_server_id.clone(), completions)
            .await?;

        Ok(labels_from_extension(labels, language))
    }

    async fn labels_for_symbols(
        self: Arc<Self>,
        symbols: &[language::Symbol],
        language: &Arc<Language>,
    ) -> Result<Vec<Option<CodeLabel>>> {
        let symbols = symbols
            .iter()
            .cloned()
            .map(
                |language::Symbol {
                     name,
                     kind,
                     container_name,
                 }| extension::Symbol {
                    name,
                    kind: symbol_kind_to_extension(kind),
                    container_name,
                },
            )
            .collect::<Vec<_>>();

        let labels = self
            .extension
            .labels_for_symbols(self.language_server_id.clone(), symbols)
            .await?;

        Ok(labels_from_extension(labels, language))
    }

    async fn client_command(
        &self,
        command_name: &str,
        arguments: &[serde_json::Value],
        _path_style: PathStyle,
    ) -> Result<Option<ClientCommand>> {
        if !self
            .extension
            .manifest()
            .language_servers
            .get(&self.language_server_id)
            .is_some_and(|server| server.handles_client_command(command_name))
        {
            return Ok(None);
        }

        let command = self
            .extension
            .language_server_client_command(
                self.language_server_id.clone(),
                command_name.to_string(),
                arguments.to_vec(),
            )
            .await?;

        Ok(command.map(|command| match command {
            extension::ClientCommand::ShowLocations => {
                ClientCommand::ShowLocations(arguments.to_vec())
            }
            extension::ClientCommand::ScheduleTask(task_template) => {
                ClientCommand::ScheduleTask(task_template)
            }
        }))
    }

    fn is_extension(&self) -> bool {
        true
    }
}

fn labels_from_extension(
    labels: Vec<Option<extension::CodeLabel>>,
    language: &Arc<Language>,
) -> Vec<Option<CodeLabel>> {
    labels
        .into_iter()
        .map(|label| {
            let label = label?;
            let runs = if label.code.is_empty() {
                Arc::default()
            } else {
                language
                    .highlight_text_resolved(label.code.as_str(), 0..label.code.len())
                    .runs
            };
            build_code_label(&label, &runs, language)
        })
        .collect()
}

fn build_code_label(
    label: &extension::CodeLabel,
    parsed_runs: &[(Range<usize>, HighlightId)],
    language: &Arc<Language>,
) -> Option<CodeLabel> {
    let mut text = String::new();
    let mut runs = vec![];

    for span in &label.spans {
        match span {
            extension::CodeLabelSpan::CodeRange(range) => {
                let code_span = &label.code.get(range.clone())?;
                let mut input_ix = range.start;
                let mut output_ix = text.len();
                for (run_range, id) in parsed_runs {
                    if run_range.start >= range.end {
                        break;
                    }
                    if run_range.end <= input_ix {
                        continue;
                    }

                    if run_range.start > input_ix {
                        let len = run_range.start - input_ix;
                        output_ix += len;
                        input_ix += len;
                    }

                    let len = range.end.min(run_range.end) - input_ix;
                    runs.push((output_ix..output_ix + len, *id));
                    output_ix += len;
                    input_ix += len;
                }

                text.push_str(code_span);
            }
            extension::CodeLabelSpan::Literal(span) => {
                if let Some(highlight_id) = language
                    .grammar()
                    .zip(span.highlight_name.as_ref())
                    .and_then(|(grammar, highlight_name)| {
                        grammar.highlight_id_for_name(highlight_name)
                    })
                {
                    let ix = text.len();
                    runs.push((ix..ix + span.text.len(), highlight_id));
                }
                text.push_str(&span.text);
            }
        }
    }

    let filter_range = label.filter_range.clone();
    text.get(filter_range.clone())?;
    Some(CodeLabel::new(text, filter_range, runs))
}

fn lsp_completion_to_extension(value: lsp::CompletionItem) -> extension::Completion {
    extension::Completion {
        label: value.label,
        label_details: value
            .label_details
            .map(lsp_completion_item_label_details_to_extension),
        detail: value.detail,
        kind: value.kind.map(lsp_completion_item_kind_to_extension),
        insert_text_format: value
            .insert_text_format
            .map(lsp_insert_text_format_to_extension),
    }
}

fn lsp_completion_item_label_details_to_extension(
    value: lsp::CompletionItemLabelDetails,
) -> extension::CompletionLabelDetails {
    extension::CompletionLabelDetails {
        detail: value.detail,
        description: value.description,
    }
}

fn lsp_completion_item_kind_to_extension(
    value: lsp::CompletionItemKind,
) -> extension::CompletionKind {
    match value {
        lsp::CompletionItemKind::TEXT => extension::CompletionKind::Text,
        lsp::CompletionItemKind::METHOD => extension::CompletionKind::Method,
        lsp::CompletionItemKind::FUNCTION => extension::CompletionKind::Function,
        lsp::CompletionItemKind::CONSTRUCTOR => extension::CompletionKind::Constructor,
        lsp::CompletionItemKind::FIELD => extension::CompletionKind::Field,
        lsp::CompletionItemKind::VARIABLE => extension::CompletionKind::Variable,
        lsp::CompletionItemKind::CLASS => extension::CompletionKind::Class,
        lsp::CompletionItemKind::INTERFACE => extension::CompletionKind::Interface,
        lsp::CompletionItemKind::MODULE => extension::CompletionKind::Module,
        lsp::CompletionItemKind::PROPERTY => extension::CompletionKind::Property,
        lsp::CompletionItemKind::UNIT => extension::CompletionKind::Unit,
        lsp::CompletionItemKind::VALUE => extension::CompletionKind::Value,
        lsp::CompletionItemKind::ENUM => extension::CompletionKind::Enum,
        lsp::CompletionItemKind::KEYWORD => extension::CompletionKind::Keyword,
        lsp::CompletionItemKind::SNIPPET => extension::CompletionKind::Snippet,
        lsp::CompletionItemKind::COLOR => extension::CompletionKind::Color,
        lsp::CompletionItemKind::FILE => extension::CompletionKind::File,
        lsp::CompletionItemKind::REFERENCE => extension::CompletionKind::Reference,
        lsp::CompletionItemKind::FOLDER => extension::CompletionKind::Folder,
        lsp::CompletionItemKind::ENUM_MEMBER => extension::CompletionKind::EnumMember,
        lsp::CompletionItemKind::CONSTANT => extension::CompletionKind::Constant,
        lsp::CompletionItemKind::STRUCT => extension::CompletionKind::Struct,
        lsp::CompletionItemKind::EVENT => extension::CompletionKind::Event,
        lsp::CompletionItemKind::OPERATOR => extension::CompletionKind::Operator,
        lsp::CompletionItemKind::TYPE_PARAMETER => extension::CompletionKind::TypeParameter,
        _ => extension::CompletionKind::Other(extract_int(value)),
    }
}

fn lsp_insert_text_format_to_extension(
    value: lsp::InsertTextFormat,
) -> extension::InsertTextFormat {
    match value {
        lsp::InsertTextFormat::PLAIN_TEXT => extension::InsertTextFormat::PlainText,
        lsp::InsertTextFormat::SNIPPET => extension::InsertTextFormat::Snippet,
        _ => extension::InsertTextFormat::Other(extract_int(value)),
    }
}

fn symbol_kind_to_extension(value: language::SymbolKind) -> extension::SymbolKind {
    match value {
        language::SymbolKind::File => extension::SymbolKind::File,
        language::SymbolKind::Module => extension::SymbolKind::Module,
        language::SymbolKind::Namespace => extension::SymbolKind::Namespace,
        language::SymbolKind::Package => extension::SymbolKind::Package,
        language::SymbolKind::Class => extension::SymbolKind::Class,
        language::SymbolKind::Method => extension::SymbolKind::Method,
        language::SymbolKind::Property => extension::SymbolKind::Property,
        language::SymbolKind::Field => extension::SymbolKind::Field,
        language::SymbolKind::Constructor => extension::SymbolKind::Constructor,
        language::SymbolKind::Enum => extension::SymbolKind::Enum,
        language::SymbolKind::Interface => extension::SymbolKind::Interface,
        language::SymbolKind::Function => extension::SymbolKind::Function,
        language::SymbolKind::Variable => extension::SymbolKind::Variable,
        language::SymbolKind::Constant => extension::SymbolKind::Constant,
        language::SymbolKind::String => extension::SymbolKind::String,
        language::SymbolKind::Number => extension::SymbolKind::Number,
        language::SymbolKind::Boolean => extension::SymbolKind::Boolean,
        language::SymbolKind::Array => extension::SymbolKind::Array,
        language::SymbolKind::Object => extension::SymbolKind::Object,
        language::SymbolKind::Key => extension::SymbolKind::Key,
        language::SymbolKind::Null => extension::SymbolKind::Null,
        language::SymbolKind::EnumMember => extension::SymbolKind::EnumMember,
        language::SymbolKind::Struct => extension::SymbolKind::Struct,
        language::SymbolKind::Event => extension::SymbolKind::Event,
        language::SymbolKind::Operator => extension::SymbolKind::Operator,
        language::SymbolKind::TypeParameter => extension::SymbolKind::TypeParameter,
    }
}

fn extract_int<T: Serialize>(value: T) -> i32 {
    maybe!({
        let kind = serde_json::to_value(&value)?;
        serde_json::from_value(kind)
    })
    .log_err()
    .unwrap_or(-1)
}

#[test]
fn test_build_code_label() {
    use util::test::marked_text_ranges;

    let (code, code_ranges) = marked_text_ranges(
        "«const» «a»: «fn»(«Bcd»(«Efgh»)) -> «Ijklm» = pqrs.tuv",
        false,
    );
    let code_runs = code_ranges
        .into_iter()
        .map(|range| (range, HighlightId::new(0)))
        .collect::<Vec<_>>();

    let label = build_code_label(
        &extension::CodeLabel {
            spans: vec![
                extension::CodeLabelSpan::CodeRange(code.find("pqrs").unwrap()..code.len()),
                extension::CodeLabelSpan::CodeRange(
                    code.find(": fn").unwrap()..code.find(" = ").unwrap(),
                ),
            ],
            filter_range: 0.."pqrs.tuv".len(),
            code,
        },
        &code_runs,
        &language::PLAIN_TEXT,
    )
    .unwrap();

    let (label_text, label_ranges) =
        marked_text_ranges("pqrs.tuv: «fn»(«Bcd»(«Efgh»)) -> «Ijklm»", false);
    let label_runs = label_ranges
        .into_iter()
        .map(|range| (range, HighlightId::new(0)))
        .collect::<Vec<_>>();

    assert_eq!(
        label,
        CodeLabel::new(label_text, label.filter_range.clone(), label_runs)
    )
}

#[test]
fn test_build_code_label_with_invalid_ranges() {
    use util::test::marked_text_ranges;

    let (code, code_ranges) = marked_text_ranges("const «a»: «B» = '🏀'", false);
    let code_runs = code_ranges
        .into_iter()
        .map(|range| (range, HighlightId::new(0)))
        .collect::<Vec<_>>();

    // A span uses a code range that is invalid because it starts inside of
    // a multi-byte character.
    let label = build_code_label(
        &extension::CodeLabel {
            spans: vec![
                extension::CodeLabelSpan::CodeRange(
                    code.find('B').unwrap()..code.find(" = ").unwrap(),
                ),
                extension::CodeLabelSpan::CodeRange((code.find('🏀').unwrap() + 1)..code.len()),
            ],
            filter_range: 0.."B".len(),
            code,
        },
        &code_runs,
        &language::PLAIN_TEXT,
    );
    assert!(label.is_none());

    // Filter range extends beyond actual text
    let label = build_code_label(
        &extension::CodeLabel {
            spans: vec![extension::CodeLabelSpan::Literal(
                extension::CodeLabelSpanLiteral {
                    text: "abc".into(),
                    highlight_name: Some("type".into()),
                },
            )],
            filter_range: 0..5,
            code: String::new(),
        },
        &code_runs,
        &language::PLAIN_TEXT,
    );
    assert!(label.is_none());
}

#[cfg(test)]
mod tests {
    use super::*;
    use extension::{
        BuildTaskTemplate, Command, Completion, ContextServerConfiguration, DebugAdapterBinary,
        DebugRequest, DebugScenario, DebugTaskDefinition, ExtensionManifest, KeyValueStoreDelegate,
        ProjectDelegate, SlashCommand, SlashCommandArgumentCompletion, SlashCommandOutput,
        StartDebuggingRequestArgumentsRequest, Symbol,
    };
    use gpui::EntityId;
    use serde_json::json;
    use std::sync::Mutex;
    use task::{SpawnInTerminal, ZedDebugConfig};

    struct RecordingExtension {
        manifest: Arc<ExtensionManifest>,
        calls: Mutex<Vec<(LanguageServerName, String, Vec<Value>)>>,
    }

    macro_rules! impl_recording_extension {
        ($(fn $method:ident($($argument:ty),*) -> $output:ty;)*) => {
            #[async_trait]
            impl Extension for RecordingExtension {
                fn manifest(&self) -> Arc<ExtensionManifest> {
                    self.manifest.clone()
                }

                fn work_dir(&self) -> Arc<Path> {
                    Arc::from(Path::new(""))
                }

                async fn language_server_client_command(
                    &self,
                    server: LanguageServerName,
                    command: String,
                    arguments: Vec<Value>,
                ) -> Result<Option<extension::ClientCommand>> {
                    self.calls.lock().expect("lock hook calls").push((server, command, arguments));
                    Ok(Some(extension::ClientCommand::ShowLocations))
                }

                $(
                    async fn $method(&self, $(_: $argument),*) -> Result<$output> {
                        anyhow::bail!("unexpected extension call: {}", stringify!($method))
                    }
                )*
            }
        };
    }

    impl_recording_extension! {
        fn language_server_command(LanguageServerName, LanguageName, Arc<dyn WorktreeDelegate>, EntityId) -> Command;
        fn language_server_initialization_options(LanguageServerName, LanguageName, Arc<dyn WorktreeDelegate>, EntityId) -> Option<String>;
        fn language_server_workspace_configuration(LanguageServerName, Arc<dyn WorktreeDelegate>, EntityId) -> Option<String>;
        fn language_server_initialization_options_schema(LanguageServerName, Arc<dyn WorktreeDelegate>, EntityId) -> Option<String>;
        fn language_server_workspace_configuration_schema(LanguageServerName, Arc<dyn WorktreeDelegate>, EntityId) -> Option<String>;
        fn language_server_additional_initialization_options(LanguageServerName, LanguageServerName, Arc<dyn WorktreeDelegate>, EntityId) -> Option<String>;
        fn language_server_additional_workspace_configuration(LanguageServerName, LanguageServerName, Arc<dyn WorktreeDelegate>, EntityId) -> Option<String>;
        fn labels_for_completions(LanguageServerName, Vec<Completion>) -> Vec<Option<extension::CodeLabel>>;
        fn labels_for_symbols(LanguageServerName, Vec<Symbol>) -> Vec<Option<extension::CodeLabel>>;
        fn complete_slash_command_argument(SlashCommand, Vec<String>) -> Vec<SlashCommandArgumentCompletion>;
        fn run_slash_command(SlashCommand, Vec<String>, Option<Arc<dyn WorktreeDelegate>>) -> SlashCommandOutput;
        fn context_server_command(Arc<str>, Arc<dyn ProjectDelegate>) -> Command;
        fn context_server_configuration(Arc<str>, Arc<dyn ProjectDelegate>) -> Option<ContextServerConfiguration>;
        fn suggest_docs_packages(Arc<str>) -> Vec<String>;
        fn index_docs(Arc<str>, Arc<str>, Arc<dyn KeyValueStoreDelegate>) -> ();
        fn get_dap_binary(Arc<str>, DebugTaskDefinition, Option<PathBuf>, Arc<dyn WorktreeDelegate>) -> DebugAdapterBinary;
        fn dap_request_kind(Arc<str>, Value) -> StartDebuggingRequestArgumentsRequest;
        fn dap_config_to_scenario(ZedDebugConfig) -> DebugScenario;
        fn dap_locator_create_scenario(String, BuildTaskTemplate, String, String) -> Option<DebugScenario>;
        fn run_dap_locator(String, SpawnInTerminal) -> DebugRequest;
    }

    #[test]
    fn client_command_dispatches_only_for_the_declaring_server() {
        let manifest = serde_json::from_value(json!({
            "id": "test",
            "name": "Test",
            "version": "1.0.0",
            "schema_version": 1,
            "language_servers": {
                "declaring": {"client_commands": ["example.show", "example.*"]},
                "other": {"client_commands": ["other.show"]},
                "empty": {"client_commands": []},
                "omitted": {},
            },
        }))
        .expect("parse manifest");
        let extension = Arc::new(RecordingExtension {
            manifest: Arc::new(manifest),
            calls: Mutex::default(),
        });
        let adapter = |name| {
            ExtensionLspAdapter::new(
                extension.clone(),
                LanguageServerName::new_static(name),
                LanguageName::new("Test"),
            )
        };
        let arguments = vec![json!("source")];
        futures::executor::block_on(async {
            for (server, command) in [
                ("declaring", "example"),
                ("declaring", "example.Show"),
                ("declaring", "example.show.more"),
                ("other", "example.show"),
                ("empty", "example.show"),
                ("omitted", "example.show"),
                ("missing", "example.show"),
            ] {
                let result = adapter(server)
                    .client_command(command, &arguments, PathStyle::Unix)
                    .await
                    .expect("check unlisted command");
                assert!(result.is_none(), "dispatched {command} for {server}");
            }
            let result = adapter("declaring")
                .client_command("example.show", &arguments, PathStyle::Unix)
                .await
                .expect("dispatch declared command");
            assert!(matches!(
                result, Some(ClientCommand::ShowLocations(actual)) if actual == arguments
            ));
        });
        assert_eq!(
            extension.calls.lock().expect("lock hook calls").as_slice(),
            [(
                LanguageServerName::new_static("declaring"),
                "example.show".into(),
                arguments
            )],
        );
    }
}
