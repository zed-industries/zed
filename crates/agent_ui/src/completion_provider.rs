use std::cell::RefCell;
use std::cmp::Reverse;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::DEFAULT_THREAD_TITLE;
use crate::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore};
use acp_thread::MentionUri;
use agent_client_protocol::v2::schema as acp;
use anyhow::Result;
use collections::{HashMap, HashSet};
use editor::{CompletionProvider, Editor, code_context_menus::COMPLETION_MENU_MAX_WIDTH};
use fuzzy::{PathMatch, StringMatch, StringMatchCandidate};
use gpui::{
    App, BackgroundExecutor, Entity, Focusable, Hsla, SharedString, Task, WeakEntity, Window,
};
use language::{Buffer, CodeLabel, CodeLabelBuilder, HighlightId};
use lsp::CompletionContext;
use ordered_float::OrderedFloat;
use project::lsp_store::{CompletionDocumentation, SymbolLocation};
use project::{
    Completion, CompletionDisplayOptions, CompletionGroup, CompletionResponse, DiagnosticSummary,
    PathMatchCandidateSet, Project, ProjectPath, Symbol, WorktreeId,
};

use rope::Point;
use settings::Settings;
use terminal::terminal_settings::TerminalSettings;
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use text::{Anchor, ToOffset as _, ToPoint as _};
use ui::IconName;
use ui::prelude::*;
use util::ResultExt as _;
use util::disambiguate::compute_disambiguation_details;
use util::paths::PathStyle;
use util::rel_path::RelPath;
use util::truncate_and_remove_front;
use workspace::Workspace;

use crate::AgentPanel;
use crate::mention_set::MentionSet;
use crate::message_editor::{MessageEditor, MessageEditorEvent, SharedSessionCapabilities};

#[derive(Clone)]
pub(crate) enum AgentContextSelection {
    Editor(Vec<(Entity<Buffer>, Range<text::Anchor>)>),
    Terminal(Vec<String>),
}

#[derive(Clone)]
pub(crate) enum AgentContextSource {
    Editor(WeakEntity<Editor>),
    TerminalView(WeakEntity<TerminalView>),
    TerminalPanel,
}

impl AgentContextSource {
    pub(crate) fn read_selection(
        &self,
        workspace: &Workspace,
        include_current_line: bool,
        cx: &mut App,
    ) -> Option<AgentContextSelection> {
        match self {
            Self::Editor(handle) => {
                let editor = handle.upgrade()?;
                let ranges = editor_selection_ranges(&editor, include_current_line, cx);
                (!ranges.is_empty()).then_some(AgentContextSelection::Editor(ranges))
            }
            Self::TerminalView(handle) => {
                let terminal_view = handle.upgrade()?;
                terminal_view_selection(&terminal_view, cx)
                    .map(|text| AgentContextSelection::Terminal(vec![text]))
            }
            Self::TerminalPanel => {
                let panel = workspace.panel::<TerminalPanel>(cx)?;
                let selections = panel.read(cx).terminal_selections(cx);
                (!selections.is_empty()).then_some(AgentContextSelection::Terminal(selections))
            }
        }
    }

    pub(crate) fn from_focused(workspace: &Workspace, window: &Window, cx: &App) -> Option<Self> {
        if let Some(agent_panel) = workspace.panel::<AgentPanel>(cx)
            && agent_panel.focus_handle(cx).contains_focused(window, cx)
        {
            return None;
        }

        if let Some(active_item) = workspace.active_item(cx) {
            if let Some(editor) = active_item.act_as::<Editor>(cx) {
                if editor.focus_handle(cx).is_focused(window) {
                    return Some(Self::Editor(editor.downgrade()));
                }
            } else if let Some(terminal_view) = active_item.act_as::<TerminalView>(cx)
                && terminal_view.focus_handle(cx).is_focused(window)
            {
                return Some(Self::TerminalView(terminal_view.downgrade()));
            }
        }

        if let Some(panel) = workspace.panel::<TerminalPanel>(cx)
            && panel.focus_handle(cx).contains_focused(window, cx)
        {
            return Some(Self::TerminalPanel);
        }

        None
    }

    pub(crate) fn from_active(workspace: &Workspace, cx: &App) -> Option<Self> {
        if let Some(active_item) = workspace.active_item(cx) {
            if let Some(editor) = active_item.act_as::<Editor>(cx) {
                return Some(Self::Editor(editor.downgrade()));
            } else if let Some(terminal_view) = active_item.act_as::<TerminalView>(cx) {
                return Some(Self::TerminalView(terminal_view.downgrade()));
            }
        }
        if terminal_panel_dock_is_open(workspace, cx) {
            return Some(Self::TerminalPanel);
        }
        None
    }

    pub(crate) fn exists(&self, workspace: &Workspace, cx: &App) -> bool {
        match self {
            Self::Editor(handle) => handle.upgrade().is_some(),
            Self::TerminalView(handle) => handle.upgrade().is_some(),
            Self::TerminalPanel => terminal_panel_dock_is_open(workspace, cx),
        }
    }
}

fn terminal_panel_dock_is_open(workspace: &Workspace, cx: &App) -> bool {
    if workspace.panel::<TerminalPanel>(cx).is_none() {
        return false;
    }
    let position = TerminalSettings::get_global(cx).dock.into();
    workspace.dock_at_position(position).read(cx).is_open()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptContextEntry {
    Mode(PromptContextType),
    Selection,
}

impl PromptContextEntry {
    pub fn keyword(&self) -> &'static str {
        match self {
            Self::Mode(mode) => mode.keyword(),
            Self::Selection => "selection",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptContextType {
    File,
    Symbol,
    Fetch,
    Thread,
    Skill,
    Diagnostics,
    BranchDiff,
}

/// A slash command that runs a local UI action against the conversation
/// (sending feedback) instead of being sent to the agent as part of a prompt.
/// Each variant maps to a method on `ThreadView`; the completion provider only
/// surfaces them and emits an event, while `ThreadView` performs the actual
/// work (see `handle_message_editor_event`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptLocalCommand {
    ThumbsUp,
    ThumbsDown,
}

impl PromptLocalCommand {
    pub fn keyword(&self) -> &'static str {
        match self {
            Self::ThumbsUp => "helpful",
            Self::ThumbsDown => "not-helpful",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::ThumbsUp => "Positive Feedback",
            Self::ThumbsDown => "Negative Feedback",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::ThumbsUp => {
                "Rate this response as helpful. Sends the current conversation to the Zed team."
            }
            Self::ThumbsDown => {
                "Rate this response as not helpful. Sends the current conversation to the Zed team."
            }
        }
    }

    pub fn icon(&self) -> IconName {
        match self {
            Self::ThumbsUp => IconName::ThumbsUp,
            Self::ThumbsDown => IconName::ThumbsDown,
        }
    }
}

impl TryFrom<&str> for PromptContextType {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "file" => Ok(Self::File),
            "symbol" => Ok(Self::Symbol),
            "fetch" => Ok(Self::Fetch),
            "thread" => Ok(Self::Thread),
            "skill" => Ok(Self::Skill),
            "diagnostics" => Ok(Self::Diagnostics),
            "diff" => Ok(Self::BranchDiff),
            _ => Err(format!("Invalid context picker mode: {}", value)),
        }
    }
}

impl PromptContextType {
    pub fn keyword(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Symbol => "symbol",
            Self::Fetch => "fetch",
            Self::Thread => "thread",
            Self::Skill => "skill",
            Self::Diagnostics => "diagnostics",
            Self::BranchDiff => "branch diff",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::File => "Files & Directories",
            Self::Symbol => "Symbols",
            Self::Fetch => "Fetch",
            Self::Thread => "Threads",
            Self::Skill => "Skills",
            Self::Diagnostics => "Diagnostics",
            Self::BranchDiff => "Branch Diff",
        }
    }

    pub fn icon(&self) -> IconName {
        match self {
            Self::File => IconName::File,
            Self::Symbol => IconName::Code,
            Self::Fetch => IconName::ToolWeb,
            Self::Thread => IconName::Thread,
            Self::Skill => IconName::Sparkle,
            Self::Diagnostics => IconName::Warning,
            Self::BranchDiff => IconName::GitBranch,
        }
    }
}

pub(crate) enum Match {
    File(FileMatch),
    Symbol(SymbolMatch),
    Thread(SessionMatch),
    RecentThread(SessionMatch),
    Fetch(SharedString),
    Skill(AvailableSkill),
    Entry(EntryMatch),
    BranchDiff(BranchDiffMatch),
}

#[derive(Debug, Clone)]
pub struct BranchDiffMatch {
    pub base_ref: SharedString,
}

