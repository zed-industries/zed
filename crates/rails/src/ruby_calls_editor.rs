//! A visual editor of the Ruby files that are a list of calls:
//! `config/importmap.rb` (`pin`), the inflections initializer
//! (`inflect.irregular`), the content security policy initializer
//! (`policy.script_src`) and `config/ci.rb` (`step`). Each call is a row,
//! changed in a dialog with a field per argument, and only its own code
//! changes, so the file's comments stay as they are.

use std::{ops::Range, rc::Rc};

use anyhow::Result;
use gpui::{
    Action as _, Anchor, App, ClickEvent, Context, DismissEvent, Div, Entity, EventEmitter,
    FocusHandle, Focusable, Font, MouseButton, MouseDownEvent, Pixels, Render, ScrollHandle,
    Subscription, Task, WeakEntity, Window, actions, anchored, deferred, px,
};
use language::{Buffer, BufferEvent, HighlightedText, Point};
use project::Project;
use ui::{ContextMenu, Tooltip, WithScrollbar as _, prelude::*};
use util::ResultExt as _;
use visual_editor::VisualEditorProvider;
use workspace::{
    ItemHandle, ToolbarItemLocation, Workspace,
    item::{Item, ItemEvent, SaveOptions},
};

use crate::config_editor::{continues_line, open_brackets, strip_comment};
use crate::declarations::CONTENT_SECURITY_SOURCES;
use crate::options_dialog::{
    self, DialogCommand, InsertHandler, OptionField, OptionValues, OptionsSpec,
};
use crate::project_facts::Source;
use crate::validation_dialog::ruby_string;
use crate::yaml_file_editor::minimal_edit;

actions!(
    ruby_calls_editor,
    [
        /// Opens the dialog that edits the selected call.
        EditCall,
        /// Deletes the selected call.
        DeleteCall,
        /// Shows the code, with the cursor on the selected call.
        ShowCallInCode,
        /// Turns on the content security policy the generated initializer
        /// has commented out.
        EnablePolicy,
        /// Opens the dialog of the content security policy's settings, such
        /// as its nonces.
        EditPolicySettings,
    ]
);

const INDENT: usize = 2;
const NAME_COLUMN_WIDTH: Pixels = px(220.);
/// The field of the Add dialog that picks the call.
const CALL_KEY: &str = "call";
/// The field that edits a call's arguments as Ruby, when they're more than
/// its fields can show.
const ARGUMENTS_KEY: &str = "arguments";
/// The Add dialog's choice, in `config/importmap.rb`, that pins an npm
/// package with `bin/importmap pin`.
const PIN_PACKAGE: &str = "pin a package";
/// The field of the package that choice pins.
const PACKAGE_KEY: &str = "package";

// The files

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    /// A string.
    Text,
    /// Ruby as typed, such as a regular expression.
    Ruby,
    /// `true` or `false`, written only when it isn't `default`.
    Flag { default: bool },
    /// The rest of the arguments: symbols picked from the content security
    /// sources, and strings typed as origins.
    Sources,
    /// The rest of the arguments, as words, written as `%w( a b )`.
    Words,
}

#[derive(Clone, Copy)]
struct Param {
    key: &'static str,
    title: &'static str,
    description: &'static str,
    placeholder: &'static str,
    kind: ParamKind,
    /// Whether it's a keyword argument, named by its key.
    keyword: bool,
}

const fn positional(
    key: &'static str,
    title: &'static str,
    description: &'static str,
    placeholder: &'static str,
    kind: ParamKind,
) -> Param {
    Param {
        key,
        title,
        description,
        placeholder,
        kind,
        keyword: false,
    }
}

const fn keyword(
    key: &'static str,
    title: &'static str,
    description: &'static str,
    placeholder: &'static str,
    kind: ParamKind,
) -> Param {
    Param {
        key,
        title,
        description,
        placeholder,
        kind,
        keyword: true,
    }
}

/// A call the editor has a dialog for.
struct Call {
    name: &'static str,
    description: &'static str,
    params: &'static [Param],
}

/// The block a file's calls are in, as `ActiveSupport::Inflector.inflections`.
struct Block {
    /// What the line that opens it starts with.
    opener: &'static str,
    /// The code of a new block, with `{calls}` where its calls go.
    template: &'static str,
    /// The block's variable in `template`.
    variable: &'static str,
    /// The column the calls of `template` are at.
    indent: usize,
}

pub(crate) struct CallsFile {
    path: &'static str,
    file_name: &'static str,
    guide: &'static str,
    block: Option<Block>,
    calls: &'static [Call],
    name_title: &'static str,
    add_label: &'static str,
    add_tooltip: &'static str,
    empty_message: &'static str,
    /// What the Add dialog says while nothing is picked.
    pick_message: &'static str,
}

const PRELOAD: Param = keyword(
    "preload",
    "Preload",
    "Whether pages fetch it up front.",
    "",
    ParamKind::Flag { default: true },
);

const IMPORTMAP: CallsFile = CallsFile {
    path: "config/importmap.rb",
    file_name: "importmap.rb",
    guide: "https://github.com/rails/importmap-rails",
    block: None,
    calls: &[
        Call {
            name: "pin",
            description: "Pins a JavaScript module, which the app's JavaScript imports by name.",
            params: &[
                positional(
                    "name",
                    "Name",
                    "The name the module is imported by.",
                    "local-time",
                    ParamKind::Text,
                ),
                keyword(
                    "to",
                    "To",
                    "Its file in app/javascript or vendor/javascript, or its URL. The name with .js when empty.",
                    "local-time.js",
                    ParamKind::Text,
                ),
                PRELOAD,
            ],
        },
        Call {
            name: "pin_all_from",
            description: "Pins every module in a folder, such as the Stimulus controllers.",
            params: &[
                positional(
                    "folder",
                    "Folder",
                    "The folder whose modules it pins.",
                    "app/javascript/controllers",
                    ParamKind::Text,
                ),
                keyword(
                    "under",
                    "Under",
                    "The name they're imported under, such as controllers.",
                    "controllers",
                    ParamKind::Text,
                ),
                PRELOAD,
            ],
        },
    ],
    name_title: "Pin",
    add_label: "Add Pin",
    add_tooltip: "Pins a module, or the modules of a folder.",
    empty_message: "No pins yet. Use Add Pin to add one.",
    pick_message: "Pick the pin.",
};

const RULE: Param = positional(
    "rule",
    "Rule",
    "A word, or a regular expression the word matches.",
    "/^(ox)$/i",
    ParamKind::Ruby,
);
const REPLACEMENT: Param = positional(
    "replacement",
    "Replacement",
    "What the word becomes; \\1 is what the rule's first group matched.",
    "\\1en",
    ParamKind::Text,
);

const INFLECTIONS: CallsFile = CallsFile {
    path: "config/initializers/inflections.rb",
    file_name: "inflections.rb",
    guide: "https://api.rubyonrails.org/classes/ActiveSupport/Inflector/Inflections.html",
    block: Some(Block {
        opener: "ActiveSupport::Inflector.inflections",
        template: "ActiveSupport::Inflector.inflections(:en) do |inflect|\n{calls}end\n",
        variable: "inflect",
        indent: INDENT,
    }),
    calls: &[
        Call {
            name: "irregular",
            description: "A word whose plural follows no rule, such as person and people.",
            params: &[
                positional(
                    "singular",
                    "Singular",
                    "The word.",
                    "person",
                    ParamKind::Text,
                ),
                positional("plural", "Plural", "Its plural.", "people", ParamKind::Text),
            ],
        },
        Call {
            name: "uncountable",
            description: "Words with no plural, such as fish.",
            params: &[positional(
                "words",
                "Words",
                "The words that have no plural.",
                "fish sheep",
                ParamKind::Words,
            )],
        },
        Call {
            name: "acronym",
            description: "A word camelize keeps as written, such as RESTful.",
            params: &[positional(
                "word",
                "Word",
                "The word, as it's written.",
                "RESTful",
                ParamKind::Text,
            )],
        },
        Call {
            name: "plural",
            description: "A rule that makes plurals.",
            params: &[RULE, REPLACEMENT],
        },
        Call {
            name: "singular",
            description: "A rule that makes singulars.",
            params: &[RULE, REPLACEMENT],
        },
        Call {
            name: "human",
            description: "A rule humanize applies, such as one that turns _cnt into _count.",
            params: &[RULE, REPLACEMENT],
        },
    ],
    name_title: "Inflection",
    add_label: "Add Inflection",
    add_tooltip: "Adds an inflection, such as an irregular plural.",
    empty_message: "No inflections yet. Use Add Inflection to add one.",
    pick_message: "Pick the inflection.",
};