impl Match {
    pub fn score(&self) -> f64 {
        match self {
            Match::File(file) => file.mat.score,
            Match::Entry(mode) => mode.mat.as_ref().map(|mat| mat.score).unwrap_or(1.),
            Match::Thread(_) => 1.,
            Match::RecentThread(_) => 1.,
            Match::Symbol(_) => 1.,
            Match::Skill(_) => 1.,
            Match::Fetch(_) => 1.,
            Match::BranchDiff(_) => 1.,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionMatch {
    session_id: acp::SessionId,
    title: SharedString,
}

pub struct EntryMatch {
    mat: Option<StringMatch>,
    entry: PromptContextEntry,
}

fn session_title(title: Option<SharedString>) -> SharedString {
    title
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| SharedString::new_static(DEFAULT_THREAD_TITLE))
}

#[derive(Debug, Clone)]
pub struct AvailableSkill {
    pub name: Arc<str>,
    pub description: Arc<str>,
    /// Scope prefix for this skill: empty for global skills, or the
    /// worktree root name for project-local skills.
    pub source: SharedString,
    pub skill_file_path: PathBuf,
    pub warning: Option<SharedString>,
}

fn skill_completion_icon_path(
    skill: &AvailableSkill,
    uri: &MentionUri,
    cx: &mut App,
) -> SharedString {
    if skill.warning.is_some() {
        IconName::Warning.path().into()
    } else {
        uri.icon_path(cx)
    }
}

fn skill_completion_icon_color(skill: &AvailableSkill, cx: &App) -> Option<Hsla> {
    skill.warning.is_some().then(|| cx.theme().status().warning)
}

fn skill_completion_documentation(skill: &AvailableSkill) -> CompletionDocumentation {
    let text = match &skill.warning {
        Some(warning) => warning.clone(),
        None => skill.description.to_string().into(),
    };
    CompletionDocumentation::MultiLinePlainText(text)
}

#[derive(Debug, Clone)]
pub struct AvailableCommand {
    pub name: Arc<str>,
    pub documentation: CompletionDocumentation,
    pub requires_argument: bool,
    /// Source category used to group the command in the slash popup. `None`
    /// means the command came from an external ACP agent.
    pub category: Option<acp_thread::CommandCategory>,
}

impl AvailableCommand {
    fn category_order(&self) -> u8 {
        match self.category {
            Some(acp_thread::CommandCategory::Native) => 0,
            Some(acp_thread::CommandCategory::Mcp) => 1,
            None => 2,
        }
    }

    /// Completion group key and header label for this command's category.
    fn group(&self) -> CompletionGroup {
        let (key, label) = match self.category {
            Some(acp_thread::CommandCategory::Native) => ("commands", "Commands"),
            Some(acp_thread::CommandCategory::Mcp) => ("mcp-commands", "MCP Server Commands"),
            None => ("acp-commands", "Commands"),
        };
        CompletionGroup {
            key: key.into(),
            label: Some(label.into()),
        }
    }
}

#[derive(Debug, Clone)]
enum SlashCompletionCandidate {
    Skill(AvailableSkill),
    Command(AvailableCommand),
    LocalCommand(PromptLocalCommand),
}

impl SlashCompletionCandidate {
    fn name(&self) -> &str {
        match self {
            Self::Skill(skill) => &skill.name,
            Self::Command(command) => &command.name,
            Self::LocalCommand(command) => command.keyword(),
        }
    }
}

/// Stable group identity for a slash completion: skills are one group, commands
/// are grouped by category. This identifies which section header an entry sits
/// under; the order the groups appear in is decided by relevance (see
/// [`group_by_relevance`]).
fn slash_completion_group_key(candidate: &SlashCompletionCandidate) -> u32 {
    match candidate {
        SlashCompletionCandidate::Skill(_) => 0,
        SlashCompletionCandidate::Command(command) => 1 + command.category_order() as u32,
        SlashCompletionCandidate::LocalCommand(_) => 4,
    }
}

/// Reorders `items` (which must already be in relevance/score order, best
/// first) so that each group's entries stay contiguous while the groups
/// themselves are ordered by their best-ranked member. The sort is stable, so
/// within a group the original order is preserved.
fn group_by_relevance<T>(items: &mut [T], group_key: impl Fn(&T) -> u32) {
    let mut group_best_rank: collections::HashMap<u32, usize> = collections::HashMap::default();
    for (rank, item) in items.iter().enumerate() {
        group_best_rank.entry(group_key(item)).or_insert(rank);
    }
    items.sort_by_key(|item| group_best_rank[&group_key(item)]);
}

pub(super) struct PromptCompletionProvider {
    message_editor: WeakEntity<MessageEditor>,
    session_capabilities: SharedSessionCapabilities,
    mention_set: Entity<MentionSet>,
    local_commands: RefCell<Vec<PromptLocalCommand>>,
    workspace: WeakEntity<Workspace>,
}

impl PromptCompletionProvider {
    pub(super) fn new(
        message_editor: WeakEntity<MessageEditor>,
        session_capabilities: SharedSessionCapabilities,
        mention_set: Entity<MentionSet>,
        workspace: WeakEntity<Workspace>,
    ) -> Self {
        Self {
            message_editor,
            session_capabilities,
            mention_set,
            local_commands: RefCell::default(),
            workspace,
        }
    }

    pub(super) fn set_local_commands(&self, commands: Vec<PromptLocalCommand>) {
        self.local_commands.replace(commands);
    }

    pub(super) fn supports_context(&self, mode: PromptContextType, cx: &App) -> bool {
        match mode {
            PromptContextType::File | PromptContextType::Symbol => true,
            PromptContextType::Thread => {
                self.mention_set.read(cx).has_thread_store()
                    && self.session_capabilities.read().supports_embedded_context()
            }
            PromptContextType::Fetch
            | PromptContextType::Skill
            | PromptContextType::Diagnostics
            | PromptContextType::BranchDiff => {
                self.session_capabilities.read().supports_embedded_context()
            }
        }
    }

    fn completion_for_entry(
        entry: PromptContextEntry,
        source_range: Range<Anchor>,
        message_editor: &WeakEntity<MessageEditor>,
        workspace: &Entity<Workspace>,
        cx: &mut App,
    ) -> Option<Completion> {
        match entry {
            PromptContextEntry::Mode(mode) => Some(Completion {
                replace_range: source_range,
                new_text: format!("@{} ", mode.keyword()),
                label: CodeLabel::plain(mode.label().to_string(), None),
                icon_path: Some(mode.icon().path().into()),
                icon_color: None,
                documentation: None,
                source: project::CompletionSource::Custom,
                match_start: None,
                snippet_deduplication_key: None,
                insert_text_mode: None,
                // This ensures that when a user accepts this completion, the
                // completion menu will still be shown after "@category " is
                // inserted
                confirm: Some(Arc::new(|_, _, _| true)),
                group: None,
            }),
            PromptContextEntry::Selection => {
                let selection = workspace.update(cx, |workspace, cx| {
                    AgentContextSource::from_active(workspace, cx)?
                        .read_selection(workspace, false, cx)
                })?;
                Some(MessageEditor::completion_for_selection(
                    message_editor.clone(),
                    source_range,
                    selection,
                ))
            }
        }
    }

    fn completion_for_thread(
        session_id: acp::SessionId,
        title: Option<SharedString>,
        source_range: Range<Anchor>,
        recent: bool,
        message_editor: WeakEntity<MessageEditor>,
        cx: &mut App,
    ) -> Completion {
        let title = session_title(title);
        let uri = MentionUri::Thread {
            id: session_id,
            name: title.to_string(),
        };

        let icon_for_completion = if recent {
            IconName::HistoryRerun.path().into()
        } else {
            uri.icon_path(cx)
        };

        let new_text = format!("{} ", uri.as_link());

        let new_text_len = new_text.len();
        Completion {
            replace_range: source_range.clone(),
            new_text,
            label: CodeLabel::plain(title.to_string(), None),
            documentation: None,
            insert_text_mode: None,
            source: project::CompletionSource::Custom,
            match_start: None,
            snippet_deduplication_key: None,
            icon_path: Some(icon_for_completion),
            icon_color: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                title,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        }
    }

    fn completion_for_skill(
        skill: AvailableSkill,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        cx: &mut App,
    ) -> Completion {
        let uri = MentionUri::Skill {
            name: skill.name.to_string(),
            source: skill.source.to_string(),
            skill_file_path: skill.skill_file_path.clone(),
        };
        let new_text = format!("{} ", uri.as_link());
        let new_text_len = new_text.len();
        let icon_path = skill_completion_icon_path(&skill, &uri, cx);
        let crease_text: SharedString = uri.name().into();
        let source_highlight_id = cx
            .theme()
            .syntax()
            .highlight_id("variable")
            .map(HighlightId::new);
        let label = build_skill_label(&skill, source_highlight_id);
        Completion {
            replace_range: source_range.clone(),
            new_text,
            label,
            documentation: Some(skill_completion_documentation(&skill)),
            insert_text_mode: None,
            source: project::CompletionSource::Custom,
            match_start: None,
            snippet_deduplication_key: None,
            icon_path: Some(icon_path),
            icon_color: skill_completion_icon_color(&skill, cx),
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                crease_text,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        }
    }

    fn completion_for_path(
        project_path: ProjectPath,
        path_prefix: &RelPath,
        is_recent: bool,
        is_directory: bool,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        project: &Entity<Project>,
        label_max_chars: usize,
        cx: &mut App,
    ) -> Option<Completion> {
        let path_style = project.read(cx).path_style(cx);
        let (file_name, directory) =
            extract_file_name_and_directory(&project_path.path, path_prefix, path_style);

        let label = build_code_label_for_path(
            &file_name,
            directory.as_ref().map(|s| s.as_ref()),
            None,
            label_max_chars,
            cx,
        );

        let abs_path = project.read(cx).absolute_path(&project_path, cx)?;

        let uri = if is_directory {
            MentionUri::Directory { abs_path }
        } else {
            MentionUri::File { abs_path }
        };

        let crease_icon_path = uri.icon_path(cx);
        let completion_icon_path = if is_recent {
            IconName::HistoryRerun.path().into()
        } else {
            crease_icon_path
        };

        let new_text = format!("{} ", uri.as_link());
        let new_text_len = new_text.len();
        Some(Completion {
            replace_range: source_range.clone(),
            new_text,
            label,
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(completion_icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                file_name,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        })
    }

    fn completion_for_symbol(
        symbol: Symbol,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        project: &Entity<Project>,
        distinguishing_paths: &HashMap<(String, PathBuf), String>,
        label_max_chars: usize,
        cx: &mut App,
    ) -> Option<Completion> {
        let abs_path = symbol_abs_path(&symbol, project, cx)?;
        let file_name = match &symbol.path {
            SymbolLocation::InProject(project_path) => {
                project_path.path.file_name()?.to_string().into()
            }
            SymbolLocation::OutsideProject { abs_path, .. } => {
                abs_path.file_name().map(|f| f.to_string_lossy())?
            }
        };

        // Distinguishing paths are already shortened, and truncating their front would remove the
        // directory that sets them apart.
        let (path, path_max_chars) =
            match distinguishing_paths.get(&(symbol.name.clone(), abs_path.clone())) {
                Some(path) => (path.as_str(), usize::MAX),
                None => (file_name.as_ref(), label_max_chars),
            };
        let label = build_code_label_for_path(
            &symbol.name,
            Some(path),
            Some(symbol.range.start.0.row + 1),
            path_max_chars,
            cx,
        );

        let uri = MentionUri::Symbol {
            abs_path,
            name: symbol.name.clone(),
            line_range: symbol.range.start.0.row..=symbol.range.end.0.row,
        };
        let new_text = format!("{} ", uri.as_link());
        let new_text_len = new_text.len();
        let icon_path = uri.icon_path(cx);
        Some(Completion {
            replace_range: source_range.clone(),
            new_text,
            label,
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                symbol.name.into(),
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        })
    }

    fn completion_for_fetch(
        source_range: Range<Anchor>,
        url_to_fetch: SharedString,
        message_editor: WeakEntity<MessageEditor>,
        cx: &mut App,
    ) -> Option<Completion> {
        let new_text = format!("@fetch {} ", url_to_fetch);
        let url_to_fetch = url::Url::parse(url_to_fetch.as_ref())
            .or_else(|_| url::Url::parse(&format!("https://{url_to_fetch}")))
            .ok()?;
        let mention_uri = MentionUri::Fetch {
            url: url_to_fetch.clone(),
        };
        let icon_path = mention_uri.icon_path(cx);
        Some(Completion {
            replace_range: source_range.clone(),
            new_text: new_text.clone(),
            label: CodeLabel::plain(url_to_fetch.to_string(), None),
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                url_to_fetch.to_string().into(),
                source_range.start,
                new_text.len() - 1,
                mention_uri,
            )),
            group: None,
        })
    }

    fn completion_for_diagnostics(
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        project: &Entity<Project>,
        cx: &mut App,
    ) -> Vec<Completion> {
        let summary = project.read(cx).diagnostic_summary(false, cx);
        if summary.error_count == 0 && summary.warning_count == 0 {
            return Vec::new();
        }
        let icon_path = MentionUri::Diagnostics {
            include_errors: true,
            include_warnings: false,
        }
        .icon_path(cx);

        let mut completions = Vec::new();

        let cases = [
            (summary.error_count > 0, true, false),
            (summary.warning_count > 0, false, true),
            (
                summary.error_count > 0 && summary.warning_count > 0,
                true,
                true,
            ),
        ];

        for (condition, include_errors, include_warnings) in cases {
            if condition {
                completions.push(Self::build_diagnostics_completion(
                    diagnostics_submenu_label(summary, include_errors, include_warnings),
                    source_range.clone(),
                    message_editor.clone(),
                    icon_path.clone(),
                    include_errors,
                    include_warnings,
                    summary,
                ));
            }
        }

        completions
    }

    fn build_diagnostics_completion(
        menu_label: String,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        icon_path: SharedString,
        include_errors: bool,
        include_warnings: bool,
        summary: DiagnosticSummary,
    ) -> Completion {
        let uri = MentionUri::Diagnostics {
            include_errors,
            include_warnings,
        };
        let crease_text = diagnostics_crease_label(summary, include_errors, include_warnings);
        let display_text = format!("@{}", crease_text);
        let new_text = format!("[{}]({}) ", display_text, uri.to_uri());
        let new_text_len = new_text.len();
        Completion {
            replace_range: source_range.clone(),
            new_text,
            label: CodeLabel::plain(menu_label, None),
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                crease_text,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        }
    }

    fn build_branch_diff_completion(
        base_ref: SharedString,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        cx: &mut App,
    ) -> Completion {
        let uri = MentionUri::GitDiff {
            base_ref: base_ref.to_string(),
        };
        let crease_text: SharedString = format!("Branch Diff (vs {})", base_ref).into();
        let display_text = format!("@{}", crease_text);
        let new_text = format!("[{}]({}) ", display_text, uri.to_uri());
        let new_text_len = new_text.len();
        let icon_path = uri.icon_path(cx);

        Completion {
            replace_range: source_range.clone(),
            new_text,
            label: CodeLabel::plain(crease_text.to_string(), None),
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                crease_text,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        }
    }

    fn completion_for_slash_candidate(
        candidate: SlashCompletionCandidate,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        argument: Option<&str>,
        cx: &mut App,
    ) -> Completion {
        // Group the results while the user is completing a command name.
        let show_section_headers = argument.is_none();
        match candidate {
            SlashCompletionCandidate::Skill(skill) => Completion {
                group: show_section_headers.then(|| CompletionGroup {
                    key: "skills".into(),
                    label: Some("Skills".into()),
                }),
                ..Self::completion_for_skill(skill, source_range, message_editor, cx)
            },
            SlashCompletionCandidate::Command(command) => {
                let label = CodeLabel::plain(command.name.to_string(), None);
                let new_text = format!("/{} {}", command.name, argument.unwrap_or_default());

                let is_missing_argument = command.requires_argument && argument.is_none();
                let group = show_section_headers.then(|| command.group());

                let icon_path = (command.category == Some(acp_thread::CommandCategory::Native)
                    && command.name.as_ref() == agent::COMPACT_COMMAND_NAME)
                    .then(|| IconName::Compact.path().into());

                Completion {
                    replace_range: source_range,
                    new_text,
                    label,
                    documentation: Some(command.documentation),
                    source: project::CompletionSource::Custom,
                    icon_path,
                    icon_color: None,
                    match_start: None,
                    snippet_deduplication_key: None,
                    insert_text_mode: None,
                    confirm: Some(Arc::new(move |intent, _window, cx| {
                        if !is_missing_argument
                            && !intent.is_compose()
                            && let Some(editor) = message_editor.upgrade()
                        {
                            cx.defer(move |cx| editor.update(cx, |editor, cx| editor.send(cx)));
                        }
                        false
                    })),
                    group,
                }
            }
            SlashCompletionCandidate::LocalCommand(command) => {
                let group = show_section_headers.then(|| CompletionGroup {
                    key: "local-commands".into(),
                    label: Some("Actions".into()),
                });

                Completion {
                    replace_range: source_range,
                    // Local commands aren't part of the prompt;
                    // confirming one clears the typed text
                    // rather than leaving `/keyword` behind.
                    new_text: String::new(),
                    label: CodeLabel::plain(command.label().to_string(), None),
                    documentation: Some(CompletionDocumentation::MultiLinePlainText(
                        command.description().into(),
                    )),
                    source: project::CompletionSource::Custom,
                    icon_path: Some(command.icon().path().into()),
                    icon_color: None,
                    match_start: None,
                    snippet_deduplication_key: None,
                    insert_text_mode: None,
                    confirm: Some(Arc::new(move |intent, _window, cx| {
                        if !intent.is_compose()
                            && let Some(editor) = message_editor.upgrade()
                        {
                            cx.defer(move |cx| {
                                editor.update(cx, |_, cx| {
                                    cx.emit(MessageEditorEvent::LocalCommandInvoked(command))
                                })
                            });
                        }
                        false
                    })),
                    group,
                }
            }
        }
    }

    fn search_slash_commands(
        &self,
        query: String,
        cx: &mut App,
    ) -> Task<Vec<SlashCompletionCandidate>> {
        // A paste can trigger completions from inside a message-editor update.
        // Defer the event that starts the skill scan until that update finishes.
        if let Some(editor) = self.message_editor.upgrade() {
            cx.defer(move |cx| {
                editor.update(cx, |_, cx| {
                    cx.emit(MessageEditorEvent::SlashAutocompleteOpened)
                });
            });
        }
        let capabilities = self.session_capabilities.read();
        let candidates: Vec<_> = capabilities
            .completion_commands()
            .into_iter()
            .map(SlashCompletionCandidate::Command)
            .chain(
                capabilities
                    .available_skills()
                    .iter()
                    .cloned()
                    .map(SlashCompletionCandidate::Skill),
            )
            .chain(
                self.local_commands
                    .borrow()
                    .iter()
                    .copied()
                    .map(SlashCompletionCandidate::LocalCommand),
            )
            .collect();
        if candidates.is_empty() {
            return Task::ready(Vec::new());
        }

        cx.spawn(async move |cx| {
            let string_match_candidates = candidates
                .iter()
                .enumerate()
                .map(|(id, candidate)| StringMatchCandidate::new(id, candidate.name()))
                .collect::<Vec<_>>();

            let matches = fuzzy::match_strings(
                Arc::new(string_match_candidates),
                &query,
                false,
                true,
                100,
                Default::default(),
                cx.background_executor().clone(),
            )
            .await;

            matches
                .into_iter()
                .map(|mat| candidates[mat.candidate_id].clone())
                .collect()
        })
    }

    fn fetch_branch_diff_match(
        &self,
        workspace: &Entity<Workspace>,
        cx: &mut App,
    ) -> Option<Task<Option<BranchDiffMatch>>> {
        let project = workspace.read(cx).project().clone();
        let repo = project.read(cx).active_repository(cx)?;

        let default_branch_receiver = repo.update(cx, |repo, _| repo.default_branch(true));

        Some(cx.spawn(async move |_cx| {
            let base_ref = default_branch_receiver
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten()?;

            Some(BranchDiffMatch { base_ref })
        }))
    }

    fn search_mentions(
        &self,
        mode: Option<PromptContextType>,
        query: String,
        cancellation_flag: Arc<AtomicBool>,
        cx: &mut App,
    ) -> Task<Vec<Match>> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(Vec::default());
        };
        match mode {
            Some(PromptContextType::File) => {
                let search_files_task = search_files(query, cancellation_flag, &workspace, cx);
                cx.background_spawn(async move {
                    search_files_task
                        .await
                        .into_iter()
                        .map(Match::File)
                        .collect()
                })
            }

            Some(PromptContextType::Symbol) => {
                let search_symbols_task = search_symbols(query, cancellation_flag, &workspace, cx);
                cx.background_spawn(async move {
                    search_symbols_task
                        .await
                        .into_iter()
                        .map(Match::Symbol)
                        .collect()
                })
            }

            Some(PromptContextType::Thread) => {
                let sessions = collect_session_matches(cx);
                if !sessions.is_empty() {
                    let search_task =
                        filter_sessions_by_query(query, cancellation_flag, sessions, cx);
                    cx.spawn(async move |_cx| {
                        search_task.await.into_iter().map(Match::Thread).collect()
                    })
                } else {
                    Task::ready(Vec::new())
                }
            }

            Some(PromptContextType::Fetch) => {
                if !query.is_empty() {
                    Task::ready(vec![Match::Fetch(query.into())])
                } else {
                    Task::ready(Vec::new())
                }
            }

            Some(PromptContextType::Skill) => {
                let skills = self.session_capabilities.read().available_skills().to_vec();
                let search_skills_task = search_skills(query, cancellation_flag, skills, cx);
                cx.background_spawn(async move {
                    search_skills_task
                        .await
                        .into_iter()
                        .map(Match::Skill)
                        .collect::<Vec<_>>()
                })
            }

            Some(PromptContextType::Diagnostics) => Task::ready(Vec::new()),

            Some(PromptContextType::BranchDiff) => Task::ready(Vec::new()),

            None if query.is_empty() => {
                let recent_task = self.recent_context_picker_entries(&workspace, cx);
                let entries = self
                    .available_context_picker_entries(&workspace, cx)
                    .into_iter()
                    .map(|mode| {
                        Match::Entry(EntryMatch {
                            entry: mode,
                            mat: None,
                        })
                    })
                    .collect::<Vec<_>>();

                let branch_diff_task = if self.supports_context(PromptContextType::BranchDiff, cx) {
                    self.fetch_branch_diff_match(&workspace, cx)
                } else {
                    None
                };

                cx.spawn(async move |_cx| {
                    let mut matches = recent_task.await;
                    matches.extend(entries);

                    if let Some(branch_diff_task) = branch_diff_task {
                        if let Some(branch_diff_match) = branch_diff_task.await {
                            matches.push(Match::BranchDiff(branch_diff_match));
                        }
                    }

                    matches
                })
            }
            None => {
                let executor = cx.background_executor().clone();

                let search_files_task =
                    search_files(query.clone(), cancellation_flag, &workspace, cx);

                let entries = self.available_context_picker_entries(&workspace, cx);
                let entry_candidates = entries
                    .iter()
                    .enumerate()
                    .map(|(ix, entry)| StringMatchCandidate::new(ix, entry.keyword()))
                    .collect::<Vec<_>>();

                let branch_diff_task = if self.supports_context(PromptContextType::BranchDiff, cx) {
                    self.fetch_branch_diff_match(&workspace, cx)
                } else {
                    None
                };

                cx.spawn(async move |cx| {
                    let mut matches = search_files_task
                        .await
                        .into_iter()
                        .map(Match::File)
                        .collect::<Vec<_>>();

                    let entry_matches = fuzzy::match_strings(
                        Arc::new(entry_candidates),
                        &query,
                        false,
                        true,
                        100,
                        Default::default(),
                        executor,
                    )
                    .await;

                    matches.extend(entry_matches.into_iter().map(|mat| {
                        Match::Entry(EntryMatch {
                            entry: entries[mat.candidate_id],
                            mat: Some(mat),
                        })
                    }));

                    if let Some(branch_diff_task) = branch_diff_task {
                        let branch_diff_keyword = PromptContextType::BranchDiff.keyword();
                        let branch_diff_matches = fuzzy::match_strings(
                            Arc::new(vec![StringMatchCandidate::new(0, branch_diff_keyword)]),
                            &query,
                            false,
                            true,
                            1,
                            Default::default(),
                            cx.background_executor().clone(),
                        )
                        .await;

                        if !branch_diff_matches.is_empty() {
                            if let Some(branch_diff_match) = branch_diff_task.await {
                                matches.push(Match::BranchDiff(branch_diff_match));
                            }
                        }
                    }

                    matches.sort_by(|a, b| {
                        b.score()
                            .partial_cmp(&a.score())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });

                    matches
                })
            }
        }
    }

    fn recent_context_picker_entries(
        &self,
        workspace: &Entity<Workspace>,
        cx: &mut App,
    ) -> Task<Vec<Match>> {
        let mut recent = Vec::with_capacity(6);

        let mut mentions = self
            .mention_set
            .read_with(cx, |store, _cx| store.mentions());
        let workspace = workspace.read(cx);
        let project = workspace.project().read(cx);
        let include_root_name = workspace.visible_worktrees(cx).count() > 1;

        if let Some(agent_panel) = workspace.panel::<AgentPanel>(cx)
            && let Some(thread) = agent_panel.read(cx).active_agent_thread(cx)
            && let Some(title) = thread.read(cx).title()
        {
            mentions.insert(MentionUri::Thread {
                id: thread.read(cx).session_id().clone(),
                name: title.to_string(),
            });
        }

        recent.extend(
            workspace
                .recent_navigation_history_iter(cx)
                .filter(|(_, abs_path)| {
                    abs_path.as_ref().is_none_or(|path| {
                        !mentions.contains(&MentionUri::File {
                            abs_path: path.clone(),
                        })
                    })
                })
                .take(4)
                .filter_map(|(project_path, _)| {
                    project
                        .worktree_for_id(project_path.worktree_id, cx)
                        .map(|worktree| {
                            let path_prefix = if include_root_name {
                                worktree.read(cx).root_name().into()
                            } else {
                                RelPath::empty_arc()
                            };
                            Match::File(FileMatch {
                                mat: fuzzy::PathMatch {
                                    score: 1.,
                                    positions: Vec::new(),
                                    worktree_id: project_path.worktree_id.to_usize(),
                                    path: project_path.path,
                                    path_prefix,
                                    is_dir: false,
                                    distance_to_relative_ancestor: 0,
                                },
                                is_recent: true,
                            })
                        })
                }),
        );

        if !self.supports_context(PromptContextType::Thread, cx) {
            return Task::ready(recent);
        }

        let sessions = collect_session_matches(cx);
        const RECENT_COUNT: usize = 2;
        recent.extend(
            sessions
                .into_iter()
                .filter(|session| {
                    let uri = MentionUri::Thread {
                        id: session.session_id.clone(),
                        name: session.title.to_string(),
                    };
                    !mentions.contains(&uri)
                })
                .take(RECENT_COUNT)
                .map(Match::RecentThread),
        );

        Task::ready(recent)
    }

    fn available_context_picker_entries(
        &self,
        workspace: &Entity<Workspace>,
        cx: &mut App,
    ) -> Vec<PromptContextEntry> {
        let mut entries = vec![
            PromptContextEntry::Mode(PromptContextType::File),
            PromptContextEntry::Mode(PromptContextType::Symbol),
        ];

        if self.supports_context(PromptContextType::Thread, cx) {
            entries.push(PromptContextEntry::Mode(PromptContextType::Thread));
        }

        let has_active_selection = workspace.update(cx, |workspace, cx| {
            AgentContextSource::from_active(workspace, cx)
                .and_then(|source| source.read_selection(workspace, false, cx))
                .is_some()
        });
        if has_active_selection {
            entries.push(PromptContextEntry::Selection);
        }

        if self.supports_context(PromptContextType::Skill, cx)
            && !self
                .session_capabilities
                .read()
                .available_skills()
                .is_empty()
        {
            entries.push(PromptContextEntry::Mode(PromptContextType::Skill));
        }

        if self.supports_context(PromptContextType::Fetch, cx) {
            entries.push(PromptContextEntry::Mode(PromptContextType::Fetch));
        }

        if self.supports_context(PromptContextType::Diagnostics, cx) {
            let summary = workspace
                .read(cx)
                .project()
                .read(cx)
                .diagnostic_summary(false, cx);
            if summary.error_count > 0 || summary.warning_count > 0 {
                entries.push(PromptContextEntry::Mode(PromptContextType::Diagnostics));
            }
        }

        entries
    }
}

impl CompletionProvider for PromptCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: Anchor,
        _trigger: CompletionContext,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        let buffer = buffer.read(cx);
        let position = buffer_position.to_point(buffer);
        let line_start = Point::new(position.row, 0);
        let offset_to_line = buffer.point_to_offset(line_start);
        let state = buffer
            .text_for_range(line_start..position)
            .lines()
            .next()
            .and_then(|line| {
                PromptCompletion::try_parse(line, offset_to_line, |mode| {
                    self.supports_context(mode, cx)
                })
            });
        let Some(state) = state else {
            return Task::ready(Ok(Vec::new()));
        };

        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(Ok(Vec::new()));
        };

        let project = workspace.read(cx).project().clone();
        let snapshot = buffer.snapshot();
        let source_range = snapshot.anchor_before(state.source_range().start)
            ..snapshot.anchor_after(state.source_range().end);

        let message_editor = self.message_editor.clone();
        match state {
            PromptCompletion::SlashCommand(SlashCommandCompletion {
                command, argument, ..
            }) => {
                let search_task = self.search_slash_commands(command.unwrap_or_default(), cx);
                cx.spawn(async move |_editor, cx| {
                    let mut slash_candidates = search_task.await;
                    // Rank the groups by their best fuzzy match so that the first item
                    // stays selected when the menu adds section headers.
                    group_by_relevance(&mut slash_candidates, slash_completion_group_key);
                    let completions = cx.update(|cx| {
                        slash_candidates
                            .into_iter()
                            .map(|candidate| {
                                Self::completion_for_slash_candidate(
                                    candidate,
                                    source_range.clone(),
                                    message_editor.clone(),
                                    argument.as_deref(),
                                    cx,
                                )
                            })
                            .collect()
                    });

                    Ok(vec![CompletionResponse {
                        completions,
                        display_options: CompletionDisplayOptions {
                            dynamic_width: true,
                        },
                        is_incomplete: true,
                    }])
                })
            }
            PromptCompletion::Mention(MentionCompletion { mode, argument, .. }) => {
                if let Some(PromptContextType::Diagnostics) = mode {
                    if argument.is_some() {
                        return Task::ready(Ok(Vec::new()));
                    }

                    let completions = Self::completion_for_diagnostics(
                        source_range.clone(),
                        message_editor.clone(),
                        &project,
                        cx,
                    );
                    if !completions.is_empty() {
                        return Task::ready(Ok(vec![CompletionResponse {
                            completions,
                            display_options: CompletionDisplayOptions::default(),
                            is_incomplete: false,
                        }]));
                    }
                }

                let show_section_headers = mode.is_none() && argument.is_none();
                let query = argument.unwrap_or_default();
                let search_task =
                    self.search_mentions(mode, query, Arc::<AtomicBool>::default(), cx);

                // Calculate maximum characters available for the full label (file_name + space + directory)
                // based on maximum menu width after accounting for padding, spacing, and icon width
                let label_max_chars = {
                    // Base06 left padding + Base06 gap + Base06 right padding + icon width
                    let used_pixels = DynamicSpacing::Base06.px(cx) * 3.0
                        + IconSize::XSmall.rems() * window.rem_size();

                    let style = window.text_style();
                    let font_id = window.text_system().resolve_font(&style.font());
                    let font_size = TextSize::Small.rems(cx).to_pixels(window.rem_size());

                    // Fallback em_width of 10px matches file_finder.rs fallback for TextSize::Small
                    let em_width = cx
                        .text_system()
                        .em_width(font_id, font_size)
                        .unwrap_or(px(10.0));

                    // Calculate available pixels for text (file_name + directory)
                    // Using max width since dynamic_width allows the menu to expand up to this
                    let available_pixels = COMPLETION_MENU_MAX_WIDTH - used_pixels;

                    // Convert to character count (total available for file_name + directory)
                    (f32::from(available_pixels) / f32::from(em_width)) as usize
                };

                cx.spawn(async move |_, cx| {
                    let mut matches = search_task.await;
                    if show_section_headers {
                        matches.sort_by_key(|mat| match mat {
                            Match::File(FileMatch {
                                is_recent: true, ..
                            })
                            | Match::RecentThread(_) => 0,
                            Match::Entry(_) | Match::BranchDiff(_) => 1,
                            _ => 2,
                        });
                    }

                    let completions = cx.update(|cx| {
                        let symbols = matches
                            .iter()
                            .filter_map(|mat| match mat {
                                Match::Symbol(SymbolMatch { symbol }) => Some((
                                    symbol.name.clone(),
                                    symbol_abs_path(symbol, &project, cx)?,
                                )),
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        let distinguishing_paths = distinguishing_symbol_paths(
                            &symbols,
                            project.read(cx).path_style(cx),
                            label_max_chars,
                        );

                        matches
                            .into_iter()
                            .filter_map(|mat| {
                                let group = if show_section_headers {
                                    match &mat {
                                        Match::File(FileMatch {
                                            is_recent: true, ..
                                        })
                                        | Match::RecentThread(_) => Some(CompletionGroup {
                                            key: "recent".into(),
                                            label: None,
                                        }),
                                        Match::Entry(_) | Match::BranchDiff(_) => {
                                            Some(CompletionGroup {
                                                key: "context".into(),
                                                label: None,
                                            })
                                        }
                                        _ => None,
                                    }
                                } else {
                                    None
                                };
                                let mut completion = match mat {
                                    Match::File(FileMatch { mat, is_recent }) => {
                                        let project_path = ProjectPath {
                                            worktree_id: WorktreeId::from_usize(mat.worktree_id),
                                            path: mat.path.clone(),
                                        };

                                        // If path is empty, this means we're matching with the root directory itself
                                        // so we use the path_prefix as the name
                                        let path_prefix = if mat.path.is_empty() {
                                            project
                                                .read(cx)
                                                .worktree_for_id(project_path.worktree_id, cx)
                                                .map(|wt| wt.read(cx).root_name().into())
                                                .unwrap_or_else(|| mat.path_prefix.clone())
                                        } else {
                                            mat.path_prefix.clone()
                                        };

                                        Self::completion_for_path(
                                            project_path,
                                            &path_prefix,
                                            is_recent,
                                            mat.is_dir,
                                            source_range.clone(),
                                            message_editor.clone(),
                                            &project,
                                            label_max_chars,
                                            cx,
                                        )
                                    }
                                    Match::Symbol(SymbolMatch { symbol, .. }) => {
                                        Self::completion_for_symbol(
                                            symbol,
                                            source_range.clone(),
                                            message_editor.clone(),
                                            &project,
                                            &distinguishing_paths,
                                            label_max_chars,
                                            cx,
                                        )
                                    }
                                    Match::Thread(thread) => Some(Self::completion_for_thread(
                                        thread.session_id,
                                        Some(thread.title),
                                        source_range.clone(),
                                        false,
                                        message_editor.clone(),
                                        cx,
                                    )),
                                    Match::RecentThread(thread) => {
                                        Some(Self::completion_for_thread(
                                            thread.session_id,
                                            Some(thread.title),
                                            source_range.clone(),
                                            true,
                                            message_editor.clone(),
                                            cx,
                                        ))
                                    }
                                    Match::Skill(skill) => Some(Self::completion_for_skill(
                                        skill,
                                        source_range.clone(),
                                        message_editor.clone(),
                                        cx,
                                    )),
                                    Match::Fetch(url) => Self::completion_for_fetch(
                                        source_range.clone(),
                                        url,
                                        message_editor.clone(),
                                        cx,
                                    ),
                                    Match::Entry(EntryMatch { entry, .. }) => {
                                        Self::completion_for_entry(
                                            entry,
                                            source_range.clone(),
                                            &message_editor,
                                            &workspace,
                                            cx,
                                        )
                                    }
                                    Match::BranchDiff(branch_diff) => {
                                        Some(Self::build_branch_diff_completion(
                                            branch_diff.base_ref,
                                            source_range.clone(),
                                            message_editor.clone(),
                                            cx,
                                        ))
                                    }
                                };
                                if let Some(completion) = &mut completion {
                                    completion.group = group;
                                }
                                completion
                            })
                            .collect::<Vec<_>>()
                    });

                    Ok(vec![CompletionResponse {
                        completions,
                        display_options: CompletionDisplayOptions {
                            dynamic_width: true,
                        },
                        // Since this does its own filtering (see `filter_completions()` returns false),
                        // there is no benefit to computing whether this set of completions is incomplete.
                        is_incomplete: true,
                    }])
                })
            }
        }
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<language::Buffer>,
        position: language::Anchor,
        _text: &str,
        _trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        let buffer = buffer.read(cx);
        let position = position.to_point(buffer);
        let line_start = Point::new(position.row, 0);
        let offset_to_line = buffer.point_to_offset(line_start);
        let mut lines = buffer.text_for_range(line_start..position).lines();
        if let Some(line) = lines.next() {
            PromptCompletion::try_parse(line, offset_to_line, |mode| {
                self.supports_context(mode, cx)
            })
            .filter(|completion| {
                // Right now we don't support completing arguments of slash commands
                let is_slash_command_with_argument = matches!(
                    completion,
                    PromptCompletion::SlashCommand(SlashCommandCompletion {
                        argument: Some(_),
                        ..
                    })
                );
                !is_slash_command_with_argument
            })
            .map(|completion| {
                completion.source_range().start <= offset_to_line + position.column as usize
                    && completion.source_range().end >= offset_to_line + position.column as usize
            })
            .unwrap_or(false)
        } else {
            false
        }
    }

    fn sort_completions(&self) -> bool {
        false
    }

    fn filter_completions(&self) -> bool {
        false
    }
}