const SOURCES: &[Param] = &[positional(
    "sources",
    "Allow",
    "Where it's allowed from.",
    "",
    ParamKind::Sources,
)];

const REPORT_URI: &[Param] = &[positional(
    "uri",
    "URI",
    "The path or URL reports are sent to.",
    "/csp-violation-report-endpoint",
    ParamKind::Text,
)];

/// The content security directives, each a call that takes sources, and
/// where reports go.
static CSP_CALLS: [Call; 15] = {
    const fn directive(name: &'static str, description: &'static str) -> Call {
        Call {
            name,
            description,
            params: SOURCES,
        }
    }
    [
        directive(
            "default_src",
            "Where anything the others don't cover can load from.",
        ),
        directive("script_src", "Where scripts can load from."),
        directive("style_src", "Where stylesheets can load from."),
        directive("img_src", "Where images can load from."),
        directive("font_src", "Where fonts can load from."),
        directive(
            "connect_src",
            "What scripts can connect to, such as with fetch.",
        ),
        directive("media_src", "Where audio and video can load from."),
        directive(
            "object_src",
            "Where plugins such as <object> can load from.",
        ),
        directive("frame_src", "What pages can be framed in the page."),
        directive("frame_ancestors", "What pages can frame the page."),
        directive("form_action", "Where forms can be sent."),
        directive("base_uri", "What a <base> tag can point to."),
        directive("worker_src", "Where workers can load from."),
        directive("manifest_src", "Where the web app manifest can load from."),
        Call {
            name: "report_uri",
            description: "Where browsers report what the policy blocked.",
            params: REPORT_URI,
        },
    ]
};

const CONTENT_SECURITY_POLICY: CallsFile = CallsFile {
    path: "config/initializers/content_security_policy.rb",
    file_name: "content_security_policy.rb",
    guide: "https://guides.rubyonrails.org/security.html#content-security-policy-header",
    block: Some(Block {
        opener: "config.content_security_policy",
        template: "Rails.application.configure do\n  config.content_security_policy do |policy|\n{calls}  end\nend\n",
        variable: "policy",
        indent: INDENT * 2,
    }),
    // Its calls are in `CSP_CALLS`.
    calls: &[],
    name_title: "Directive",
    add_label: "Add Directive",
    add_tooltip: "Adds a directive, such as where scripts can load from.",
    empty_message: "No directives yet. Use Add Directive to add one.",
    pick_message: "Pick the directive.",
};

/// The settings of the content security policy outside its block, each
/// `config.content_security_policy_{key} = value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PolicySettingKind {
    /// Ruby, as typed.
    Ruby,
    /// Directives, written as `%w(script-src style-src)`.
    Directives,
    /// `true`, or left out for `false`.
    Switch,
}

struct PolicySetting {
    key: &'static str,
    title: &'static str,
    description: &'static str,
    placeholder: &'static str,
    kind: PolicySettingKind,
}

const POLICY_SETTINGS: &[PolicySetting] = &[
    PolicySetting {
        key: "nonce_generator",
        title: "Nonce generator",
        description: "Makes the nonce that lets the app's own inline scripts and styles run. Leave empty for no nonces.",
        placeholder: "->(request) { request.session.id.to_s }",
        kind: PolicySettingKind::Ruby,
    },
    PolicySetting {
        key: "nonce_directives",
        title: "Nonce directives",
        description: "The directives the nonce is added to.",
        placeholder: "",
        kind: PolicySettingKind::Directives,
    },
    PolicySetting {
        key: "nonce_auto",
        title: "Nonce on tags",
        description: "Adds the nonce to javascript_tag, javascript_include_tag and stylesheet_link_tag on its own.",
        placeholder: "",
        kind: PolicySettingKind::Switch,
    },
    PolicySetting {
        key: "report_only",
        title: "Report only",
        description: "Reports what the policy would block without blocking it, to try a policy out.",
        placeholder: "",
        kind: PolicySettingKind::Switch,
    },
];

const NONCE_DIRECTIVES: &[&str] = &["script-src", "style-src"];

/// A `config.content_security_policy_{key} = value` line of the file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PolicySettingLine {
    key: String,
    value: String,
    /// The line, newline included.
    lines: Range<usize>,
    /// Where its code starts, after the indentation and any `# `.
    code_start: usize,
    /// Whether it's commented out.
    commented: bool,
}

/// The policy settings the file sets or has commented out, in its order.
fn policy_setting_lines(text: &str) -> Vec<PolicySettingLine> {
    let mut found = Vec::new();
    let mut offset = 0;
    for raw_line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\n', '\r']);
        let trimmed = line.trim_start();
        let (code, commented) = match trimmed.strip_prefix('#') {
            Some(rest) => (rest.trim_start(), true),
            None => (trimmed, false),
        };
        let Some(rest) = code.strip_prefix("config.content_security_policy_") else {
            continue;
        };
        let Some((key, value)) = rest.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !POLICY_SETTINGS.iter().any(|setting| setting.key == key) {
            continue;
        }
        found.push(PolicySettingLine {
            key: key.to_string(),
            value: strip_comment(value).trim().to_string(),
            lines: line_start..offset,
            code_start: line_start + (line.len() - code.len()),
            commented,
        });
    }
    found
}

/// The commented-out `Rails.application.configure do … end` the generated
/// initializer suggests, as the range of its lines.
fn commented_policy(text: &str) -> Option<Range<usize>> {
    let mut start = None;
    let mut offset = 0;
    for raw_line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\n', '\r']).trim_start();
        let Some(code) = line.strip_prefix('#') else {
            if start.is_some() {
                return None;
            }
            continue;
        };
        match start {
            None if code.trim() == "Rails.application.configure do" => start = Some(line_start),
            Some(start) if code.trim_end() == " end" || code.trim_end() == "end" => {
                return Some(start..offset);
            }
            _ => {}
        }
    }
    None
}

/// `lines` with the `# ` that comments each out taken off.
fn uncomment(lines: &str) -> String {
    lines
        .split_inclusive('\n')
        .map(|line| {
            let indent = line.len() - line.trim_start().len();
            let rest = &line[indent..];
            let uncommented = rest
                .strip_prefix("# ")
                .or_else(|| rest.strip_prefix('#'))
                .unwrap_or(rest);
            format!("{}{uncommented}", &line[..indent])
        })
        .collect()
}

/// The text after giving the policy settings the values `values`, by key,
/// each empty to leave it out: a line the file has is changed or deleted, a
/// commented-out one is turned on, and a new one goes after the policy's
/// block.
fn set_policy_settings(kind: &CallsFile, text: &str, values: &[(&str, String)]) -> Option<String> {
    let mut text = text.to_string();
    for (key, value) in values {
        let lines = policy_setting_lines(&text);
        let own = lines
            .iter()
            .find(|line| line.key == *key && !line.commented);
        let commented = lines.iter().find(|line| line.key == *key && line.commented);
        let code = format!("config.content_security_policy_{key} = {value}");
        let (range, new_text) = match (own, commented) {
            (Some(line), _) if value.is_empty() => (line.lines.clone(), String::new()),
            (Some(line), _) if line.value == *value => continue,
            (Some(line), _) => {
                let line_end = line.lines.end
                    - text.get(line.lines.clone()).map_or(0, |line| {
                        line.len() - line.trim_end_matches(['\n', '\r']).len()
                    });
                (line.code_start..line_end, code)
            }
            (None, _) if value.is_empty() => continue,
            (None, Some(line)) => {
                let indent = text
                    .get(line.lines.clone())
                    .map_or(0, |line| line.len() - line.trim_start().len());
                (
                    line.lines.clone(),
                    format!("{}{code}\n", " ".repeat(indent)),
                )
            }
            (None, None) => {
                let parsed = parse_file(kind, &text);
                let block_end = parsed.block_end?;
                let after_end = text
                    .get(block_end..)
                    .and_then(|rest| rest.find('\n'))
                    .map_or(text.len(), |index| block_end + index + 1);
                (
                    after_end..after_end,
                    format!("{}{code}\n", " ".repeat(parsed.block_indent)),
                )
            }
        };
        text.get(range.clone())?;
        text.replace_range(range, &new_text);
    }
    Some(text)
}