#[derive(Debug, PartialEq)]
enum PromptCompletion {
    SlashCommand(SlashCommandCompletion),
    Mention(MentionCompletion),
}

impl PromptCompletion {
    fn source_range(&self) -> Range<usize> {
        match self {
            Self::SlashCommand(completion) => completion.source_range.clone(),
            Self::Mention(completion) => completion.source_range.clone(),
        }
    }

    fn try_parse(
        line: &str,
        offset_to_line: usize,
        supports_context: impl FnOnce(PromptContextType) -> bool,
    ) -> Option<Self> {
        if line.contains('@') {
            if let Some(mention) =
                MentionCompletion::try_parse(line, offset_to_line, supports_context)
            {
                return Some(Self::Mention(mention));
            }
        }
        SlashCommandCompletion::try_parse(line, offset_to_line).map(Self::SlashCommand)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct SlashCommandCompletion {
    pub source_range: Range<usize>,
    pub command: Option<String>,
    pub argument: Option<String>,
}

impl SlashCommandCompletion {
    pub fn try_parse(line: &str, offset_to_line: usize) -> Option<Self> {
        let mut last_command_start = None;
        for (idx, _) in line.rmatch_indices('/') {
            if line[idx + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace())
            {
                continue;
            }

            if idx > 0
                && line[..idx]
                    .chars()
                    .last()
                    .is_some_and(|c| !c.is_whitespace())
            {
                continue;
            }

            last_command_start = Some(idx);
            break;
        }

        let last_command_start = last_command_start?;
        let last_command = &line[last_command_start + 1..];

        let mut argument = None;
        let mut command = None;
        if let Some((command_text, args)) = last_command.split_once(char::is_whitespace) {
            if !args.is_empty() {
                argument = Some(args.trim_end().to_string());
            }
            command = Some(command_text.to_string());
        } else if !last_command.is_empty() {
            command = Some(last_command.to_string());
        };

        Some(Self {
            source_range: last_command_start + offset_to_line
                ..line
                    .rfind(|c: char| !c.is_whitespace())
                    .unwrap_or_else(|| line.len())
                    + 1
                    + offset_to_line,
            command,
            argument,
        })
    }
}

#[derive(Debug, Default, PartialEq)]
struct MentionCompletion {
    source_range: Range<usize>,
    mode: Option<PromptContextType>,
    argument: Option<String>,
}

impl MentionCompletion {
    fn try_parse(
        line: &str,
        offset_to_line: usize,
        supports_context: impl FnOnce(PromptContextType) -> bool,
    ) -> Option<Self> {
        // Find the rightmost '@' that has a boundary before it and no whitespace immediately after.
        // A boundary is the start of the line, whitespace, or an opening bracket.
        let mut last_mention_start = None;
        for (idx, _) in line.rmatch_indices('@') {
            // No whitespace immediately after '@'.
            if line[idx + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace())
            {
                continue;
            }

            if idx > 0
                && line[..idx]
                    .chars()
                    .last()
                    .is_some_and(|c| !c.is_whitespace() && !matches!(c, '(' | '[' | '{'))
            {
                continue;
            }

            last_mention_start = Some(idx);
            break;
        }

        let last_mention_start = last_mention_start?;

        let rest_of_line = &line[last_mention_start + 1..];

        let mut mode = None;
        let mut argument = None;

        let mut parts = rest_of_line.split_whitespace();
        let mut end = last_mention_start + 1;

        if let Some(mode_text) = parts.next() {
            // Safe since we check no leading whitespace above
            end += mode_text.len();

            if let Some(parsed_mode) = PromptContextType::try_from(mode_text).ok()
                && supports_context(parsed_mode)
            {
                mode = Some(parsed_mode);
            } else {
                argument = Some(mode_text.to_string());
            }
            match rest_of_line[mode_text.len()..].find(|c: char| !c.is_whitespace()) {
                Some(whitespace_count) => {
                    if let Some(argument_text) = parts.next() {
                        // If mode wasn't recognized but we have an argument, don't suggest completions
                        // (e.g. '@something word')
                        if mode.is_none() && !argument_text.is_empty() {
                            return None;
                        }

                        argument = Some(argument_text.to_string());
                        end += whitespace_count + argument_text.len();
                    }
                }
                None => {
                    // Rest of line is entirely whitespace
                    end += rest_of_line.len() - mode_text.len();
                }
            }
        }

        Some(Self {
            source_range: last_mention_start + offset_to_line..end + offset_to_line,
            mode,
            argument,
        })
    }
}

fn diagnostics_label(
    summary: DiagnosticSummary,
    include_errors: bool,
    include_warnings: bool,
) -> String {
    let mut parts = Vec::new();

    if include_errors && summary.error_count > 0 {
        parts.push(format!(
            "{} {}",
            summary.error_count,
            pluralize("error", summary.error_count)
        ));
    }

    if include_warnings && summary.warning_count > 0 {
        parts.push(format!(
            "{} {}",
            summary.warning_count,
            pluralize("warning", summary.warning_count)
        ));
    }

    if parts.is_empty() {
        return "Diagnostics".into();
    }

    let body = if parts.len() == 2 {
        format!("{} and {}", parts[0], parts[1])
    } else {
        parts
            .pop()
            .expect("at least one part present after non-empty check")
    };

    format!("Diagnostics: {body}")
}

fn diagnostics_submenu_label(
    summary: DiagnosticSummary,
    include_errors: bool,
    include_warnings: bool,
) -> String {
    match (include_errors, include_warnings) {
        (true, true) => format!(
            "{} {} & {} {}",
            summary.error_count,
            pluralize("error", summary.error_count),
            summary.warning_count,
            pluralize("warning", summary.warning_count)
        ),
        (true, _) => format!(
            "{} {}",
            summary.error_count,
            pluralize("error", summary.error_count)
        ),
        (_, true) => format!(
            "{} {}",
            summary.warning_count,
            pluralize("warning", summary.warning_count)
        ),
        _ => "Diagnostics".into(),
    }
}

fn diagnostics_crease_label(
    summary: DiagnosticSummary,
    include_errors: bool,
    include_warnings: bool,
) -> SharedString {
    diagnostics_label(summary, include_errors, include_warnings).into()
}

pub(crate) fn pluralize(noun: &str, count: usize) -> String {
    if count == 1 {
        noun.to_string()
    } else {
        format!("{noun}s")
    }
}

pub(crate) fn search_files(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Task<Vec<FileMatch>> {
    if query.is_empty() {
        let workspace = workspace.read(cx);
        let project = workspace.project().read(cx);
        let visible_worktrees = workspace.visible_worktrees(cx).collect::<Vec<_>>();
        let include_root_name = visible_worktrees.len() > 1;

        let recent_matches = workspace
            .recent_navigation_history(Some(10), cx)
            .into_iter()
            .map(|(project_path, _)| {
                let path_prefix = if include_root_name {
                    project
                        .worktree_for_id(project_path.worktree_id, cx)
                        .map(|wt| wt.read(cx).root_name().into())
                        .unwrap_or_else(|| RelPath::empty_arc())
                } else {
                    RelPath::empty_arc()
                };

                FileMatch {
                    mat: PathMatch {
                        score: 0.,
                        positions: Vec::new(),
                        worktree_id: project_path.worktree_id.to_usize(),
                        path: project_path.path,
                        path_prefix,
                        distance_to_relative_ancestor: 0,
                        is_dir: false,
                    },
                    is_recent: true,
                }
            });

        let file_matches = visible_worktrees.into_iter().flat_map(|worktree| {
            let worktree = worktree.read(cx);
            let path_prefix: Arc<RelPath> = if include_root_name {
                worktree.root_name().into()
            } else {
                RelPath::empty_arc()
            };
            worktree.entries(false, 0).map(move |entry| FileMatch {
                mat: PathMatch {
                    score: 0.,
                    positions: Vec::new(),
                    worktree_id: worktree.id().to_usize(),
                    path: entry.path.clone(),
                    path_prefix: path_prefix.clone(),
                    distance_to_relative_ancestor: 0,
                    is_dir: entry.is_dir(),
                },
                is_recent: false,
            })
        });

        Task::ready(recent_matches.chain(file_matches).collect())
    } else {
        let workspace = workspace.read(cx);
        let relative_to = workspace
            .recent_navigation_history_iter(cx)
            .next()
            .map(|(path, _)| path.path);
        let worktrees = workspace
            .project()
            .read(cx)
            .worktree_store()
            .read(cx)
            .visible_worktrees_and_single_files(cx)
            .collect::<Vec<_>>();
        let include_root_name = worktrees.len() > 1;
        let candidate_sets = worktrees
            .into_iter()
            .map(|worktree| {
                let worktree = worktree.read(cx);

                PathMatchCandidateSet {
                    snapshot: worktree.snapshot(),
                    include_ignored: worktree.root_entry().is_some_and(|entry| entry.is_ignored),
                    include_root_name,
                    candidates: project::Candidates::Entries,
                }
            })
            .collect::<Vec<_>>();

        let executor = cx.background_executor().clone();
        cx.foreground_executor().spawn(async move {
            fuzzy::match_path_sets(
                candidate_sets,
                query.as_str(),
                &relative_to,
                false,
                100,
                cancellation_flag,
                executor,
            )
            .await
            .into_iter()
            .map(|mat| FileMatch {
                mat,
                is_recent: false,
            })
            .collect::<Vec<_>>()
        })
    }
}

pub(crate) fn search_symbols(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    workspace: &Entity<Workspace>,
    cx: &mut App,
) -> Task<Vec<SymbolMatch>> {
    let symbols_task = workspace.update(cx, |workspace, cx| {
        workspace
            .project()
            .update(cx, |project, cx| project.symbols(&query, cx))
    });
    let project = workspace.read(cx).project().clone();
    cx.spawn(async move |cx| {
        let Some(symbols) = symbols_task.await.log_err() else {
            return Vec::new();
        };
        let (visible_match_candidates, external_match_candidates): (Vec<_>, Vec<_>) = project
            .update(cx, |project, cx| {
                symbols
                    .iter()
                    .enumerate()
                    .map(|(id, symbol)| StringMatchCandidate::new(id, symbol.label.filter_text()))
                    .partition(|candidate| match &symbols[candidate.id].path {
                        SymbolLocation::InProject(project_path) => project
                            .entry_for_path(project_path, cx)
                            .is_some_and(|e| !e.is_ignored),
                        SymbolLocation::OutsideProject { .. } => false,
                    })
            });
        // Try to support rust-analyzer's path based symbols feature which
        // allows to search by rust path syntax, in that case we only want to
        // filter names by the last segment
        // Ideally this was a first class LSP feature (rich queries)
        let query = query
            .rsplit_once("::")
            .map_or(&*query, |(_, suffix)| suffix)
            .to_owned();
        // Note if you make changes to this filtering below, also change `project_symbols::ProjectSymbolsDelegate::filter`
        const MAX_MATCHES: usize = 100;
        let mut visible_matches = fuzzy::match_strings(
            Arc::new(visible_match_candidates),
            &query,
            false,
            true,
            MAX_MATCHES,
            cancellation_flag.clone(),
            cx.background_executor().clone(),
        )
        .await;
        let mut external_matches = fuzzy::match_strings(
            Arc::new(external_match_candidates),
            &query,
            false,
            true,
            MAX_MATCHES - visible_matches.len().min(MAX_MATCHES),
            cancellation_flag,
            cx.background_executor().clone(),
        )
        .await;
        let sort_key_for_match = |mat: &StringMatch| {
            let symbol = &symbols[mat.candidate_id];
            (Reverse(OrderedFloat(mat.score)), symbol.label.filter_text())
        };

        visible_matches.sort_unstable_by_key(sort_key_for_match);
        external_matches.sort_unstable_by_key(sort_key_for_match);
        let mut matches = visible_matches;
        matches.append(&mut external_matches);

        matches
            .into_iter()
            .map(|mut mat| {
                let symbol = symbols[mat.candidate_id].clone();
                let filter_start = symbol.label.filter_range.start;
                for position in &mut mat.positions {
                    *position += filter_start;
                }
                SymbolMatch { symbol }
            })
            .collect()
    })
}

fn collect_session_matches(cx: &App) -> Vec<SessionMatch> {
    let Some(store) = ThreadMetadataStore::try_global(cx) else {
        return Vec::new();
    };
    let mut entries: Vec<&ThreadMetadata> = store
        .read(cx)
        .entries()
        .filter(|t| !t.archived && t.agent_id == *agent::ZED_AGENT_ID)
        .collect();
    entries.sort_by_key(|t| Reverse(t.updated_at));
    entries
        .into_iter()
        .map(|metadata| {
            let info = acp_thread::AgentSessionInfo::from(metadata);
            SessionMatch {
                session_id: info.session_id,
                title: session_title(info.title),
            }
        })
        .collect()
}

fn filter_sessions_by_query(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    sessions: Vec<SessionMatch>,
    cx: &mut App,
) -> Task<Vec<SessionMatch>> {
    if query.is_empty() {
        return Task::ready(sessions);
    }
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        filter_sessions(query, cancellation_flag, sessions, executor).await
    })
}

async fn filter_sessions(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    sessions: Vec<SessionMatch>,
    executor: BackgroundExecutor,
) -> Vec<SessionMatch> {
    let titles = sessions
        .iter()
        .map(|session| session.title.clone())
        .collect::<Vec<_>>();
    let candidates = titles
        .iter()
        .enumerate()
        .map(|(id, title)| StringMatchCandidate::new(id, title.as_ref()))
        .collect::<Vec<_>>();
    let matches = fuzzy::match_strings(
        Arc::new(candidates),
        &query,
        false,
        true,
        100,
        cancellation_flag,
        executor,
    )
    .await;

    matches
        .into_iter()
        .map(|mat| sessions[mat.candidate_id].clone())
        .collect()
}

pub(crate) fn search_skills(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    skills: Vec<AvailableSkill>,
    cx: &mut App,
) -> Task<Vec<AvailableSkill>> {
    if skills.is_empty() {
        return Task::ready(Vec::new());
    }
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        let candidates = skills
            .iter()
            .enumerate()
            .map(|(id, skill)| StringMatchCandidate::new(id, &skill.name))
            .collect::<Vec<_>>();
        let matches = fuzzy::match_strings(
            Arc::new(candidates),
            &query,
            false,
            true,
            100,
            cancellation_flag,
            executor,
        )
        .await;
        matches
            .into_iter()
            .map(|mat| skills[mat.candidate_id].clone())
            .collect()
    })
}