const CI: CallsFile = CallsFile {
    path: "config/ci.rb",
    file_name: "ci.rb",
    guide: "https://api.rubyonrails.org/classes/ActiveSupport/ContinuousIntegration.html",
    block: Some(Block {
        opener: "CI.run",
        template: "CI.run do\n{calls}end\n",
        variable: "",
        indent: INDENT,
    }),
    calls: &[Call {
        name: "step",
        description: "A step bin/ci runs, in order, stopping the run when it fails.",
        params: &[
            positional(
                "title",
                "Title",
                "What the step shows as while it runs.",
                "Tests: Rails",
                ParamKind::Text,
            ),
            positional(
                "command",
                "Command",
                "The command it runs.",
                "bin/rails test",
                ParamKind::Text,
            ),
        ],
    }],
    name_title: "Step",
    add_label: "Add Step",
    add_tooltip: "Adds a step that runs a command, such as the tests.",
    empty_message: "No steps yet. Use Add Step to add one.",
    pick_message: "Pick the step.",
};

const FILES: &[&CallsFile] = &[&IMPORTMAP, &INFLECTIONS, &CONTENT_SECURITY_POLICY, &CI];

/// What a call in a block with `variable` is called on: `inflect.` for
/// `|inflect|`, and nothing for a block without one, such as `CI.run do`.
fn receiver(variable: Option<&str>) -> String {
    match variable {
        Some(variable) if !variable.is_empty() => format!("{variable}."),
        _ => String::new(),
    }
}

/// The kind of the file at `path`, relative to its worktree.
pub(crate) fn calls_file(path: &str) -> Option<&'static CallsFile> {
    FILES
        .iter()
        .copied()
        .find(|file| path == file.path || path.ends_with(&format!("/{}", file.path)))
}

impl CallsFile {
    fn calls(&self) -> &'static [Call] {
        if self.path == CONTENT_SECURITY_POLICY.path {
            CSP_CALLS.as_slice()
        } else {
            let calls: &'static [Call] = self.calls;
            calls
        }
    }

    fn call(&self, name: &str) -> Option<&'static Call> {
        self.calls().iter().find(|call| call.name == name)
    }
}

// Reading the file

/// A call of the file: at its top level, or in its block.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Statement {
    name: String,
    /// Its arguments, as written.
    arguments: String,
    /// Its code, from its receiver to its last argument.
    code: Range<usize>,
    lines: Range<usize>,
    comment_start: usize,
    multiline: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedFile {
    statements: Vec<Statement>,
    /// The block's variable, such as `inflect`, when the file has its block.
    variable: Option<String>,
    /// Where the line that ends the block starts.
    block_end: Option<usize>,
    /// The column of the block's opener.
    block_indent: usize,
}

/// Whether `code` starts a statement that opens a block `open_brackets`
/// doesn't count, as it only counts `do`.
fn opens_keyword_block(code: &str) -> bool {
    matches!(
        code.split_whitespace().next().unwrap_or_default(),
        "if" | "unless" | "while" | "until" | "case" | "begin" | "def" | "class" | "module"
    )
}

fn parse_file(kind: &CallsFile, text: &str) -> ParsedFile {
    let mut parsed = ParsedFile {
        statements: Vec::new(),
        variable: None,
        block_end: None,
        block_indent: 0,
    };
    // Depth of the block the calls are in: 0 for the top level.
    let mut target_depth: Option<isize> = kind.block.is_none().then_some(0);
    let mut depth: isize = 0;
    let mut continuing = false;
    let mut comment_start = None;
    let mut offset = 0;
    for raw_line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\n', '\r']);
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let code = strip_comment(trimmed).trim_end();
        if continuing {
            depth += open_brackets(code);
            continuing = continues_line(code);
            if let Some(statement) = parsed.statements.last_mut() {
                let statement: &mut Statement = statement;
                statement.lines.end = offset;
                statement.multiline = true;
            }
            continue;
        }
        if trimmed.is_empty() {
            comment_start = None;
            continue;
        }
        if trimmed.starts_with('#') {
            comment_start.get_or_insert(line_start);
            continue;
        }
        let depth_before = depth;
        depth += open_brackets(code);
        if opens_keyword_block(code) {
            depth += 1;
        }
        continuing = continues_line(code);
        if let Some(block) = &kind.block
            && target_depth.is_none()
            && code.starts_with(block.opener)
            && depth > depth_before
        {
            target_depth = Some(depth);
            parsed.variable = Some(
                code.rsplit_once('|')
                    .and_then(|(before, _)| before.rsplit_once('|'))
                    .map(|(_, variable)| variable.trim().to_string())
                    .unwrap_or_default(),
            );
            parsed.block_indent = indent;
            comment_start = None;
            continue;
        }
        let Some(target) = target_depth else {
            comment_start = None;
            continue;
        };
        if kind.block.is_some() && parsed.block_end.is_none() && depth < target {
            parsed.block_end = Some(line_start);
            target_depth = Some(isize::MIN);
            continue;
        }
        if depth_before != target {
            comment_start = None;
            continue;
        }
        let call_receiver = receiver(parsed.variable.as_deref());
        match code
            .strip_prefix(call_receiver.as_str())
            .and_then(|call| split_call(call))
        {
            Some((name, arguments)) => parsed.statements.push(Statement {
                name: name.to_string(),
                arguments: arguments.to_string(),
                code: line_start + indent..line_start + indent + code.len(),
                lines: line_start..offset,
                comment_start: comment_start.take().unwrap_or(line_start),
                multiline: depth != depth_before || continuing,
            }),
            None => comment_start = None,
        }
    }
    parsed
}

/// The arguments of a call, split at the commas outside strings and
/// brackets.
fn split_arguments(code: &str) -> Vec<&str> {
    split_argument_ranges(code)
        .into_iter()
        .filter_map(|range| code.get(range))
        .collect()
}

/// Where the arguments of a call are in `code`, without the whitespace
/// around them, split at the commas outside strings and brackets.
pub(crate) fn split_argument_ranges(code: &str) -> Vec<Range<usize>> {
    let trimmed = |start: usize, end: usize| {
        let part = &code[start..end];
        let end = start + part.trim_end().len();
        let leading = part.len() - part.trim_start().len();
        (start + leading).min(end)..end
    };
    let mut arguments = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    let mut depth = 0;
    let mut start = 0;
    for (index, character) in code.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if character == '\\' => escaped = true,
            Some(close) if character == close => quote = None,
            Some(_) => {}
            None => match character {
                '"' | '\'' => quote = Some(character),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    arguments.push(trimmed(start, index));
                    start = index + 1;
                }
                _ => {}
            },
        }
    }
    let last = trimmed(start, code.len());
    if !last.is_empty() {
        arguments.push(last);
    }
    arguments
}

/// What the string literal `code` holds, when it's one.
fn string_literal(code: &str) -> Option<String> {
    let code = code.trim();
    if let Some(inner) = code
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        let mut text = String::new();
        let mut characters = inner.chars();
        while let Some(character) = characters.next() {
            match character {
                '"' => return None,
                '\\' => match characters.next()? {
                    escaped @ ('"' | '\\') => text.push(escaped),
                    other => {
                        text.push('\\');
                        text.push(other);
                    }
                },
                other => text.push(other),
            }
        }
        Some(text)
    } else if let Some(inner) = code
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        if inner.replace("\\'", "").contains('\'') {
            return None;
        }
        Some(inner.replace("\\'", "'").replace("\\\\", "\\"))
    } else {
        None
    }
}

/// The method and arguments of the call `code`, as `pin "a", to: "b"`.
fn split_call(code: &str) -> Option<(&str, &str)> {
    let name_end = code
        .find(|character: char| !(character.is_alphanumeric() || character == '_'))
        .unwrap_or(code.len());
    let name_end = if code[name_end..].starts_with(['!', '?']) {
        name_end + 1
    } else {
        name_end
    };
    let name = &code[..name_end];
    if name.is_empty() || !name.starts_with(|character: char| character.is_ascii_lowercase()) {
        return None;
    }
    let rest = &code[name_end..];
    if rest.starts_with(['.', '=']) || rest.trim_start().starts_with('=') && !rest.is_empty() {
        return None;
    }
    let arguments = match rest.strip_prefix('(') {
        Some(inner) => inner.strip_suffix(')')?,
        None => rest,
    };
    Some((name, arguments.trim()))
}

/// The values of `call`'s fields that its `arguments` give, or `None` when
/// they're more than its fields can show.
fn field_values(call: &Call, arguments: &str) -> Option<Vec<(&'static str, String)>> {
    let arguments = split_arguments(arguments);
    let mut values = Vec::new();
    let mut positional_arguments = Vec::new();
    let mut keyword_arguments = Vec::new();
    for argument in arguments {
        match keyword_split(argument) {
            Some((key, value)) => keyword_arguments.push((key, value)),
            None if keyword_arguments.is_empty() => positional_arguments.push(argument),
            None => return None,
        }
    }
    let mut positional_arguments = positional_arguments.into_iter();
    for param in call.params.iter().filter(|param| !param.keyword) {
        match param.kind {
            ParamKind::Text => {
                let value = match positional_arguments.next() {
                    Some(argument) => string_literal(argument)?,
                    None => String::new(),
                };
                values.push((param.key, value));
            }
            ParamKind::Ruby => {
                values.push((
                    param.key,
                    positional_arguments.next().unwrap_or_default().to_string(),
                ));
            }
            ParamKind::Flag { .. } => return None,
            ParamKind::Sources => {
                let mut sources = Vec::new();
                let mut hosts = Vec::new();
                for argument in positional_arguments.by_ref() {
                    match argument.strip_prefix(':') {
                        Some(symbol) if CONTENT_SECURITY_SOURCES.contains(&symbol) => {
                            sources.push(symbol.to_string())
                        }
                        _ => hosts.push(string_literal(argument)?),
                    }
                }
                values.push(("sources", sources.join(" ")));
                values.push(("hosts", hosts.join(" ")));
            }
            ParamKind::Words => {
                let mut words = Vec::new();
                for argument in positional_arguments.by_ref() {
                    match word_list(argument) {
                        Some(list) => words.extend(list),
                        None => words.push(string_literal(argument)?),
                    }
                }
                values.push((param.key, words.join(" ")));
            }
        }
    }
    if positional_arguments.next().is_some() {
        return None;
    }
    for param in call.params.iter().filter(|param| param.keyword) {
        let position = keyword_arguments
            .iter()
            .position(|(key, _)| *key == param.key);
        let value = position.map(|position| keyword_arguments.remove(position).1);
        let value = match (param.kind, value) {
            (ParamKind::Flag { default }, None) => default.to_string(),
            (ParamKind::Flag { .. }, Some(value)) if matches!(value, "true" | "false") => {
                value.to_string()
            }
            (ParamKind::Text, Some(value)) => string_literal(value)?,
            (ParamKind::Ruby, Some(value)) => value.to_string(),
            (_, None) => String::new(),
            _ => return None,
        };
        values.push((param.key, value));
    }
    keyword_arguments.is_empty().then_some(values)
}

/// The key and value of the keyword argument `argument`, as `to: "a.js"`.
fn keyword_split(argument: &str) -> Option<(&str, &str)> {
    let (key, value) = argument.split_once(':')?;
    let is_key = !key.is_empty()
        && key
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_');
    (is_key && value.starts_with(' ')).then(|| (key, value.trim()))
}

/// The words of `%w( a b )`.
fn word_list(argument: &str) -> Option<Vec<String>> {
    let inner = argument.strip_prefix("%w")?;
    let open = inner.chars().next()?;
    let close = match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        other => other,
    };
    let inner = inner.get(open.len_utf8()..)?.strip_suffix(close)?;
    Some(inner.split_whitespace().map(str::to_string).collect())
}

/// The arguments of `call` written from the dialog's `values`.
fn arguments_code(call: &Call, values: &OptionValues) -> Result<String, &'static str> {
    let mut arguments = Vec::new();
    for param in call.params {
        match param.kind {
            ParamKind::Text => {
                let value = values.text(param.key);
                if value.is_empty() {
                    if !param.keyword && param.key == first_key(call) {
                        return Err(missing_message(param));
                    }
                    continue;
                }
                arguments.push(keyword_code(param, ruby_string(value)));
            }
            ParamKind::Ruby => {
                let value = values.text(param.key);
                if value.is_empty() {
                    return Err(missing_message(param));
                }
                arguments.push(keyword_code(param, value.to_string()));
            }
            ParamKind::Flag { default } => {
                let on = values.switch(param.key);
                if on != default {
                    arguments.push(keyword_code(param, on.to_string()));
                }
            }
            ParamKind::Sources => {
                let before = arguments.len();
                arguments.extend(
                    values
                        .text("sources")
                        .split_whitespace()
                        .map(|source| format!(":{source}")),
                );
                arguments.extend(list_items(values.text("hosts")).map(ruby_string));
                if arguments.len() == before {
                    return Err("Pick where it's allowed from, or enter an origin.");
                }
            }
            ParamKind::Words => {
                let words = list_items(values.text(param.key)).collect::<Vec<_>>();
                if words.is_empty() {
                    return Err(missing_message(param));
                }
                arguments.push(format!("%w( {} )", words.join(" ")));
            }
        }
    }
    Ok(arguments.join(", "))
}

/// The items of a list typed in one field, separated by commas or spaces.
fn list_items(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| character == ',' || character.is_whitespace())
        .filter(|item| !item.is_empty())
}

/// What the dialog says when `param`, which the call needs, is empty.
fn missing_message(param: &Param) -> &'static str {
    match param.key {
        "name" => "Enter the name.",
        "folder" => "Enter the folder.",
        "singular" => "Enter the singular.",
        "plural" => "Enter the plural.",
        "word" => "Enter the word.",
        "words" => "Enter the words.",
        "rule" => "Enter the rule.",
        "uri" => "Enter the URI.",
        _ => "Enter the value.",
    }
}

fn first_key(call: &Call) -> &'static str {
    call.params.first().map_or("", |param| param.key)
}

fn keyword_code(param: &Param, value: String) -> String {
    if param.keyword {
        format!("{}: {value}", param.key)
    } else {
        value
    }
}

/// The code of the call `name` with `arguments`, on `receiver`, such as
/// `inflect.`.
fn call_code(receiver: &str, name: &str, arguments: &str) -> String {
    if arguments.trim().is_empty() {
        format!("{receiver}{name}")
    } else {
        format!("{receiver}{name} {}", arguments.trim())
    }
}