pub struct SymbolMatch {
    pub symbol: Symbol,
}

pub struct FileMatch {
    pub mat: PathMatch,
    pub is_recent: bool,
}

pub fn extract_file_name_and_directory(
    path: &RelPath,
    path_prefix: &RelPath,
    path_style: PathStyle,
) -> (SharedString, Option<SharedString>) {
    // If path is empty, this means we're matching with the root directory itself
    // so we use the path_prefix as the name
    if path.is_empty() && !path_prefix.is_empty() {
        return (path_prefix.display(path_style).to_string().into(), None);
    }

    let full_path = path_prefix.join(path);
    let file_name = full_path.file_name().unwrap_or_default();
    let display_path = full_path.display(path_style);
    let (directory, file_name) = display_path.split_at(display_path.len() - file_name.len());
    (
        file_name.to_string().into(),
        Some(SharedString::new(directory)).filter(|dir| !dir.is_empty()),
    )
}

/// Build the autocomplete-popup label for a slash menu item, appending
/// the item origin after the name when one is present and non-empty.
/// The suffix is styled with the muted `variable` highlight and excluded
/// from the fuzzy filter range so typing the source doesn't match the entry.
fn build_skill_label(
    skill: &AvailableSkill,
    source_highlight_id: Option<HighlightId>,
) -> CodeLabel {
    let name = &skill.name;
    let source = &skill.source;
    if source.is_empty() {
        return CodeLabel::plain(name.to_string(), None);
    }
    let mut builder = CodeLabelBuilder::default();
    builder.push_str(name, None);
    builder.push_str(" ", None);
    builder.push_str(source, source_highlight_id);
    // The filter range defaults to the entire label after `build()`,
    // which would let the source text participate in fuzzy filtering.
    // Slash commands are matched up-front in `search_slash_commands`
    // against the command name, and the editor doesn't re-filter
    // (`filter_completions()` is false), so this is mostly defensive
    // — but it keeps the displayed filter consistent with what we
    // actually matched against.
    builder.respan_filter_range(Some(name));
    builder.build()
}