/// The dialog fields of `call`, starting at `values`.
fn call_fields(call: &Call, values: &[(&'static str, String)]) -> Vec<OptionField> {
    let value = |key: &str| {
        values
            .iter()
            .find(|(value_key, _)| *value_key == key)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    };
    let mut fields = Vec::new();
    for param in call.params {
        fields.extend(param_fields(param, &value));
    }
    fields
}

fn param_fields(param: &Param, value: &dyn Fn(&str) -> String) -> Vec<OptionField> {
    match param.kind {
        ParamKind::Text | ParamKind::Ruby | ParamKind::Words => vec![
            OptionField::text(param.key, param.title, param.description, param.placeholder)
                .initial(value(param.key)),
        ],
        ParamKind::Flag { default } => {
            let current = value(param.key);
            let on = if current.is_empty() {
                default
            } else {
                current == "true"
            };
            vec![OptionField::switch(
                param.key,
                param.title,
                param.description,
                on,
            )]
        }
        ParamKind::Sources => vec![
            OptionField::picks(
                "sources",
                param.title,
                param.description,
                Source::Fixed(CONTENT_SECURITY_SOURCES),
                "None",
            )
            .initial(value("sources")),
            OptionField::text(
                "hosts",
                "Other origins",
                "Hosts it's also allowed from, such as a CDN.",
                "https://cdn.example.com",
            )
            .initial(value("hosts")),
        ],
    }
}

/// The lines of `statement` and the comment above it, which a deletion takes
/// out, with a blank line after them when one is before them too.
fn deletion_range(text: &str, statement: &Statement) -> Range<usize> {
    let start = statement.comment_start.min(statement.lines.start);
    let mut end = statement.lines.end;
    let blank_before = start == 0
        || text
            .get(..start)
            .is_some_and(|before| before.ends_with("\n\n"));
    if blank_before && let Some(rest) = text.get(end..) {
        let next_line_end = rest.find('\n').map_or(rest.len(), |index| index + 1);
        if rest
            .get(..next_line_end)
            .is_some_and(|line| line.trim().is_empty())
        {
            end += next_line_end;
        }
    }
    start..end
}

/// The edit that adds the call `name` with `arguments` after the file's last
/// call, at the end of its block, or in a new block at the end of the file.
fn addition_edit(
    kind: &CallsFile,
    text: &str,
    name: &str,
    arguments: &str,
) -> (Range<usize>, String) {
    let parsed = parse_file(kind, text);
    let file_receiver = receiver(parsed.variable.as_deref());
    let at_line_end = |at: usize| {
        if at > 0 && text.as_bytes().get(at - 1) != Some(&b'\n') {
            "\n"
        } else {
            ""
        }
    };
    if let Some(last) = parsed.statements.last() {
        let indent = last.code.start - last.lines.start;
        let at = last.lines.end;
        return (
            at..at,
            format!(
                "{}{}{}\n",
                at_line_end(at),
                " ".repeat(indent),
                call_code(&file_receiver, name, arguments)
            ),
        );
    }
    if let (Some(block_end), Some(_)) = (parsed.block_end, &parsed.variable) {
        return (
            block_end..block_end,
            format!(
                "{}{}\n",
                " ".repeat(parsed.block_indent + INDENT),
                call_code(&file_receiver, name, arguments)
            ),
        );
    }
    let code = match &kind.block {
        Some(block) => block.template.replace(
            "{calls}",
            &format!(
                "{}{}\n",
                " ".repeat(block.indent),
                call_code(&receiver(Some(block.variable)), name, arguments)
            ),
        ),
        None => format!("{}\n", call_code("", name, arguments)),
    };
    let mut prefix = at_line_end(text.len()).to_string();
    if !text.trim().is_empty() {
        prefix.push('\n');
    }
    (text.len()..text.len(), format!("{prefix}{code}"))
}

// Opening the editor

pub(crate) struct RubyCallsVisualEditor;

impl VisualEditorProvider for RubyCallsVisualEditor {
    fn handles(&self, buffer: &Buffer, _cx: &App) -> bool {
        buffer
            .file()
            .is_some_and(|file| calls_file(file.path().as_unix_str()).is_some())
    }

    fn build(
        &self,
        workspace: &mut Workspace,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Box<dyn ItemHandle> {
        let workspace_handle = cx.weak_entity();
        let project = workspace.project().clone();
        let kind = buffer
            .read(cx)
            .file()
            .and_then(|file| calls_file(file.path().as_unix_str()))
            .unwrap_or(&IMPORTMAP);
        Box::new(
            cx.new(|cx| RubyCallsEditor::new(workspace_handle, project, buffer, kind, window, cx)),
        )
    }

    fn code_point(&self, visual: &dyn ItemHandle, cx: &App) -> Option<Point> {
        visual
            .downcast::<RubyCallsEditor>()?
            .read(cx)
            .selected_point(cx)
    }
}

// The view

pub(crate) struct RubyCallsEditor {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    kind: &'static CallsFile,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    statements: Vec<Statement>,
    /// Whether the file has the block its calls go in, such as the policy's.
    has_block: bool,
    /// For the content security policy: whether the file has the generated,
    /// commented-out policy and no policy of its own.
    commented_policy: bool,
    /// For the content security policy: its settings outside the block.
    policy_settings: Vec<PolicySettingLine>,
    selected: Option<usize>,
    context_menu: Option<(Entity<ContextMenu>, gpui::Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl RubyCallsEditor {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        buffer: Entity<Buffer>,
        kind: &'static CallsFile,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.subscribe(&buffer, |this, _, event: &BufferEvent, cx| match event {
            BufferEvent::Edited { .. } | BufferEvent::Reloaded => this.reparse(cx),
            BufferEvent::DirtyChanged | BufferEvent::Saved | BufferEvent::FileHandleChanged => {
                cx.emit(ItemEvent::UpdateTab);
            }
            _ => {}
        });
        let mut this = Self {
            workspace,
            project,
            buffer,
            kind,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            statements: Vec::new(),
            has_block: false,
            commented_policy: false,
            policy_settings: Vec::new(),
            selected: None,
            context_menu: None,
            _subscriptions: vec![subscription],
        };
        this.reparse(cx);
        this
    }

    fn is_policy(&self) -> bool {
        self.kind.path == CONTENT_SECURITY_POLICY.path
    }

    fn reparse(&mut self, cx: &mut Context<Self>) {
        let text = self.buffer.read(cx).text();
        let parsed = parse_file(self.kind, &text);
        self.has_block = parsed.variable.is_some();
        self.statements = parsed.statements;
        if self.is_policy() {
            self.commented_policy = !self.has_block && commented_policy(&text).is_some();
            self.policy_settings = policy_setting_lines(&text)
                .into_iter()
                .filter(|line| !line.commented)
                .collect();
        }
        if self
            .selected
            .is_some_and(|selected| selected >= self.statements.len())
        {
            self.selected = None;
        }
        cx.notify();
    }

    fn select(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        self.selected = index;
        cx.notify();
    }

    fn select_offset(&mut self, offset: isize, cx: &mut Context<Self>) {
        if self.statements.is_empty() {
            return;
        }
        let last = self.statements.len() - 1;
        self.selected = Some(match self.selected {
            Some(current) => current.saturating_add_signed(offset).min(last),
            None if offset < 0 => last,
            None => 0,
        });
        cx.notify();
    }

    fn show_error(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.workspace
            .update(cx, |workspace, cx| workspace.show_error(message, cx))
            .log_err();
    }

    /// A handler that applies the edit `edit` makes of the text with what its
    /// dialog built, unless the file changed while the dialog was open.
    fn edit_handler(
        &self,
        cx: &mut Context<Self>,
        edit: impl Fn(&str, &str) -> Option<(Range<usize>, String)> + 'static,
    ) -> InsertHandler {
        let version = self.buffer.read(cx).version();
        let file_name = self.kind.file_name;
        let this = cx.weak_entity();
        Rc::new(move |built, _, cx| {
            this.update(cx, |this, cx| {
                let buffer = this.buffer.read(cx);
                if buffer.version() != version {
                    this.show_error(
                        format!("{file_name} changed while the dialog was open. Try again."),
                        cx,
                    );
                    return;
                }
                let text = buffer.text();
                if let Some(edit) = edit(&text, &built) {
                    this.buffer
                        .update(cx, |buffer, cx| buffer.edit([edit], None, cx));
                }
            })
            .log_err();
        })
    }

    fn open_dialog(
        &self,
        spec: OptionsSpec,
        insert: InsertHandler,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let guide = self.kind.guide.to_string();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    options_dialog::open_without_preview(workspace, spec, guide, insert, window, cx)
                })
                .log_err();
        });
    }

    fn edit_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.selected else {
            return;
        };
        let Some(statement) = self.statements.get(index).cloned() else {
            return;
        };
        if statement.multiline {
            self.show_error(
                format!(
                    "{} goes on over several lines. Change it in the code.",
                    statement.name
                ),
                cx,
            );
            return;
        }
        let kind = self.kind;
        let call = kind.call(&statement.name);
        let values = call.and_then(|call| field_values(call, &statement.arguments));
        let (fields, description) = match (call, &values) {
            (Some(call), Some(values)) => (call_fields(call, values), call.description),
            _ => (
                vec![
                    OptionField::text(ARGUMENTS_KEY, "Arguments", "What it's given, as Ruby.", "")
                        .initial(statement.arguments.clone()),
                ],
                call.map_or("Its arguments are more than its fields can show.", |call| {
                    call.description
                }),
            ),
        };
        let structured = values.is_some();
        let name = statement.name.clone();
        let spec = OptionsSpec {
            id: "rails-ruby-call",
            title: format!("Edit {}", statement.name).into(),
            description: description.into(),
            run_label: "Save",
            fields,
            build: Rc::new(move |values| {
                let arguments = match kind.call(&name) {
                    Some(call) if structured => arguments_code(call, values)?,
                    _ => values.text(ARGUMENTS_KEY).to_string(),
                };
                Ok(DialogCommand::Insert(arguments))
            }),
        };
        let insert = self.edit_handler(cx, move |text, arguments| {
            let parsed = parse_file(kind, text);
            let statement = parsed.statements.into_iter().nth(index)?;
            let code = call_code(
                &receiver(parsed.variable.as_deref()),
                &statement.name,
                arguments,
            );
            (text.get(statement.code.clone())? != code).then(|| (statement.code.clone(), code))
        });
        self.open_dialog(spec, insert, window, cx);
    }

    fn add_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self.kind;
        let calls = kind.calls();
        let is_importmap = kind.path == IMPORTMAP.path;
        let mut choices = Vec::new();
        if is_importmap {
            choices.push(PIN_PACKAGE.to_string());
        }
        choices.extend(calls.iter().map(|call| call.name.to_string()));
        let mut fields = vec![OptionField::choice(
            CALL_KEY,
            kind.name_title,
            "What it adds.",
            choices,
        )];
        if is_importmap {
            fields.push(
                OptionField::text(
                    PACKAGE_KEY,
                    "Package",
                    "The npm package, such as local-time, or local-time@3.0.2 for a version. bin/importmap pin downloads it to vendor/javascript and pins it.",
                    "local-time",
                )
                .shown_when(CALL_KEY, &[PIN_PACKAGE]),
            );
        }
        let existing = self
            .statements
            .iter()
            .map(|statement| statement.name.clone())
            .collect::<Vec<_>>();
        let unique_calls = self.is_policy();
        // A field several calls take, such as the sources of every
        // directive, is one field shown for each of them.
        let mut keys: Vec<&'static str> = Vec::new();
        for call in calls {
            for param in call.params {
                if keys.contains(&param.key) {
                    continue;
                }
                keys.push(param.key);
                let key = param.key;
                let takes = move |name: &str| {
                    kind.call(name)
                        .is_some_and(|call| call.params.iter().any(|param| param.key == key))
                };
                fields.extend(
                    param_fields(param, &|_| String::new())
                        .into_iter()
                        .map(|field| field.shown_if(CALL_KEY, takes)),
                );
            }
        }
        let spec = OptionsSpec {
            id: "rails-ruby-call-add",
            title: kind.add_label.into(),
            description: kind.add_tooltip.into(),
            run_label: "Add",
            fields,
            build: Rc::new(move |values| {
                let name = values.choice(CALL_KEY);
                if name == PIN_PACKAGE {
                    let package = values.text(PACKAGE_KEY);
                    if package.is_empty() {
                        return Err("Enter the package.");
                    }
                    if package.contains(char::is_whitespace) {
                        return Err("Package takes one npm package, such as local-time.");
                    }
                    return Ok(DialogCommand::Insert(format!("{PIN_PACKAGE}\n{package}")));
                }
                let call = kind.call(name).ok_or(kind.pick_message)?;
                if unique_calls && existing.iter().any(|existing| existing == name) {
                    return Err("The file has that directive already. Edit it instead.");
                }
                let arguments = arguments_code(call, values)?;
                Ok(DialogCommand::Insert(format!("{name}\n{arguments}")))
            }),
        };
        let edit = self.edit_handler(cx, move |text, built| {
            let (name, arguments) = built.split_once('\n')?;
            Some(addition_edit(kind, text, name, arguments))
        });
        let workspace = self.workspace.clone();
        // A package is pinned by bin/importmap, which also downloads it, so
        // the pin doesn't point at a file the app doesn't have.
        let insert: InsertHandler = Rc::new(move |built, window, cx| {
            match built.strip_prefix(&format!("{PIN_PACKAGE}\n")) {
                Some(package) => {
                    let package = package.to_string();
                    workspace
                        .update(cx, |workspace, cx| {
                            crate::run_project_command(
                                workspace,
                                "bin/importmap",
                                "importmap",
                                vec!["pin".to_string(), package],
                                window,
                                cx,
                            )
                        })
                        .log_err();
                }
                None => edit(built, window, cx),
            }
        });
        self.open_dialog(spec, insert, window, cx);
    }

    /// Turns on the policy the generated initializer has commented out.
    fn enable_policy(&mut self, cx: &mut Context<Self>) {
        let text = self.buffer.read(cx).text();
        let Some(range) = commented_policy(&text) else {
            return;
        };
        let Some(lines) = text.get(range.clone()) else {
            return;
        };
        let uncommented = uncomment(lines);
        self.buffer.update(cx, |buffer, cx| {
            buffer.edit([(range, uncommented)], None, cx)
        });
    }

    /// Opens the dialog of the policy's settings outside its block, such as
    /// the nonces and whether it only reports.
    fn edit_policy_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_block {
            self.show_error(
                "The file has no policy yet. Use Add Directive to start one.",
                cx,
            );
            return;
        }
        let current = |key: &str| {
            self.policy_settings
                .iter()
                .find(|line| line.key == key)
                .map(|line| line.value.clone())
                .unwrap_or_default()
        };
        let fields = POLICY_SETTINGS
            .iter()
            .map(|setting| {
                let value = current(setting.key);
                match setting.kind {
                    PolicySettingKind::Ruby => OptionField::text(
                        setting.key,
                        setting.title,
                        setting.description,
                        setting.placeholder,
                    )
                    .initial(value),
                    PolicySettingKind::Directives => OptionField::picks(
                        setting.key,
                        setting.title,
                        setting.description,
                        Source::Fixed(NONCE_DIRECTIVES),
                        "None",
                    )
                    .initial(word_list(&value).unwrap_or_default().join(" ")),
                    PolicySettingKind::Switch => OptionField::switch(
                        setting.key,
                        setting.title,
                        setting.description,
                        value == "true",
                    ),
                }
            })
            .collect();
        let spec = OptionsSpec {
            id: "rails-content-security-policy-settings",
            title: "Edit Policy Settings".into(),
            description: "Settings of the policy outside its directives.".into(),
            run_label: "Save",
            fields,
            build: Rc::new(|values| {
                let mut built = String::new();
                for setting in POLICY_SETTINGS {
                    let value = match setting.kind {
                        PolicySettingKind::Ruby => values.text(setting.key).to_string(),
                        PolicySettingKind::Directives => {
                            let directives = list_items(values.text(setting.key))
                                .collect::<Vec<_>>()
                                .join(" ");
                            if directives.is_empty() {
                                String::new()
                            } else {
                                format!("%w({directives})")
                            }
                        }
                        PolicySettingKind::Switch if values.switch(setting.key) => {
                            "true".to_string()
                        }
                        PolicySettingKind::Switch => String::new(),
                    };
                    built.push_str(&format!("{}={value}\n", setting.key));
                }
                Ok(DialogCommand::Insert(built))
            }),
        };
        let kind = self.kind;
        let insert = self.edit_handler(cx, move |text, built| {
            let values = built
                .lines()
                .filter_map(|line| line.split_once('='))
                .map(|(key, value)| (key, value.to_string()))
                .collect::<Vec<_>>();
            let edited = set_policy_settings(kind, text, &values)?;
            minimal_edit(text, &edited)
        });
        self.open_dialog(spec, insert, window, cx);
    }

    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(statement) = self
            .selected
            .and_then(|selected| self.statements.get(selected))
        else {
            return;
        };
        let text = self.buffer.read(cx).text();
        let range = deletion_range(&text, statement);
        self.selected = None;
        self.buffer
            .update(cx, |buffer, cx| buffer.edit([(range, "")], None, cx));
    }

    fn selected_point(&self, cx: &App) -> Option<Point> {
        let statement = self.statements.get(self.selected?)?;
        let snapshot = self.buffer.read(cx).snapshot();
        Some(snapshot.offset_to_point(statement.code.start.min(snapshot.len())))
    }

    fn show_in_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        visual_editor::show_code_deferred(self.workspace.clone(), cx.entity_id(), window, cx);
    }

    fn deploy_context_menu(
        &mut self,
        index: usize,
        position: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select(Some(index), cx);
        let focus_handle = self.focus_handle.clone();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            menu.context(focus_handle)
                .action("Edit…", EditCall.boxed_clone())
                .separator()
                .action("Show in Code", ShowCallInCode.boxed_clone())
                .separator()
                .action("Delete", DeleteCall.boxed_clone())
        });
        window.focus(&menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
                if this
                    .context_menu
                    .as_ref()
                    .is_some_and(|(menu, _, _)| menu.focus_handle(cx).contains_focused(window, cx))
                {
                    window.focus(&this.focus_handle, cx);
                }
                this.context_menu = None;
                cx.notify();
            });
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }

    /// What the policy's settings outside its block do, such as which
    /// directives get a nonce.
    fn policy_summary(&self) -> Option<String> {
        if !self.is_policy() || !self.has_block {
            return None;
        }
        let value = |key: &str| {
            self.policy_settings
                .iter()
                .find(|line| line.key == key)
                .map(|line| line.value.as_str())
        };
        let mut parts = Vec::new();
        if value("nonce_generator").is_some() {
            match value("nonce_directives").and_then(word_list) {
                Some(directives) if !directives.is_empty() => {
                    parts.push(format!("Nonces for {}", directives.join(", ")))
                }
                _ => parts.push("Nonces".to_string()),
            }
        }
        if value("nonce_auto") == Some("true") {
            parts.push("nonce on tags".to_string());
        }
        if value("report_only") == Some("true") {
            parts.push("reports only".to_string());
        }
        Some(if parts.is_empty() {
            "No nonces".to_string()
        } else {
            parts.join(" · ")
        })
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let policy_summary = self.policy_summary();
        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .justify_end()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .when_some(policy_summary, |toolbar, summary| {
                toolbar
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(summary)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                    .child(
                        Button::new("edit-policy-settings", "Policy Settings…")
                            .tooltip(Tooltip::text(
                                "Changes the nonces, and whether the policy only reports.",
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_policy_settings(window, cx)
                            })),
                    )
            })
            .when(self.commented_policy, |toolbar| {
                toolbar.child(
                    Button::new("enable-policy", "Enable Policy")
                        .tooltip(Tooltip::text(
                            "Turns on the policy the file has commented out.",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.enable_policy(cx))),
                )
            })
            .child(
                Button::new("add-call", self.kind.add_label)
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                    .tooltip(Tooltip::text(self.kind.add_tooltip))
                    .on_click(cx.listener(|this, _, window, cx| this.add_call(window, cx))),
            )
    }

    fn columns(name: AnyElement, arguments: AnyElement) -> Div {
        h_flex()
            .w_full()
            .child(
                div()
                    .w(NAME_COLUMN_WIDTH)
                    .flex_none()
                    .min_w_0()
                    .overflow_x_hidden()
                    .px_2()
                    .child(name),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_x_hidden()
                    .px_2()
                    .child(arguments),
            )
    }

    fn render_header(&self) -> AnyElement {
        let heading = |text: &'static str| {
            Label::new(text)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element()
        };
        Self::columns(heading(self.kind.name_title), heading("Arguments"))
            .py_0p5()
            .into_any_element()
    }

    fn render_statement(
        &self,
        index: usize,
        statement: &Statement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let selected = self.selected == Some(index);
        let arguments = if statement.multiline {
            format!("{} …", statement.arguments)
        } else {
            statement.arguments.clone()
        };
        let description = self.kind.call(&statement.name).map(|call| call.description);
        Self::columns(
            Label::new(statement.name.clone())
                .size(LabelSize::Small)
                .color(Color::Accent)
                .buffer_font(cx)
                .truncate()
                .into_any_element(),
            Label::new(arguments)
                .size(LabelSize::Small)
                .buffer_font(cx)
                .truncate()
                .into_any_element(),
        )
        .id(("ruby-call", index))
        .flex_none()
        .py_0p5()
        .when_some(description, |row, description| {
            row.tooltip(Tooltip::text(description))
        })
        .when(selected, |row| row.bg(colors.element_selected))
        .when(!selected, |row| {
            row.hover(|style| style.bg(colors.ghost_element_hover))
        })
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.deploy_context_menu(index, event.position, window, cx);
            }),
        )
        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
            window.focus(&this.focus_handle, cx);
            this.select(Some(index), cx);
            if event.click_count() >= 2 {
                this.edit_selected(window, cx);
            }
        }))
        .into_any_element()
    }
}

impl EventEmitter<ItemEvent> for RubyCallsEditor {}

impl Focusable for RubyCallsEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for RubyCallsEditor {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.kind.file_name.into()
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn breadcrumb_location(&self, _cx: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::PrimaryLeft
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        visual_editor::file_breadcrumbs(&self.buffer, &self.project, cx)
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.buffer.read(cx).is_dirty()
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.buffer.read(cx).has_conflict()
    }

    fn can_save(&self, _cx: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        _options: SaveOptions,
        project: Entity<Project>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let buffer = self.buffer.clone();
        project.update(cx, |project, cx| project.save_buffer(buffer, cx))
    }
}

impl Render for RubyCallsEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let statements = self.statements.clone();
        let rows = statements
            .iter()
            .enumerate()
            .map(|(index, statement)| self.render_statement(index, statement, cx))
            .collect::<Vec<_>>();
        let empty_message = if self.commented_policy {
            "The policy is commented out. Use Enable Policy to turn it on, or Add Directive to start one of your own."
        } else {
            self.kind.empty_message
        };
        v_flex()
            .size_full()
            // The pane puts its toolbar above the item, so the item has to
            // shrink to fit under it rather than keep its content's height.
            .min_h_0()
            .key_context("RailsRubyCallsEditor")
            .track_focus(&self.focus_handle)
            .bg(colors.editor_background)
            .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| this.select_offset(1, cx)))
            .on_action(
                cx.listener(|this, _: &menu::SelectPrevious, _, cx| this.select_offset(-1, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::Confirm, window, cx| this.edit_selected(window, cx)),
            )
            .on_action(cx.listener(|this, _: &EditCall, window, cx| this.edit_selected(window, cx)))
            .on_action(cx.listener(|this, _: &DeleteCall, _, cx| this.delete_selected(cx)))
            .on_action(cx.listener(|this, _: &EnablePolicy, _, cx| this.enable_policy(cx)))
            .on_action(cx.listener(|this, _: &EditPolicySettings, window, cx| {
                this.edit_policy_settings(window, cx)
            }))
            .on_action(cx.listener(|this, _: &editor::actions::Undo, _, cx| {
                this.buffer.update(cx, |buffer, cx| buffer.undo(cx));
            }))
            .on_action(cx.listener(|this, _: &editor::actions::Redo, _, cx| {
                this.buffer.update(cx, |buffer, cx| buffer.redo(cx));
            }))
            .on_action(
                cx.listener(|this, _: &ShowCallInCode, window, cx| this.show_in_code(window, cx)),
            )
            .child(self.render_toolbar(cx))
            .when(!statements.is_empty(), |this| {
                this.child(
                    div()
                        .border_b_1()
                        .border_color(colors.border_variant)
                        .child(self.render_header()),
                )
            })
            // The scrollbar goes on a wrapper rather than on the list: on the
            // list it would scroll with the rows and count toward their height.
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .id("ruby-calls")
                            .size_full()
                            .pb_2()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .children(rows)
                            .when(statements.is_empty(), |list| {
                                list.child(
                                    div().p_2().child(
                                        Label::new(empty_message)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    ),
                                )
                            }),
                    )
                    .vertical_scrollbar_for(&self.scroll_handle, window, cx),
            )
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::declarations::CONTENT_SECURITY_DIRECTIVES;

    const IMPORTMAP_RB: &str = r#"# Pin npm packages by running ./bin/importmap