fn build_code_label_for_path(
    file: &str,
    directory: Option<&str>,
    line_number: Option<u32>,
    label_max_chars: usize,
    cx: &App,
) -> CodeLabel {
    let variable_highlight_id = cx
        .theme()
        .syntax()
        .highlight_id("variable")
        .map(HighlightId::new);
    let mut label = CodeLabelBuilder::default();

    label.push_str(file, None);
    label.push_str(" ", None);

    if let Some(directory) = directory {
        let file_name_chars = file.chars().count();
        // Account for: file_name + space (ellipsis is handled by truncate_and_remove_front)
        let directory_max_chars = label_max_chars
            .saturating_sub(file_name_chars)
            .saturating_sub(1);
        let truncated_directory = truncate_and_remove_front(directory, directory_max_chars.max(5));
        label.push_str(&truncated_directory, variable_highlight_id);
    }
    if let Some(line_number) = line_number {
        label.push_str(&format!(" L{}", line_number), variable_highlight_id);
    }
    label.build()
}

fn symbol_abs_path(symbol: &Symbol, project: &Entity<Project>, cx: &App) -> Option<PathBuf> {
    match &symbol.path {
        SymbolLocation::InProject(project_path) => project.read(cx).absolute_path(project_path, cx),
        SymbolLocation::OutsideProject { abs_path, .. } => Some(PathBuf::from(abs_path.as_ref())),
    }
}