pin "application"
pin "@hotwired/turbo-rails", to: "turbo.min.js"
pin "@hotwired/stimulus", to: "stimulus.min.js", preload: false
pin_all_from "app/javascript/controllers", under: "controllers"
"#;

    const INFLECTIONS_RB: &str = r#"# Add new inflection rules using the following format.
# ActiveSupport::Inflector.inflections(:en) do |inflect|
#   inflect.plural /^(ox)$/i, "\\1en"
# end

ActiveSupport::Inflector.inflections(:en) do |inflect|
  inflect.irregular "person", "people"
  inflect.uncountable %w( fish sheep )
end
"#;

    const CSP_RB: &str = r#"Rails.application.configure do
  config.content_security_policy do |policy|
    policy.default_src :self, :https
    policy.script_src  :self, "https://cdn.example.com"
  end

  config.content_security_policy_nonce_directives = %w(script-src style-src)
end
"#;

    fn names(kind: &CallsFile, text: &str) -> Vec<(String, String)> {
        parse_file(kind, text)
            .statements
            .into_iter()
            .map(|statement| (statement.name, statement.arguments))
            .collect()
    }

    fn applied(text: &str, (range, new_text): (Range<usize>, String)) -> String {
        let mut text = text.to_string();
        text.replace_range(range, &new_text);
        text
    }

    #[test]
    fn test_calls_files() {
        assert!(calls_file("config/importmap.rb").is_some());
        assert!(calls_file("app/config/initializers/inflections.rb").is_some());
        assert!(calls_file("config/initializers/content_security_policy.rb").is_some());
        assert!(calls_file("config/routes.rb").is_none());
        assert_eq!(CSP_CALLS.len(), CONTENT_SECURITY_DIRECTIVES.len() + 1);
        assert!(
            CSP_CALLS.iter().all(|call| call.name == "report_uri"
                || CONTENT_SECURITY_DIRECTIVES.contains(&call.name))
        );
    }

    #[test]
    fn test_importmap() {
        assert_eq!(
            names(&IMPORTMAP, IMPORTMAP_RB),
            vec![
                ("pin".to_string(), "\"application\"".to_string()),
                (
                    "pin".to_string(),
                    "\"@hotwired/turbo-rails\", to: \"turbo.min.js\"".to_string()
                ),
                (
                    "pin".to_string(),
                    "\"@hotwired/stimulus\", to: \"stimulus.min.js\", preload: false".to_string()
                ),
                (
                    "pin_all_from".to_string(),
                    "\"app/javascript/controllers\", under: \"controllers\"".to_string()
                ),
            ]
        );
        let pin = IMPORTMAP.call("pin").expect("pin is known");
        assert_eq!(
            field_values(
                pin,
                "\"@hotwired/stimulus\", to: \"stimulus.min.js\", preload: false"
            ),
            Some(vec![
                ("name", "@hotwired/stimulus".to_string()),
                ("to", "stimulus.min.js".to_string()),
                ("preload", "false".to_string()),
            ])
        );
        assert_eq!(field_values(pin, "\"a\", integrity: true"), None);
        let edit = addition_edit(&IMPORTMAP, IMPORTMAP_RB, "pin", "\"local-time\"");
        assert!(
            applied(IMPORTMAP_RB, edit).ends_with("under: \"controllers\"\npin \"local-time\"\n")
        );
    }

    #[test]
    fn test_inflections() {
        assert_eq!(
            names(&INFLECTIONS, INFLECTIONS_RB),
            vec![
                (
                    "irregular".to_string(),
                    "\"person\", \"people\"".to_string()
                ),
                ("uncountable".to_string(), "%w( fish sheep )".to_string()),
            ]
        );
        let uncountable = INFLECTIONS.call("uncountable").expect("it's known");
        assert_eq!(
            field_values(uncountable, "%w( fish sheep )"),
            Some(vec![("words", "fish sheep".to_string())])
        );
        let plural = INFLECTIONS.call("plural").expect("it's known");
        assert_eq!(
            field_values(plural, "/^(ox)$/i, \"\\\\1en\""),
            Some(vec![
                ("rule", "/^(ox)$/i".to_string()),
                ("replacement", "\\1en".to_string()),
            ])
        );
        let edit = addition_edit(&INFLECTIONS, INFLECTIONS_RB, "acronym", "\"RESTful\"");
        assert!(
            applied(INFLECTIONS_RB, edit)
                .ends_with("%w( fish sheep )\n  inflect.acronym \"RESTful\"\nend\n")
        );
    }

    #[test]
    fn test_ci() {
        let text = "# Run using bin/ci

CI.run do
  step \"Setup\", \"bin/setup --skip-server\"

  step \"Style: Ruby\", \"bin/rubocop\"
  step \"Tests: Rails\", \"bin/rails test\"

  # Optional: set a green GitHub commit status to unblock PR merge.
  # if success?
  #   step \"Signoff: All systems go.\", \"gh signoff\"
  # end
end
";
        assert!(calls_file("config/ci.rb").is_some());
        assert_eq!(
            names(&CI, text),
            vec![
                (
                    "step".to_string(),
                    "\"Setup\", \"bin/setup --skip-server\"".to_string()
                ),
                (
                    "step".to_string(),
                    "\"Style: Ruby\", \"bin/rubocop\"".to_string()
                ),
                (
                    "step".to_string(),
                    "\"Tests: Rails\", \"bin/rails test\"".to_string()
                ),
            ]
        );
        let step = CI.call("step").expect("it's known");
        assert_eq!(
            field_values(step, "\"Style: Ruby\", \"bin/rubocop\""),
            Some(vec![
                ("title", "Style: Ruby".to_string()),
                ("command", "bin/rubocop".to_string()),
            ])
        );
        let edit = addition_edit(
            &CI,
            text,
            "step",
            "\"Tests: System\", \"bin/rails test:system\"",
        );
        assert!(applied(text, edit).contains(
            "  step \"Tests: Rails\", \"bin/rails test\"\n  step \"Tests: System\", \"bin/rails test:system\"\n\n  # Optional"
        ));
        let edit = addition_edit(&CI, "", "step", "\"Setup\", \"bin/setup\"");
        assert_eq!(
            applied("", edit),
            "CI.run do\n  step \"Setup\", \"bin/setup\"\nend\n"
        );
    }

    #[test]
    fn test_new_block() {
        let text = "# Be sure to restart your server.\n\n# ActiveSupport::Inflector.inflections(:en) do |inflect|\n# end\n";
        assert!(names(&INFLECTIONS, text).is_empty());
        let edit = addition_edit(&INFLECTIONS, text, "acronym", "\"API\"");
        assert!(applied(text, edit).ends_with(
            "# end\n\nActiveSupport::Inflector.inflections(:en) do |inflect|\n  inflect.acronym \"API\"\nend\n"
        ));
        let edit = addition_edit(&CONTENT_SECURITY_POLICY, "", "default_src", ":self");
        assert_eq!(
            applied("", edit),
            "Rails.application.configure do\n  config.content_security_policy do |policy|\n    policy.default_src :self\n  end\nend\n"
        );
    }

    #[test]
    fn test_content_security_policy() {
        assert_eq!(
            names(&CONTENT_SECURITY_POLICY, CSP_RB),
            vec![
                ("default_src".to_string(), ":self, :https".to_string()),
                (
                    "script_src".to_string(),
                    ":self, \"https://cdn.example.com\"".to_string()
                ),
            ]
        );
        let script_src = CONTENT_SECURITY_POLICY
            .call("script_src")
            .expect("it's known");
        assert_eq!(
            field_values(script_src, ":self, \"https://cdn.example.com\""),
            Some(vec![
                ("sources", "self".to_string()),
                ("hosts", "https://cdn.example.com".to_string()),
            ])
        );
        let edit = addition_edit(&CONTENT_SECURITY_POLICY, CSP_RB, "img_src", ":self, :data");
        assert!(
            applied(CSP_RB, edit)
                .contains("\"https://cdn.example.com\"\n    policy.img_src :self, :data\n  end\n")
        );
    }

    const GENERATED_CSP_RB: &str = r#"# Be sure to restart your server when you modify this file.