/// Returns the paths to show for symbols, given as `(name, absolute path)`, that share both their
/// name and their file name with a symbol in another file. Symbols that are already
/// distinguishable by file name are omitted.
fn distinguishing_symbol_paths(
    symbols: &[(String, PathBuf)],
    path_style: PathStyle,
    label_max_chars: usize,
) -> HashMap<(String, PathBuf), String> {
    let separator = path_style.primary_separator();

    // The paths may belong to a remote host with a different path style, so they can't be split
    // with `Path::components`. Splitting the text also keeps the Windows drive, which can be the
    // only difference between two paths.
    let mut seen = HashSet::default();
    let symbols = symbols
        .iter()
        .filter(|symbol| seen.insert(*symbol))
        .map(|symbol| {
            let components = symbol
                .1
                .to_string_lossy()
                .split(path_style.separators_ch())
                .filter(|component| !component.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>();
            (symbol, components)
        })
        .collect::<Vec<_>>();

    let path_suffix = |components: &[String], detail: usize| {
        let skipped = components.len().saturating_sub(detail + 1);
        components.iter().skip(skipped).cloned().collect::<Vec<_>>()
    };
    let details = compute_disambiguation_details(&symbols, |(symbol, components), detail| {
        (symbol.0.clone(), path_suffix(components, detail))
    });
    let mut clashing_symbols = HashMap::<_, Vec<_>>::default();
    for ((symbol, components), detail) in symbols.iter().zip(details) {
        if detail == 0 {
            continue;
        }
        let mut directories = path_suffix(components, detail);
        let Some(file_name) = directories.pop() else {
            continue;
        };
        clashing_symbols
            .entry((&symbol.0, file_name))
            .or_default()
            .push((*symbol, directories.join(separator)));
    }

    let mut paths = HashMap::default();
    for ((name, file_name), symbols) in clashing_symbols {
        let other_chars = name.chars().count() + 1 + separator.len() + file_name.chars().count();
        let directories = symbols
            .iter()
            .map(|(_, directories)| directories.as_str())
            .collect::<Vec<_>>();
        let directories =
            shorten_distinct_texts(&directories, label_max_chars.saturating_sub(other_chars));
        for ((symbol, _), directories) in symbols.into_iter().zip(directories) {
            paths.insert(
                symbol.clone(),
                format!("{directories}{separator}{file_name}"),
            );
        }
    }
    paths
}

/// Shortens distinct texts to about `max_chars` each, so that they remain distinct.
///
/// Every text keeps its start and each place where it begins to differ from another text. Two
/// texts differ from any third text at the same places up to where they differ from each other, and
/// all texts use the same lengths, so they're shortened identically up to their first difference,
/// which is visible in both.
fn shorten_distinct_texts(texts: &[&str], max_chars: usize) -> Vec<String> {
    // With less room than this, it's better to let the menu cut off what follows the texts.
    const MIN_CHARS: usize = 16;
    let max_chars = max_chars.max(MIN_CHARS);

    let texts = texts
        .iter()
        .map(|text| text.chars().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let differences = texts
        .iter()
        .map(|text| {
            texts
                .iter()
                .filter(|other_text| *other_text != text)
                .map(|other_text| {
                    text.iter()
                        .zip(other_text)
                        .take_while(|(char, other_char)| char == other_char)
                        .count()
                })
                .filter(|difference| *difference > 0)
                .collect::<HashSet<_>>()
        })
        .collect::<Vec<_>>();

    let max_differences = differences.iter().map(HashSet::len).max().unwrap_or(0);
    let difference_len = (max_chars / (max_differences + 1))
        .saturating_sub(1)
        .clamp(2, 12);
    // Leave room for an ellipsis after the start and after each difference.
    let start_len = (max_chars - 1).saturating_sub(max_differences * (difference_len + 1));

    texts
        .iter()
        .zip(differences)
        .map(|(text, differences)| {
            if text.len() <= max_chars {
                return text.iter().collect();
            }
            let mut shortened = String::new();
            let mut is_omitting = false;
            for (index, char) in text.iter().enumerate() {
                let is_visible = index < start_len
                    || differences
                        .iter()
                        .any(|start| (*start..*start + difference_len).contains(&index));
                if is_visible {
                    shortened.push(*char);
                } else if !is_omitting {
                    shortened.push('…');
                }
                is_omitting = !is_visible;
            }
            shortened
        })
        .collect()
}

fn terminal_view_selection(terminal_view: &Entity<TerminalView>, cx: &App) -> Option<String> {
    terminal_view
        .read(cx)
        .terminal()
        .read(cx)
        .selection_text()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn editor_selection_ranges(
    editor: &Entity<Editor>,
    include_current_line: bool,
    cx: &mut App,
) -> Vec<(Entity<Buffer>, Range<text::Anchor>)> {
    editor.update(cx, |editor, cx| {
        let selections = editor.selections.all_adjusted(&editor.display_snapshot(cx));

        let multi_buffer = editor.buffer().read(cx);
        let multi_buffer_snapshot = multi_buffer.snapshot(cx);

        let non_empty_rows: collections::HashSet<u32> = selections
            .iter()
            .filter(|s| !s.is_empty())
            .flat_map(|s| s.start.row..=s.end.row)
            .collect();

        let mut seen_current_line_rows = collections::HashSet::default();
        let mut results = Vec::new();

        for s in selections {
            if s.is_empty() {
                if !include_current_line
                    || non_empty_rows.contains(&s.start.row)
                    || !seen_current_line_rows.insert(s.start.row)
                {
                    continue;
                }
                let Some((buffer, anchor)) = multi_buffer.text_anchor_for_position(s.start, cx)
                else {
                    continue;
                };
                let buffer_snapshot = buffer.read(cx).snapshot();
                let row = anchor.to_point(&buffer_snapshot).row;
                let line_start = text::Point::new(row, 0);
                let line_end = text::Point::new(row, buffer_snapshot.line_len(row));
                let start = buffer_snapshot.anchor_after(line_start);
                let end = buffer_snapshot.anchor_before(line_end);
                if start.to_offset(&buffer_snapshot) == end.to_offset(&buffer_snapshot) {
                    continue;
                }
                results.push((buffer, start..end));
            } else {
                let mb_start = multi_buffer_snapshot.anchor_after(s.start);
                let mb_end = multi_buffer_snapshot.anchor_before(s.end);
                let Some((start_buffer, start)) =
                    multi_buffer.text_anchor_for_position(mb_start, cx)
                else {
                    continue;
                };
                let Some((end_buffer, end)) = multi_buffer.text_anchor_for_position(mb_end, cx)
                else {
                    continue;
                };
                if start_buffer != end_buffer {
                    continue;
                }
                let buffer_snapshot = start_buffer.read(cx).snapshot();
                if start.to_offset(&buffer_snapshot) == end.to_offset(&buffer_snapshot) {
                    continue;
                }
                results.push((start_buffer, start..end));
            }
        }

        results
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[test]
    fn test_prompt_completion_parse() {
        let supports_context =
            |mode| matches!(mode, PromptContextType::File | PromptContextType::Symbol);

        assert_eq!(
            PromptCompletion::try_parse("/", 0, supports_context),
            Some(PromptCompletion::SlashCommand(SlashCommandCompletion {
                source_range: 0..1,
                command: None,
                argument: None,
            }))
        );

        assert_eq!(
            PromptCompletion::try_parse("@", 0, supports_context),
            Some(PromptCompletion::Mention(MentionCompletion {
                source_range: 0..1,
                mode: None,
                argument: None,
            }))
        );

        assert_eq!(
            PromptCompletion::try_parse("/test @file", 0, supports_context),
            Some(PromptCompletion::Mention(MentionCompletion {
                source_range: 6..11,
                mode: Some(PromptContextType::File),
                argument: None,
            }))
        );
    }

    #[test]
    fn test_slash_command_completion_parse() {
        assert_eq!(
            SlashCommandCompletion::try_parse("/", 0),
            Some(SlashCommandCompletion {
                source_range: 0..1,
                command: None,
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help", 0),
            Some(SlashCommandCompletion {
                source_range: 0..5,
                command: Some("help".to_string()),
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help ", 0),
            Some(SlashCommandCompletion {
                source_range: 0..5,
                command: Some("help".to_string()),
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help arg1", 0),
            Some(SlashCommandCompletion {
                source_range: 0..10,
                command: Some("help".to_string()),
                argument: Some("arg1".to_string()),
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help arg1 arg2", 0),
            Some(SlashCommandCompletion {
                source_range: 0..15,
                command: Some("help".to_string()),
                argument: Some("arg1 arg2".to_string()),
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/拿不到命令 拿不到命令 ", 0),
            Some(SlashCommandCompletion {
                source_range: 0..30,
                command: Some("拿不到命令".to_string()),
                argument: Some("拿不到命令".to_string()),
            })
        );

        assert_eq!(SlashCommandCompletion::try_parse("Lorem Ipsum", 0), None);

        assert_eq!(
            SlashCommandCompletion::try_parse("Lorem /", 0),
            Some(SlashCommandCompletion {
                source_range: 6..7,
                command: None,
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("Lorem /help", 0),
            Some(SlashCommandCompletion {
                source_range: 6..11,
                command: Some("help".to_string()),
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("Lorem /help /test", 0),
            Some(SlashCommandCompletion {
                source_range: 12..17,
                command: Some("test".to_string()),
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help", 10),
            Some(SlashCommandCompletion {
                source_range: 10..15,
                command: Some("help".to_string()),
                argument: None,
            })
        );

        assert_eq!(SlashCommandCompletion::try_parse("Lorem/", 0), None);

        assert_eq!(SlashCommandCompletion::try_parse("/ ", 0), None);
    }

    #[test]
    fn test_section_headers_visible_until_argument() {
        // Section headers stay visible while the user narrows the command name
        // (`/`, `/comp`, `/compact `) and only disappear once they start typing
        // the command's argument, where category grouping no longer applies.
        let show_section_headers = |input: &str| {
            SlashCommandCompletion::try_parse(input, 0)
                .unwrap()
                .argument
                .is_none()
        };

        assert!(show_section_headers("/"));
        assert!(show_section_headers("/comp"));
        assert!(show_section_headers("/compact"));
        assert!(show_section_headers("/compact "));
        assert!(!show_section_headers("/compact now"));
    }

    #[test]
    fn test_group_by_relevance_floats_best_group_and_keeps_groups_contiguous() {
        // Items arrive in fuzzy-score order (best first). The group containing
        // the best match floats to the top, groups stay contiguous, and the
        // within-group order is preserved.
        let mut items = [
            ("compact", 1u32),  // best match, group 1
            ("skill-a", 0u32),  // group 0
            ("deploy", 2u32),   // group 2
            ("skill-b", 0u32),  // group 0 (after skill-a in score order)
            ("native-b", 1u32), // group 1 (after compact)
        ];
        group_by_relevance(&mut items, |(_, key)| *key);
        let order: Vec<&str> = items.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            order,
            vec!["compact", "native-b", "skill-a", "skill-b", "deploy"]
        );

        // When the best match is a skill, the skill group leads instead.
        let mut items = [("skill-a", 0u32), ("compact", 1u32)];
        group_by_relevance(&mut items, |(_, key)| *key);
        let order: Vec<&str> = items.iter().map(|(name, _)| *name).collect();
        assert_eq!(order, vec!["skill-a", "compact"]);
    }

    #[track_caller]
    fn assert_symbol_paths(
        path_style: PathStyle,
        label_max_chars: usize,
        expected: &[(&str, &str, Option<&str>)],
    ) {
        let symbols = expected
            .iter()
            .map(|(name, path, _)| (name.to_string(), PathBuf::from(path)))
            .collect::<Vec<_>>();
        let paths = distinguishing_symbol_paths(&symbols, path_style, label_max_chars);
        let actual = symbols
            .iter()
            .map(|symbol| paths.get(symbol).map(String::as_str))
            .collect::<Vec<_>>();
        let expected = expected.iter().map(|(.., path)| *path).collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_distinguishing_symbol_paths() {
        assert_symbol_paths(
            PathStyle::Unix,
            80,
            &[
                // Same symbol and file name: add only as many directories as needed.
                ("run", "/p/src/agents.py", Some("src/agents.py")),
                ("run", "/p/code/agents.py", Some("code/agents.py")),
                ("run", "/p/a/lib/agents.py", Some("a/lib/agents.py")),
                ("run", "/p/b/lib/agents.py", Some("b/lib/agents.py")),
                // A different file name or symbol name is already distinguishable.
                ("run", "/p/src/main.py", None),
                ("stop", "/p/src/agents.py", None),
                // Several symbols in one file are told apart by line number.
                ("init", "/p/src/agents.py", None),
                ("init", "/p/src/agents.py", None),
            ],
        );
    }

    #[test]
    fn test_distinguishing_symbol_paths_differing_only_by_windows_drive() {
        assert_symbol_paths(
            PathStyle::Windows,
            80,
            &[
                ("run", r"C:\proj\src\x.txt", Some(r"C:\proj\src\x.txt")),
                ("run", r"D:\proj\src\x.txt", Some(r"D:\proj\src\x.txt")),
            ],
        );
    }

    #[test]
    fn test_distinguishing_symbol_paths_survive_shortening() {
        #[track_caller]
        fn assert_distinct_when_shortened(directories: &[&str]) {
            let label_max_chars = 40;
            let symbols = directories
                .iter()
                .map(|directory| {
                    let path = PathBuf::from(format!("/p/{directory}/agents.py"));
                    ("run".to_string(), path)
                })
                .collect::<Vec<_>>();
            let paths = distinguishing_symbol_paths(&symbols, PathStyle::Unix, label_max_chars);
            let labels = symbols
                .iter()
                .map(|symbol| format!("run {}", paths[symbol]))
                .collect::<HashSet<_>>();
            assert_eq!(labels.len(), directories.len(), "{labels:?}");
            for label in &labels {
                // The menu cuts off anything longer, which could hide the difference.
                assert!(label.chars().count() <= label_max_chars, "{label}");
                assert!(label.ends_with("/agents.py"), "{label}");
            }
        }

        // The directories differ at the start, in between, or only in a nested directory.
        assert_distinct_when_shortened(&[
            "client/some/deeply/nested/shared/directory",
            "server/some/deeply/nested/shared/directory",
        ]);
        assert_distinct_when_shortened(&[
            "a/first/quite/deeply/nested/directory",
            "b/first/quite/deeply/nested/directory",
            "a/second/quite/deeply/nested/directory",
            "b/second/quite/deeply/nested/directory",
        ]);

        // A single long directory name differs at its end or in its middle.
        assert_distinct_when_shortened(&[
            "a-very-long-directory-name-for-the-service-client",
            "a-very-long-directory-name-for-the-service-server",
        ]);
        assert_distinct_when_shortened(&[
            "a-very-long-directory-name-for-client-in-the-shared-services",
            "a-very-long-directory-name-for-server-in-the-shared-services",
        ]);
        // The names differ in several places, so showing only one of them isn't enough.
        assert_distinct_when_shortened(&[
            "a-very-long-directory-for-client-in-the-shared-services-one",
            "a-very-long-directory-for-client-in-the-shared-services-two",
            "a-very-long-directory-for-server-in-the-shared-services-one",
            "a-very-long-directory-for-server-in-the-shared-services-two",
        ]);
        assert_distinct_when_shortened(&[
            "packages/team-red/generated/client/library/version-1",
            "packages/team-red/generated/client/library/version-2",
            "packages/team-red/generated/server/library/version-1",
            "packages/team-red/generated/server/library/version-2",
            "packages/team-tan/generated/client/library/version-1",
            "packages/team-tan/generated/client/library/version-2",
            "packages/team-tan/generated/server/library/version-1",
            "packages/team-tan/generated/server/library/version-2",
        ]);
        // One name is the start of the other.
        assert_distinct_when_shortened(&[
            "a-very-long-directory-name-for-the-service",
            "a-very-long-directory-name-for-the-service-2",
        ]);
        assert_distinct_when_shortened(&[
            "一个非常长的目录名称用于测试省略号显示是否仍然能够区分不同的文件夹之客户端",
            "一个非常长的目录名称用于测试省略号显示是否仍然能够区分不同的文件夹之服务器",
        ]);
    }

    #[test]
    fn test_mention_completion_parse() {
        let supports_context =
            |mode| matches!(mode, PromptContextType::File | PromptContextType::Symbol);
        let supports_diagnostics =
            |mode| supports_context(mode) || mode == PromptContextType::Diagnostics;

        assert_eq!(
            MentionCompletion::try_parse("Lorem Ipsum", 0, supports_context),
            None
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..7,
                mode: None,
                argument: None,
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..11,
                mode: Some(PromptContextType::File),
                argument: None,
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file ", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..12,
                mode: Some(PromptContextType::File),
                argument: None,
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file main.rs", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..19,
                mode: Some(PromptContextType::File),
                argument: Some("main.rs".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file main.rs ", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..19,
                mode: Some(PromptContextType::File),
                argument: Some("main.rs".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file main.rs Ipsum", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..19,
                mode: Some(PromptContextType::File),
                argument: Some("main.rs".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @main", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..11,
                mode: None,
                argument: Some("main".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @main ", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..12,
                mode: None,
                argument: Some("main".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @main m", 0, supports_context),
            None
        );

        assert_eq!(
            MentionCompletion::try_parse("test@", 0, supports_context),
            None
        );

        // Allowed non-file mentions

        assert_eq!(
            MentionCompletion::try_parse("Lorem @symbol main", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..18,
                mode: Some(PromptContextType::Symbol),
                argument: Some("main".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse(
                "Lorem @symbol agent_ui::completion_provider",
                0,
                supports_context
            ),
            Some(MentionCompletion {
                source_range: 6..43,
                mode: Some(PromptContextType::Symbol),
                argument: Some("agent_ui::completion_provider".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @diagnostics", 0, supports_diagnostics),
            Some(MentionCompletion {
                source_range: 6..18,
                mode: Some(PromptContextType::Diagnostics),
                argument: None,
            })
        );

        // Disallowed non-file mentions
        assert_eq!(
            MentionCompletion::try_parse("Lorem @symbol main", 0, |mode| mode
                == PromptContextType::File),
            None
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem@symbol", 0, supports_context),
            None,
            "Should not parse mention inside word"
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @ file", 0, supports_context),
            None,
            "Should not parse with a space after @"
        );

        assert_eq!(
            MentionCompletion::try_parse("@ file", 0, supports_context),
            None,
            "Should not parse with a space after @ at the start of the line"
        );

        assert_eq!(
            MentionCompletion::try_parse(
                "@fetch https://www.npmjs.com/package/@matterport/sdk",
                0,
                |mode| mode == PromptContextType::Fetch
            ),
            Some(MentionCompletion {
                source_range: 0..52,
                mode: Some(PromptContextType::Fetch),
                argument: Some("https://www.npmjs.com/package/@matterport/sdk".to_string()),
            }),
            "Should handle URLs with @ in the path"
        );

        assert_eq!(
            MentionCompletion::try_parse("@fetch https://example.com/@org/@repo/file", 0, |mode| {
                mode == PromptContextType::Fetch
            }),
            Some(MentionCompletion {
                source_range: 0..42,
                mode: Some(PromptContextType::Fetch),
                argument: Some("https://example.com/@org/@repo/file".to_string()),
            }),
            "Should handle URLs with multiple @ characters"
        );

        assert_eq!(
            MentionCompletion::try_parse("@fetch https://example.com/@", 0, |mode| mode
                == PromptContextType::Fetch),
            Some(MentionCompletion {
                source_range: 0..28,
                mode: Some(PromptContextType::Fetch),
                argument: Some("https://example.com/@".to_string()),
            }),
            "Should parse URL ending with @ (even if URL is incomplete)"
        );

        // Bracketed mentions: opening brackets count as a boundary before '@' so
        // typing `(@`, `[@`, or `{@` still opens the completion menu.

        assert_eq!(
            MentionCompletion::try_parse("(@", 0, supports_context),
            Some(MentionCompletion {
                source_range: 1..2,
                mode: None,
                argument: None,
            }),
            "Should parse mention immediately after '('"
        );

        assert_eq!(
            MentionCompletion::try_parse("[@", 0, supports_context),
            Some(MentionCompletion {
                source_range: 1..2,
                mode: None,
                argument: None,
            }),
            "Should parse mention immediately after '['"
        );

        assert_eq!(
            MentionCompletion::try_parse("{@", 0, supports_context),
            Some(MentionCompletion {
                source_range: 1..2,
                mode: None,
                argument: None,
            }),
            "Should parse mention immediately after '{{'"
        );
    }

    #[gpui::test]
    async fn test_filter_sessions_by_query(cx: &mut TestAppContext) {
        let alpha = SessionMatch {
            session_id: acp::SessionId::new("session-alpha"),
            title: "Alpha Session".into(),
        };
        let beta = SessionMatch {
            session_id: acp::SessionId::new("session-beta"),
            title: "Beta Session".into(),
        };

        let sessions = vec![alpha.clone(), beta];

        let task = {
            let mut app = cx.app.borrow_mut();
            filter_sessions_by_query(
                "Alpha".into(),
                Arc::new(AtomicBool::default()),
                sessions,
                &mut app,
            )
        };

        let results = task.await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session_id, alpha.session_id);
    }

    #[gpui::test]
    async fn test_search_files_path_distance_ordering(cx: &mut TestAppContext) {
        use project::Project;
        use serde_json::json;
        use util::{path, rel_path::rel_path};
        use workspace::{AppState, MultiWorkspace};

        let app_state = cx.update(|cx| {
            let state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            state
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "dir1": { "a.txt": "" },
                    "dir2": {
                        "a.txt": "",
                        "b.txt": ""
                    }
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let worktree_id = cx.read(|cx| {
            let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
            assert_eq!(worktrees.len(), 1);
            worktrees[0].read(cx).id()
        });

        // Open a file in dir2 to create navigation history.
        // When searching for "a.txt", dir2/a.txt should be sorted first because
        // it is closer to the most recently opened file (dir2/b.txt).
        let b_path = ProjectPath {
            worktree_id,
            path: rel_path("dir2/b.txt").into(),
        };
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(b_path, None, true, window, cx)
            })
            .await
            .unwrap();

        let results = cx
            .update(|_window, cx| {
                search_files(
                    "a.txt".into(),
                    Arc::new(AtomicBool::default()),
                    &workspace,
                    cx,
                )
            })
            .await;

        assert_eq!(results.len(), 2, "expected 2 matching files");
        assert_eq!(
            results[0].mat.path.as_ref(),
            rel_path("dir2/a.txt"),
            "dir2/a.txt should be first because it's closer to the recently opened dir2/b.txt"
        );
        assert_eq!(
            results[1].mat.path.as_ref(),
            rel_path("dir1/a.txt"),
            "dir1/a.txt should be second"
        );
    }

    #[gpui::test]
    async fn test_search_files_excludes_hidden_directory_worktrees(cx: &mut TestAppContext) {
        use project::Project;
        use serde_json::json;
        use util::path;
        use workspace::{AppState, MultiWorkspace, OpenOptions, OpenVisible};

        let app_state = cx.update(|cx| {
            let state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            state
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "match.txt": "" }))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/hidden"), json!({ "match.txt": "" }))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/external"), json!({ "match.txt": "" }))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let hidden_worktree = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/hidden"), false, cx)
            })
            .await
            .unwrap()
            .0;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![path!("/external/match.txt").into()],
                    OpenOptions {
                        visible: Some(OpenVisible::None),
                        ..Default::default()
                    },
                    None,
                    window,
                    cx,
                )
            })
            .await;

        assert!(!hidden_worktree.read_with(cx, |worktree, _| worktree.is_visible()));

        let expected_worktree_ids = cx.read(|cx| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .worktree_store()
                .read(cx)
                .visible_worktrees_and_single_files(cx)
                .map(|worktree| worktree.read(cx).id().to_usize())
                .collect::<std::collections::HashSet<_>>()
        });

        let results = cx
            .update(|_window, cx| {
                search_files(
                    "match.txt".into(),
                    Arc::new(AtomicBool::default()),
                    &workspace,
                    cx,
                )
            })
            .await;

        let result_worktree_ids = results
            .iter()
            .map(|result| result.mat.worktree_id)
            .collect::<Vec<_>>();
        assert_eq!(result_worktree_ids.len(), 2);
        assert_eq!(
            result_worktree_ids
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
            expected_worktree_ids,
            "visible project and opened single-file matches should appear, but hidden directory matches should not"
        );
    }

    #[gpui::test]
    async fn test_source_read_selection_editor_whole_line(cx: &mut TestAppContext) {
        use editor::Editor;
        use project::Project;
        use serde_json::json;
        use text::ToOffset as _;
        use util::path;
        use workspace::{AppState, MultiWorkspace};

        crate::conversation_view::tests::init_test(cx);

        let app_state = cx.update(AppState::test);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "a.txt": "" }))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let buffer = cx.new(|cx| language::Buffer::local("abc\ndef\nghi", cx));
        let editor =
            cx.new_window_entity(|window, cx| Editor::for_buffer(buffer.clone(), None, window, cx));

        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(1, 1)..text::Point::new(1, 1)]);
            });
        });

        let source = AgentContextSource::Editor(editor.downgrade());

        workspace.update(cx, |workspace, cx| {
            let selection = source
                .read_selection(workspace, true, cx)
                .expect("editor source with cursor on a line should yield a selection");
            assert!(
                matches!(selection, AgentContextSelection::Editor(_)),
                "expected Editor variant"
            );
            if let AgentContextSelection::Editor(ranges) = selection {
                assert_eq!(
                    ranges.len(),
                    1,
                    "expected exactly one range for whole-line fallback"
                );
                let (range_buffer, range) = &ranges[0];
                let snapshot = range_buffer.read(cx).snapshot();
                let start_offset = range.start.to_offset(&snapshot);
                let end_offset = range.end.to_offset(&snapshot);
                assert_eq!(
                    &snapshot.text()[start_offset..end_offset],
                    "def",
                    "whole-line fallback should capture the current row"
                );
            }

            // With include_current_line = false and no non-empty selection, the
            // fallback is suppressed and read_selection should return None.
            assert!(source.read_selection(workspace, false, cx).is_none());
        });
    }
}