# Rails.application.configure do
#   config.content_security_policy do |policy|
#     policy.default_src :self, :https
#     # Specify URI for violation reports
#     # policy.report_uri "/csp-violation-report-endpoint"
#   end
#
#   config.content_security_policy_nonce_generator = ->(request) { request.session.id.to_s }
#   config.content_security_policy_nonce_directives = %w(script-src style-src)
#
#   # config.content_security_policy_report_only = true
# end
"#;

    #[test]
    fn test_enabling_the_generated_policy() {
        assert!(names(&CONTENT_SECURITY_POLICY, GENERATED_CSP_RB).is_empty());
        let range = commented_policy(GENERATED_CSP_RB).expect("it has the commented policy");
        let mut text = GENERATED_CSP_RB.to_string();
        let uncommented = uncomment(&text[range.clone()]);
        text.replace_range(range, &uncommented);
        assert!(text.contains(
            "\nRails.application.configure do\n  config.content_security_policy do |policy|\n    policy.default_src :self, :https\n    # Specify URI"
        ));
        assert!(text.contains("\n  # config.content_security_policy_report_only = true\nend\n"));
        assert_eq!(
            names(&CONTENT_SECURITY_POLICY, &text),
            vec![("default_src".to_string(), ":self, :https".to_string())]
        );
        assert!(commented_policy(CSP_RB).is_none());

        let edited = set_policy_settings(
            &CONTENT_SECURITY_POLICY,
            &text,
            &[
                ("nonce_generator", String::new()),
                ("nonce_directives", "%w(script-src)".to_string()),
                ("report_only", "true".to_string()),
            ],
        )
        .expect("the settings apply");
        assert!(!edited.contains("nonce_generator"));
        assert!(
            edited.contains("  config.content_security_policy_nonce_directives = %w(script-src)\n")
        );
        assert!(edited.contains("\n  config.content_security_policy_report_only = true\nend\n"));
    }

    #[test]
    fn test_new_policy_setting_goes_after_the_block() {
        let edited = set_policy_settings(
            &CONTENT_SECURITY_POLICY,
            CSP_RB,
            &[("nonce_auto", "true".to_string())],
        )
        .expect("the setting applies");
        assert!(edited.contains(
            "  end\n  config.content_security_policy_nonce_auto = true\n\n  config.content_security_policy_nonce_directives"
        ));
    }
}
