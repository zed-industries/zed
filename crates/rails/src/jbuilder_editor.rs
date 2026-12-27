//! A visual editor of Jbuilder templates (`*.json.jbuilder`). Each `json.`
//! call is a row, under the block it's in, and is changed in a dialog with a
//! field per argument. Only a call's own line changes, so the template's
//! comments and other Ruby stay as they are.

use std::{ops::Range, path::PathBuf, rc::Rc};

use anyhow::Result;
use fs::Fs;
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
use crate::options_dialog::{self, DialogCommand, InsertHandler, OptionField, OptionsSpec};
use crate::project_facts::{Source, rails_root, singularize};
use crate::ruby_calls_editor::split_argument_ranges;
use crate::schema_editor::{parse_schema, unquote};
use crate::validation_dialog::ruby_string;

actions!(
    jbuilder_editor,
    [
        /// Opens the dialog that edits the selected call.
        EditStatement,
        /// Deletes the selected call, with the block it opens.
        DeleteStatement,
        /// Opens the dialog that adds a call inside the selected block.
        AddInside,
        /// Shows the code, with the cursor on the selected call.
        ShowStatementInCode,
    ]
);

const INDENT: usize = 2;
const NAME_COLUMN_WIDTH: Pixels = px(240.);
const DEPTH_INDENT: Pixels = px(16.);
const GUIDE: &str = "https://github.com/rails/jbuilder";

// Reading the template

#[derive(Clone, Debug, PartialEq, Eq)]
enum StatementKind {
    /// A `json.` call: `method` is the key it sets, or a method such as
    /// `extract!`; `arguments` are as written.
    Json { method: String, arguments: String },
    /// Other Ruby, such as an `if` around calls.
    Ruby(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Statement {
    kind: StatementKind,
    /// How many blocks it's in.
    depth: usize,
    /// The variables of the block it opens, without their bars: `comment`
    /// for `do |comment|`, and empty for a plain `do`.
    block: Option<String>,
    /// Its code on its first line, with the `do` that opens its block.
    code: Range<usize>,
    /// Its lines, and those of its block through its `end`.
    lines: Range<usize>,
    /// Where the line that ends its block starts.
    block_end: Option<usize>,
    comment_start: usize,
    /// Whether its arguments go on over several lines.
    multiline: bool,
}

impl Statement {
    fn indent(&self) -> usize {
        self.code.start - self.lines.start
    }

    fn method(&self) -> Option<&str> {
        match &self.kind {
            StatementKind::Json { method, .. } => Some(method),
            StatementKind::Ruby(_) => None,
        }
    }
}

const KEYWORD_BLOCKS: &[&str] = &[
    "if", "unless", "while", "until", "case", "begin", "def", "class", "module", "for",
];
/// The words that go on a block an `if` or a `case` opened.
const BLOCK_CONTINUATIONS: &[&str] = &["else", "elsif", "when", "in", "rescue", "ensure"];

fn first_word(code: &str) -> &str {
    code.split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .next()
        .unwrap_or_default()
}

/// How many more brackets `code` opens than it closes, minding strings.
fn bracket_balance(code: &str) -> isize {
    let mut open = 0;
    let mut quote = None;
    let mut escaped = false;
    for character in code.chars() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if character == '\\' => escaped = true,
            Some(close) if character == close => quote = None,
            Some(_) => {}
            None => match character {
                '"' | '\'' => quote = Some(character),
                '(' | '[' | '{' => open += 1,
                ')' | ']' | '}' => open -= 1,
                _ => {}
            },
        }
    }
    open
}

fn opens_block(code: &str) -> bool {
    open_brackets(code) - bracket_balance(code) > 0 || KEYWORD_BLOCKS.contains(&first_word(code))
}

/// `code` without the `do` or `do |item|` at its end, and that block's
/// variables.
fn split_block(code: &str) -> (&str, Option<String>) {
    let code = code.trim_end();
    if code == "do" {
        return ("", Some(String::new()));
    }
    if let Some(head) = code.strip_suffix(" do") {
        return (head.trim_end(), Some(String::new()));
    }
    if let Some(before) = code.strip_suffix('|')
        && let Some(open) = before.rfind('|')
        && let Some(head) = before[..open].trim_end().strip_suffix("do")
        && (head.is_empty() || head.ends_with(char::is_whitespace))
    {
        return (head.trim_end(), Some(before[open + 1..].trim().to_string()));
    }
    (code, None)
}

/// The method and arguments of the call `json.method arguments`, with
/// `json.(object, :a)` read as the `extract!` it stands for.
fn parse_json_call(code: &str) -> Option<(String, String)> {
    let rest = code.strip_prefix("json")?;
    if let Some(inner) = rest.strip_prefix(".(") {
        return Some((
            "extract!".to_string(),
            inner.strip_suffix(')')?.trim().to_string(),
        ));
    }
    let rest = rest.strip_prefix('.')?;
    let mut name_end = rest
        .find(|character: char| !(character.is_alphanumeric() || character == '_'))
        .unwrap_or(rest.len());
    if rest[name_end..].starts_with(['!', '?']) {
        name_end += 1;
    }
    let name = &rest[..name_end];
    if !name.starts_with(|character: char| character.is_lowercase() || character == '_') {
        return None;
    }
    let after = &rest[name_end..];
    let arguments = if after.is_empty() {
        ""
    } else if let Some(inner) = after
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
        && bracket_balance(inner) == 0
    {
        inner
    } else if after.starts_with(char::is_whitespace) && !after.trim_start().starts_with('=') {
        after.trim()
    } else {
        return None;
    };
    Some((name.to_string(), arguments.trim().to_string()))
}

fn parse_template(text: &str) -> Vec<Statement> {
    let mut statements: Vec<Statement> = Vec::new();
    // The statements whose blocks are open, innermost last.
    let mut open: Vec<usize> = Vec::new();
    let mut brackets: isize = 0;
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
        if brackets > 0 || continuing {
            brackets += bracket_balance(code);
            continuing = continues_line(code);
            let opens = brackets <= 0 && !continuing && opens_block(code);
            if let Some(index) = statements.len().checked_sub(1) {
                if let Some(statement) = statements.get_mut(index) {
                    statement.lines.end = offset;
                    statement.multiline = true;
                    if opens {
                        statement.block = Some(split_block(code).1.unwrap_or_default());
                    }
                }
                if opens {
                    open.push(index);
                }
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
        let word = first_word(code);
        if word == "end" || code.starts_with('}') {
            if let Some(index) = open.pop()
                && let Some(statement) = statements.get_mut(index)
            {
                statement.lines.end = offset;
                statement.block_end = Some(line_start);
            }
            comment_start = None;
            continue;
        }
        let depth = if BLOCK_CONTINUATIONS.contains(&word) {
            open.len().saturating_sub(1)
        } else {
            open.len()
        };
        brackets = bracket_balance(code);
        continuing = continues_line(code);
        let opens = brackets <= 0 && !continuing && opens_block(code);
        let (head, block) = if opens {
            split_block(code)
        } else {
            (code, None)
        };
        let kind = match parse_json_call(head) {
            Some((method, arguments)) => StatementKind::Json { method, arguments },
            None => StatementKind::Ruby(code.to_string()),
        };
        let index = statements.len();
        statements.push(Statement {
            kind,
            depth,
            block: if opens {
                Some(block.unwrap_or_default())
            } else {
                None
            },
            code: line_start + indent..line_start + indent + code.len(),
            lines: line_start..offset,
            block_end: None,
            comment_start: comment_start.take().unwrap_or(line_start),
            multiline: brackets > 0 || continuing,
        });
        if opens {
            open.push(index);
        }
    }
    statements
}

fn split_arguments(code: &str) -> Vec<&str> {
    split_argument_ranges(code)
        .into_iter()
        .filter_map(|range| code.get(range))
        .collect()
}

/// The name of the symbol `code`, such as `name` for `:name`.
fn symbol_name(code: &str) -> Option<String> {
    let name = code.trim().strip_prefix(':')?;
    match unquote(name) {
        Some(quoted) => Some(quoted),
        None => is_identifier(name).then(|| name.to_string()),
    }
}

fn is_identifier(name: &str) -> bool {
    name.starts_with(|character: char| character.is_alphabetic() || character == '_')
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_')
}

fn symbol_code(name: &str) -> String {
    if is_identifier(name) {
        format!(":{name}")
    } else {
        format!(":{}", ruby_string(name))
    }
}

/// A keyword argument's key and value, such as `partial` and `"a"` for
/// `partial: "a"`.
fn keyword_split(argument: &str) -> Option<(&str, &str)> {
    let (key, value) = argument.split_once(':')?;
    (is_identifier(key) && value.starts_with(char::is_whitespace)).then(|| (key, value.trim()))
}

// What a call makes, and the dialogs' fields for it

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Attributes,
    Key,
    Object,
    Objects,
    Partial,
    Array,
    Merge,
}

impl Shape {
    const ALL: [Shape; 7] = [
        Shape::Attributes,
        Shape::Key,
        Shape::Object,
        Shape::Objects,
        Shape::Partial,
        Shape::Array,
        Shape::Merge,
    ];

    fn label(self) -> &'static str {
        match self {
            Shape::Attributes => "Attributes",
            Shape::Key => "Key",
            Shape::Object => "Object",
            Shape::Objects => "Array of Objects",
            Shape::Partial => "Partial",
            Shape::Array => "Array",
            Shape::Merge => "Merge",
        }
    }

    fn from_label(label: &str) -> Option<Shape> {
        Self::ALL.into_iter().find(|shape| shape.label() == label)
    }

    fn description(self) -> &'static str {
        match self {
            Shape::Attributes => {
                "Adds attributes of an object as keys of the same names, with json.extract!."
            }
            Shape::Key => "Adds a key with the value of some Ruby.",
            Shape::Object => "Adds a key whose value is an object, built by the calls inside it.",
            Shape::Objects => {
                "Adds a key whose value is an array, with an object for each item of a collection."
            }
            Shape::Partial => "Adds the JSON of a partial, with json.partial!.",
            Shape::Array => {
                "Makes the JSON an array of a collection's items, with json.array!: each rendered by a partial, as some of its attributes, or by the calls inside it."
            }
            Shape::Merge => "Adds the keys of a hash, with json.merge!.",
        }
    }

    /// The fields of the dialogs that add or edit a call of this shape.
    fn keys(self) -> &'static [&'static str] {
        match self {
            Shape::Attributes => &[OBJECT_KEY, ATTRIBUTES_KEY],
            Shape::Key => &[NAME_KEY, VALUE_KEY],
            Shape::Object => &[NAME_KEY],
            Shape::Objects => &[NAME_KEY, COLLECTION_KEY, VARIABLE_KEY],
            Shape::Partial => &[PARTIAL_KEY, LOCALS_KEY],
            Shape::Array => &[
                COLLECTION_KEY,
                PARTIAL_KEY,
                AS_KEY,
                ATTRIBUTES_KEY,
                VARIABLE_KEY,
            ],
            Shape::Merge => &[HASH_KEY],
        }
    }
}

const SHAPE_KEY: &str = "shape";
const OBJECT_KEY: &str = "object";
const ATTRIBUTES_KEY: &str = "attributes";
const NAME_KEY: &str = "name";
const VALUE_KEY: &str = "value";
const COLLECTION_KEY: &str = "collection";
const VARIABLE_KEY: &str = "variable";
const PARTIAL_KEY: &str = "partial";
const LOCALS_KEY: &str = "locals";
const AS_KEY: &str = "as";
const HASH_KEY: &str = "hash";
/// The field that edits a call's arguments as Ruby, when its shape isn't
/// one the other fields show.
const ARGUMENTS_KEY: &str = "arguments";
/// The field that edits a line of Ruby that isn't a `json.` call.
const CODE_KEY: &str = "code";

/// What the template's folder suggests for its fields, such as the columns
/// of the table its resource is in.
#[derive(Clone, Debug, Default)]
struct Hints {
    /// `customer` in `app/views/customers`.
    singular: String,
    /// `customers/customer` in `app/views/customers`.
    partial: String,
    columns: Vec<String>,
    /// Whether the template is a partial, which gets its object as a local.
    is_partial: bool,
}

impl Hints {
    fn object(&self) -> String {
        if self.singular.is_empty() {
            "@record".to_string()
        } else if self.is_partial {
            self.singular.clone()
        } else {
            format!("@{}", self.singular)
        }
    }
}

fn field(key: &'static str, hints: &Hints) -> OptionField {
    let singular = if hints.singular.is_empty() {
        "item".to_string()
    } else {
        hints.singular.clone()
    };
    match key {
        OBJECT_KEY => OptionField::text(
            key,
            "Object",
            "Ruby for the object whose attributes are added.",
            hints.object(),
        ),
        ATTRIBUTES_KEY => OptionField::text(
            key,
            "Attributes",
            "The attributes, separated by spaces. Each becomes a key of the same name.",
            if hints.columns.is_empty() {
                "id name created_at updated_at".to_string()
            } else {
                hints.columns.join(" ")
            },
        ),
        NAME_KEY => OptionField::text(key, "Key", "The key in the JSON.", "url"),
        VALUE_KEY => OptionField::text(
            key,
            "Value",
            "Ruby for its value.",
            format!("{singular}_url({singular}, format: :json)"),
        ),
        COLLECTION_KEY => OptionField::text(
            key,
            "Collection",
            "Ruby for the items.",
            format!("@{}", crate::project_facts::pluralize(&singular)),
        ),
        VARIABLE_KEY => OptionField::text(
            key,
            "Item",
            "The name each item has inside the block, for the calls that build its JSON.",
            singular,
        ),
        PARTIAL_KEY => OptionField::text(
            key,
            "Partial",
            "The partial, by its path under app/views without the underscore.",
            if hints.partial.is_empty() {
                "posts/post".to_string()
            } else {
                hints.partial.clone()
            },
        )
        .suggest(Source::Partials, false),
        LOCALS_KEY => OptionField::text(
            key,
            "Locals",
            "Ruby for what the partial gets, as keyword arguments.",
            format!("{singular}: @{singular}"),
        ),
        AS_KEY => OptionField::text(
            key,
            "As",
            "The name each item has in the partial.",
            singular,
        ),
        HASH_KEY => OptionField::text(key, "Hash", "Ruby for the hash.", "{ total: @total }"),
        _ => OptionField::text(key, "Arguments", "What it's given, as Ruby.", ""),
    }
}

/// The shape of a call, with the values of its fields, when its arguments
/// are what those fields can show.
fn shape_of(
    method: &str,
    arguments: &str,
    block: Option<&str>,
) -> Option<(Shape, Vec<(&'static str, String)>)> {
    let parts = split_arguments(arguments);
    match method {
        "extract!" if block.is_none() => {
            let (object, attributes) = parts.split_first()?;
            let names = attributes
                .iter()
                .map(|attribute| symbol_name(attribute))
                .collect::<Option<Vec<_>>>()?;
            Some((
                Shape::Attributes,
                vec![
                    (OBJECT_KEY, object.to_string()),
                    (ATTRIBUTES_KEY, names.join(" ")),
                ],
            ))
        }
        "partial!" if block.is_none() => {
            let (partial, locals) = parts.split_first()?;
            Some((
                Shape::Partial,
                vec![
                    (PARTIAL_KEY, unquote(partial)?),
                    (LOCALS_KEY, locals.join(", ")),
                ],
            ))
        }
        "merge!" if block.is_none() && !arguments.is_empty() => {
            Some((Shape::Merge, vec![(HASH_KEY, arguments.to_string())]))
        }
        "array!" => {
            let (collection, rest) = parts.split_first()?;
            let mut values = vec![(COLLECTION_KEY, collection.to_string())];
            if let Some(variable) = block {
                if !rest.is_empty() {
                    return None;
                }
                values.push((VARIABLE_KEY, variable.to_string()));
                return Some((Shape::Array, values));
            }
            let mut partial = String::new();
            let mut item = String::new();
            let mut attributes = Vec::new();
            for part in rest {
                match keyword_split(part) {
                    Some(("partial", value)) => partial = unquote(value)?,
                    Some(("as", value)) => item = symbol_name(value)?,
                    Some(_) => return None,
                    None => attributes.push(symbol_name(part)?),
                }
            }
            if !partial.is_empty() {
                values.push((PARTIAL_KEY, partial));
                values.push((AS_KEY, item));
            } else if item.is_empty() {
                values.push((ATTRIBUTES_KEY, attributes.join(" ")));
            } else {
                return None;
            }
            Some((Shape::Array, values))
        }
        _ if method.ends_with(['!', '?']) => None,
        _ => match (block, parts.len()) {
            (None, 1..) => Some((
                Shape::Key,
                vec![
                    (NAME_KEY, method.to_string()),
                    (VALUE_KEY, arguments.to_string()),
                ],
            )),
            (Some(_), 0) => Some((Shape::Object, vec![(NAME_KEY, method.to_string())])),
            (Some(variable), 1) => Some((
                Shape::Objects,
                vec![
                    (NAME_KEY, method.to_string()),
                    (COLLECTION_KEY, arguments.to_string()),
                    (VARIABLE_KEY, variable.to_string()),
                ],
            )),
            _ => None,
        },
    }
}

/// A value of a dialog's field, trimmed.
type Value<'a> = &'a dyn Fn(&str) -> String;

fn attribute_symbols(text: &str) -> Vec<String> {
    text.split(|character: char| character.is_whitespace() || character == ',')
        .map(|name| name.trim_start_matches(':'))
        .filter(|name| !name.is_empty())
        .map(symbol_code)
        .collect()
}

fn block_code(variable: &str) -> String {
    if variable.is_empty() {
        "do".to_string()
    } else {
        format!("do |{variable}|")
    }
}

/// The first line of a call of `shape` with the values of its fields, and
/// whether it opens a block.
fn shape_code(shape: Shape, value: Value) -> Result<(String, bool), &'static str> {
    let required = |key: &str, message: &'static str| {
        let text = value(key);
        if text.is_empty() {
            Err(message)
        } else {
            Ok(text)
        }
    };
    let key_code = |name: &str, rest: &str| {
        let call = if is_identifier(name) && name.starts_with(char::is_lowercase) {
            format!("json.{name}")
        } else {
            format!("json.set! {},", ruby_string(name))
        };
        if rest.is_empty() {
            call.trim_end_matches(',').to_string()
        } else {
            format!("{call} {rest}")
        }
    };
    match shape {
        Shape::Attributes => {
            let object = required(OBJECT_KEY, "Enter the object.")?;
            let attributes = attribute_symbols(&value(ATTRIBUTES_KEY));
            if attributes.is_empty() {
                return Err("Enter the attributes.");
            }
            Ok((
                format!("json.extract! {object}, {}", attributes.join(", ")),
                false,
            ))
        }
        Shape::Key => {
            let name = required(NAME_KEY, "Enter the key.")?;
            let value = required(VALUE_KEY, "Enter the value.")?;
            Ok((key_code(&name, &value), false))
        }
        Shape::Object => {
            let name = required(NAME_KEY, "Enter the key.")?;
            Ok((format!("{} do", key_code(&name, "")), true))
        }
        Shape::Objects => {
            let name = required(NAME_KEY, "Enter the key.")?;
            let collection = required(COLLECTION_KEY, "Enter the collection.")?;
            let variable = required(VARIABLE_KEY, "Enter the name of each item.")?;
            Ok((
                format!("{} {}", key_code(&name, &collection), block_code(&variable)),
                true,
            ))
        }
        Shape::Partial => {
            let partial = required(PARTIAL_KEY, "Enter the partial.")?;
            let locals = value(LOCALS_KEY);
            let mut code = format!("json.partial! {}", ruby_string(&partial));
            if !locals.is_empty() {
                code.push_str(&format!(", {locals}"));
            }
            Ok((code, false))
        }
        Shape::Array => {
            let collection = required(COLLECTION_KEY, "Enter the collection.")?;
            let partial = value(PARTIAL_KEY);
            let attributes = attribute_symbols(&value(ATTRIBUTES_KEY));
            if !partial.is_empty() {
                let item = required(AS_KEY, "Enter the name each item has in the partial.")?;
                return Ok((
                    format!(
                        "json.array! {collection}, partial: {}, as: {}",
                        ruby_string(&partial),
                        symbol_code(item.trim_start_matches(':'))
                    ),
                    false,
                ));
            }
            if !attributes.is_empty() {
                return Ok((
                    format!("json.array! {collection}, {}", attributes.join(", ")),
                    false,
                ));
            }
            let variable = required(
                VARIABLE_KEY,
                "Enter a partial, attributes, or the name of each item for the calls that build it.",
            )?;
            Ok((
                format!("json.array! {collection} {}", block_code(&variable)),
                true,
            ))
        }
        Shape::Merge => {
            let hash = required(HASH_KEY, "Enter the hash.")?;
            Ok((format!("json.merge! {hash}"), false))
        }
    }
}

/// What a row shows of a call that isn't one of the shapes, and its tooltip.
fn method_description(method: &str, block: Option<&str>, arguments: &str) -> &'static str {
    match method {
        "extract!" => Shape::Attributes.description(),
        "partial!" => Shape::Partial.description(),
        "array!" => Shape::Array.description(),
        "merge!" => Shape::Merge.description(),
        "set!" => "Adds a key whose name is given as a string or symbol.",
        "child!" => "Adds an object, built by the calls inside it, to the array.",
        "key_format!" => "Changes how the keys are written, such as in camelCase.",
        "deep_format_keys!" => "Applies the key format to the keys of nested hashes too.",
        "ignore_nil!" => "Leaves out the keys whose value is nil.",
        "cache!" => "Caches the JSON the calls inside it build.",
        "cache_if!" => "Caches the JSON the calls inside it build, when a condition holds.",
        "cache_root!" => "Caches the whole JSON.",
        "nil!" | "null!" => "Makes the JSON null.",
        _ => match (block, arguments.is_empty()) {
            (Some(_), true) => Shape::Object.description(),
            (Some(_), false) => Shape::Objects.description(),
            _ => Shape::Key.description(),
        },
    }
}

// Edits

fn line_start_prefix(text: &str, at: usize) -> &'static str {
    if at > 0 && text.as_bytes().get(at - 1) != Some(&b'\n') {
        "\n"
    } else {
        ""
    }
}

/// The edit that adds `header`, with an empty block when `opens`, after the
/// statement at `after` (or at the end of the template), or inside the block
/// of the statement at `inside`.
fn addition_edit(
    text: &str,
    after: Option<usize>,
    inside: bool,
    header: &str,
    opens: bool,
) -> Option<(Range<usize>, String)> {
    let statements = parse_template(text);
    let (at, indent) = match after.and_then(|index| statements.get(index)) {
        Some(statement) if inside => (statement.block_end?, statement.indent() + INDENT),
        Some(statement) => (statement.lines.end, statement.indent()),
        None => (text.len(), 0),
    };
    let indent_text = " ".repeat(indent);
    let mut code = format!("{}{indent_text}{header}\n", line_start_prefix(text, at));
    if opens {
        code.push_str(&format!("{indent_text}end\n"));
    }
    Some((at..at, code))
}

/// The lines of `statement`, its block and the comment above it.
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

// Opening the editor

pub(crate) fn is_jbuilder_path(path: &str) -> bool {
    path.ends_with(".json.jbuilder")
}

pub(crate) struct JbuilderVisualEditor;

impl VisualEditorProvider for JbuilderVisualEditor {
    fn handles(&self, buffer: &Buffer, _cx: &App) -> bool {
        buffer
            .file()
            .is_some_and(|file| is_jbuilder_path(file.path().as_unix_str()))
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
        Box::new(cx.new(|cx| JbuilderEditor::new(workspace_handle, project, buffer, window, cx)))
    }

    fn code_point(&self, visual: &dyn ItemHandle, cx: &App) -> Option<Point> {
        visual
            .downcast::<JbuilderEditor>()?
            .read(cx)
            .selected_point(cx)
    }
}

/// The folder of a template under `app/views`, such as `customers` for
/// `app/views/admin/customers/show.json.jbuilder`, and its file name.
fn view_folder(path: &str) -> Option<(&str, &str)> {
    let (directory, file) = path.rsplit_once('/')?;
    let folder = directory.rsplit('/').next()?;
    Some((folder, file))
}

// The view

pub(crate) struct JbuilderEditor {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    statements: Vec<Statement>,
    selected: Option<usize>,
    hints: Hints,
    project_root: Option<PathBuf>,
    context_menu: Option<(Entity<ContextMenu>, gpui::Point<Pixels>, Subscription)>,
    _hints_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl JbuilderEditor {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        buffer: Entity<Buffer>,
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
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            statements: Vec::new(),
            selected: None,
            hints: Hints::default(),
            project_root: None,
            context_menu: None,
            _hints_task: Task::ready(()),
            _subscriptions: vec![subscription],
        };
        this.reparse(cx);
        this.load_hints(cx);
        this
    }

    /// Reads the columns of the template's resource, for the fields'
    /// placeholders, and the project's root, for its partials.
    fn load_hints(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self
            .buffer
            .read(cx)
            .file()
            .and_then(|file| file.as_local())
            .map(|file| file.abs_path(cx))
        else {
            return;
        };
        let path_text = path.to_string_lossy().to_string();
        let Some((folder, file)) = view_folder(&path_text) else {
            return;
        };
        let singular = singularize(folder);
        let mut hints = Hints {
            partial: format!("{folder}/{singular}"),
            singular,
            columns: Vec::new(),
            is_partial: file.starts_with('_'),
        };
        let table = folder.to_string();
        let fs = <dyn Fs>::global(cx);
        self._hints_task = cx.spawn(async move |this, cx| {
            let root = rails_root(&fs, &path).await;
            if let Some(root) = &root
                && let Ok(schema) = fs.load(&root.join("db/schema.rb")).await
                && let Some(table) = parse_schema(&schema)
                    .tables
                    .into_iter()
                    .find(|candidate| candidate.name == table)
            {
                if let Some((primary_key, _)) = table.implicit_primary_key() {
                    hints.columns.push(primary_key);
                }
                hints
                    .columns
                    .extend(table.columns.into_iter().map(|column| column.name));
            }
            this.update(cx, |this, cx| {
                this.hints = hints;
                this.project_root = root;
                cx.notify();
            })
            .log_err();
        });
    }

    fn reparse(&mut self, cx: &mut Context<Self>) {
        let text = self.buffer.read(cx).text();
        self.statements = parse_template(&text);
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
        let Some(last) = self.statements.len().checked_sub(1) else {
            return;
        };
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
    /// dialog built, unless the template changed while the dialog was open.
    fn edit_handler(
        &self,
        cx: &mut Context<Self>,
        edit: impl Fn(&str, &str) -> Option<(Range<usize>, String)> + 'static,
    ) -> InsertHandler {
        let version = self.buffer.read(cx).version();
        let this = cx.weak_entity();
        Rc::new(move |built, _, cx| {
            this.update(cx, |this, cx| {
                let buffer = this.buffer.read(cx);
                if buffer.version() != version {
                    this.show_error(
                        "The template changed while the dialog was open. Try again.",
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
        let project_root = self.project_root.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| match project_root {
                    Some(project_root) => options_dialog::open_without_preview_in_project(
                        workspace,
                        spec,
                        GUIDE.to_string(),
                        insert,
                        project_root,
                        window,
                        cx,
                    ),
                    None => options_dialog::open_without_preview(
                        workspace,
                        spec,
                        GUIDE.to_string(),
                        insert,
                        window,
                        cx,
                    ),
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
                "The call goes on over several lines. Change it in the code.",
                cx,
            );
            return;
        }
        let hints = self.hints.clone();
        let (title, description, fields, build): (_, _, _, options_dialog::BuildCommand) =
            match &statement.kind {
                StatementKind::Ruby(code) => (
                    "Edit Ruby".to_string(),
                    "Ruby around the template's calls, such as a condition.",
                    vec![
                        OptionField::text(CODE_KEY, "Code", "The line, as Ruby.", "")
                            .initial(code.clone()),
                    ],
                    Rc::new(|values| {
                        let code = values.text(CODE_KEY);
                        if code.is_empty() {
                            return Err("Enter the code.");
                        }
                        Ok(DialogCommand::Insert(code.to_string()))
                    }),
                ),
                StatementKind::Json { method, arguments } => {
                    let block = statement.block.clone();
                    match shape_of(method, arguments, block.as_deref()) {
                        Some((shape, values)) => {
                            let keys = values.iter().map(|(key, _)| *key).collect::<Vec<_>>();
                            let fields = values
                                .into_iter()
                                .map(|(key, value)| field(key, &hints).initial(value))
                                .collect();
                            (
                                format!("Edit {}", shape.label()),
                                shape.description(),
                                fields,
                                Rc::new(move |values| {
                                    let value = |key: &str| {
                                        if keys.contains(&key) {
                                            values.text(key).to_string()
                                        } else {
                                            String::new()
                                        }
                                    };
                                    let (code, _) = shape_code(shape, &value)?;
                                    Ok(DialogCommand::Insert(code))
                                }),
                            )
                        }
                        None => {
                            let method = method.clone();
                            (
                                format!("Edit json.{method}"),
                                method_description(&method, block.as_deref(), arguments),
                                vec![
                                    OptionField::text(
                                        ARGUMENTS_KEY,
                                        "Arguments",
                                        "What it's given, as Ruby.",
                                        "",
                                    )
                                    .initial(arguments.clone()),
                                ],
                                Rc::new(move |values| {
                                    let arguments = values.text(ARGUMENTS_KEY);
                                    let mut code = format!("json.{method}");
                                    if !arguments.is_empty() {
                                        code.push_str(&format!(" {arguments}"));
                                    }
                                    if let Some(variable) = &block {
                                        code.push_str(&format!(" {}", block_code(variable)));
                                    }
                                    Ok(DialogCommand::Insert(code))
                                }),
                            )
                        }
                    }
                }
            };
        let spec = OptionsSpec {
            id: "rails-jbuilder-edit",
            title: title.into(),
            description: description.into(),
            run_label: "Save",
            fields,
            build,
        };
        let insert = self.edit_handler(cx, move |text, code| {
            let statement = parse_template(text).into_iter().nth(index)?;
            // A block's `end` stays, so a call that opened one has to still.
            if statement.block.is_some() != opens_block(code) {
                return None;
            }
            (text.get(statement.code.clone())? != code)
                .then(|| (statement.code.clone(), code.to_string()))
        });
        self.open_dialog(spec, insert, window, cx);
    }

    /// Adds a call after the selected one, or inside its block when
    /// `inside`; at the end of the template when none is selected.
    fn add_statement(&mut self, inside: bool, window: &mut Window, cx: &mut Context<Self>) {
        let after = self.selected;
        if inside
            && !after
                .and_then(|index| self.statements.get(index))
                .is_some_and(|statement| statement.block_end.is_some())
        {
            return;
        }
        let hints = self.hints.clone();
        let mut fields = vec![OptionField::choice(
            SHAPE_KEY,
            "Add",
            "What it adds to the JSON.",
            Shape::ALL
                .iter()
                .map(|shape| shape.label().to_string())
                .collect(),
        )];
        let mut keys: Vec<&'static str> = Vec::new();
        for shape in Shape::ALL {
            for key in shape.keys() {
                if keys.contains(key) {
                    continue;
                }
                keys.push(key);
                fields.push(field(key, &hints).shown_if(SHAPE_KEY, move |label| {
                    Shape::from_label(label).is_some_and(|shape| shape.keys().contains(key))
                }));
            }
        }
        let spec = OptionsSpec {
            id: "rails-jbuilder-add",
            title: if inside {
                "Add Inside".into()
            } else {
                "Add to the JSON".into()
            },
            description: "Adds a call to the template, after the selected one.".into(),
            run_label: "Add",
            fields,
            build: Rc::new(|values| {
                let shape =
                    Shape::from_label(values.choice(SHAPE_KEY)).ok_or("Pick what to add.")?;
                let value = |key: &str| values.text(key).to_string();
                let (code, opens) = shape_code(shape, &value)?;
                Ok(DialogCommand::Insert(format!("{}{code}", u8::from(opens))))
            }),
        };
        let insert = self.edit_handler(cx, move |text, built| {
            let (opens, header) = built.split_at_checked(1)?;
            addition_edit(text, after, inside, header, opens == "1")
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

    fn selected_has_block(&self) -> bool {
        self.selected
            .and_then(|index| self.statements.get(index))
            .is_some_and(|statement| statement.block_end.is_some())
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
        let has_block = self.selected_has_block();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            menu.context(focus_handle)
                .action("Edit…", EditStatement.boxed_clone())
                .when(has_block, |menu| {
                    menu.action("Add Inside…", AddInside.boxed_clone())
                })
                .separator()
                .action("Show in Code", ShowStatementInCode.boxed_clone())
                .separator()
                .action("Delete", DeleteStatement.boxed_clone())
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

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .justify_end()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .when(self.selected_has_block(), |toolbar| {
                toolbar.child(
                    Button::new("jbuilder-add-inside", "Add Inside")
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                        .tooltip(Tooltip::text(
                            "Adds a call inside the selected block, after its last one.",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.add_statement(true, window, cx)
                        })),
                )
            })
            .child(
                Button::new("jbuilder-add", "Add")
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                    .tooltip(Tooltip::text(
                        "Adds attributes, a key, an object, an array or a partial, after the selected call.",
                    ))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.add_statement(false, window, cx)),
                    ),
            )
    }

    fn columns(depth: usize, name: AnyElement, arguments: AnyElement) -> Div {
        h_flex()
            .w_full()
            .child(
                div()
                    .w(NAME_COLUMN_WIDTH)
                    .flex_none()
                    .min_w_0()
                    .overflow_x_hidden()
                    .px_2()
                    .pl(px(8.) + DEPTH_INDENT * depth as f32)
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
        Self::columns(0, heading("Key"), heading("Value"))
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
        let (name, name_color, value, description) = match &statement.kind {
            StatementKind::Json { method, arguments } => {
                let mut value = arguments.clone();
                if statement.multiline {
                    value.push_str(" …");
                }
                (
                    method.clone(),
                    if method.ends_with('!') {
                        Color::Muted
                    } else {
                        Color::Accent
                    },
                    value,
                    Some(method_description(
                        method,
                        statement.block.as_deref(),
                        arguments,
                    )),
                )
            }
            StatementKind::Ruby(code) => (code.clone(), Color::Muted, String::new(), None),
        };
        let block = statement
            .block
            .as_deref()
            .filter(|_| statement.method().is_some())
            .map(|variable| {
                if variable.is_empty() {
                    "{ }".to_string()
                } else {
                    format!("each {variable}")
                }
            });
        Self::columns(
            statement.depth,
            Label::new(name)
                .size(LabelSize::Small)
                .color(name_color)
                .buffer_font(cx)
                .truncate()
                .into_any_element(),
            h_flex()
                .gap_2()
                .child(
                    Label::new(value)
                        .size(LabelSize::Small)
                        .buffer_font(cx)
                        .truncate(),
                )
                .when_some(block, |row, block| {
                    row.child(
                        Label::new(block)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .buffer_font(cx),
                    )
                })
                .into_any_element(),
        )
        .id(("jbuilder-statement", index))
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

impl EventEmitter<ItemEvent> for JbuilderEditor {}

impl Focusable for JbuilderEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for JbuilderEditor {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.buffer
            .read(cx)
            .file()
            .and_then(|file| file.path().file_name().map(|name| name.to_string()))
            .unwrap_or_else(|| "Jbuilder".to_string())
            .into()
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

impl Render for JbuilderEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let statements = self.statements.clone();
        let rows = statements
            .iter()
            .enumerate()
            .map(|(index, statement)| self.render_statement(index, statement, cx))
            .collect::<Vec<_>>();
        v_flex()
            .size_full()
            // The pane puts its toolbar above the item, so the item has to
            // shrink to fit under it rather than keep its content's height.
            .min_h_0()
            .key_context("RailsJbuilderEditor")
            .track_focus(&self.focus_handle)
            .bg(colors.editor_background)
            .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| this.select_offset(1, cx)))
            .on_action(
                cx.listener(|this, _: &menu::SelectPrevious, _, cx| this.select_offset(-1, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::Confirm, window, cx| this.edit_selected(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &EditStatement, window, cx| this.edit_selected(window, cx)),
            )
            .on_action(cx.listener(|this, _: &AddInside, window, cx| {
                this.add_statement(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteStatement, _, cx| this.delete_selected(cx)))
            .on_action(cx.listener(|this, _: &editor::actions::Undo, _, cx| {
                this.buffer.update(cx, |buffer, cx| buffer.undo(cx));
            }))
            .on_action(cx.listener(|this, _: &editor::actions::Redo, _, cx| {
                this.buffer.update(cx, |buffer, cx| buffer.redo(cx));
            }))
            .on_action(cx.listener(|this, _: &ShowStatementInCode, window, cx| {
                this.show_in_code(window, cx)
            }))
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
                            .id("jbuilder-statements")
                            .size_full()
                            .pb_2()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .children(rows)
                            .when(statements.is_empty(), |list| {
                                list.child(
                                    div().p_2().child(
                                        Label::new(
                                            "The template builds no JSON yet. Use Add to add attributes, a key or a partial.",
                                        )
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

    const SCAFFOLD_PARTIAL: &str = "json.extract! customer, :id, :name, :email, :created_at, :updated_at\njson.url customer_url(customer, format: :json)\n";

    const NESTED: &str = r#"json.array! @posts do |post|
  # The post's own keys.
  json.(post, :id, :title)
  json.author do
    json.name post.author.name
  end
  if post.published?
    json.comments post.comments do |comment|
      json.partial! "comments/comment", comment: comment
    end
  else
    json.comments []
  end
  json.merge! post.extra
end
"#;

    fn summary(text: &str) -> Vec<(usize, String, String, Option<String>)> {
        parse_template(text)
            .into_iter()
            .map(|statement| {
                let (name, arguments) = match statement.kind {
                    StatementKind::Json { method, arguments } => (method, arguments),
                    StatementKind::Ruby(code) => (code, String::new()),
                };
                (statement.depth, name, arguments, statement.block)
            })
            .collect()
    }

    fn applied(text: &str, (range, new_text): (Range<usize>, String)) -> String {
        let mut text = text.to_string();
        text.replace_range(range, &new_text);
        text
    }

    #[test]
    fn test_parse_template() {
        assert_eq!(
            summary(SCAFFOLD_PARTIAL),
            [
                (
                    0,
                    "extract!".to_string(),
                    "customer, :id, :name, :email, :created_at, :updated_at".to_string(),
                    None
                ),
                (
                    0,
                    "url".to_string(),
                    "customer_url(customer, format: :json)".to_string(),
                    None
                ),
            ]
        );
        let nested = summary(NESTED);
        let rows = nested
            .iter()
            .map(|(depth, name, _, block)| (*depth, name.as_str(), block.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                (0, "array!", Some("post")),
                (1, "extract!", None),
                (1, "author", Some("")),
                (2, "name", None),
                (1, "if post.published?", Some("")),
                (2, "comments", Some("comment")),
                (3, "partial!", None),
                (1, "else", None),
                (2, "comments", None),
                (1, "merge!", None),
            ]
        );
        let statements = parse_template(NESTED);
        // A block's lines run through its `end`, and its comment is its own.
        assert_eq!(&NESTED[statements[0].lines.clone()], NESTED);
        assert!(NESTED[statements[1].comment_start..].starts_with("  # The post's"));
        assert_eq!(
            &NESTED[statements[2].lines.clone()],
            "  json.author do\n    json.name post.author.name\n  end\n"
        );
    }

    #[test]
    fn test_shapes() {
        let (shape, values) = shape_of("extract!", "customer, :id, :name, :email", None).unwrap();
        assert_eq!(shape, Shape::Attributes);
        assert_eq!(
            values,
            [
                (OBJECT_KEY, "customer".to_string()),
                (ATTRIBUTES_KEY, "id name email".to_string())
            ]
        );
        let (shape, values) = shape_of(
            "array!",
            r#"@customers, partial: "customers/customer", as: :customer"#,
            None,
        )
        .unwrap();
        assert_eq!(shape, Shape::Array);
        assert_eq!(
            values,
            [
                (COLLECTION_KEY, "@customers".to_string()),
                (PARTIAL_KEY, "customers/customer".to_string()),
                (AS_KEY, "customer".to_string())
            ]
        );
        assert_eq!(
            shape_of("comments", "post.comments", Some("comment")).map(|(shape, _)| shape),
            Some(Shape::Objects)
        );
        assert_eq!(shape_of("key_format!", "camelize: :lower", None), None);

        let value = |key: &str| match key {
            COLLECTION_KEY => "@customers".to_string(),
            PARTIAL_KEY => "customers/customer".to_string(),
            AS_KEY => ":customer".to_string(),
            _ => String::new(),
        };
        assert_eq!(
            shape_code(Shape::Array, &value),
            Ok((
                r#"json.array! @customers, partial: "customers/customer", as: :customer"#
                    .to_string(),
                false
            ))
        );
        let value = |key: &str| match key {
            NAME_KEY => "first-name".to_string(),
            VALUE_KEY => "user.first_name".to_string(),
            _ => String::new(),
        };
        assert_eq!(
            shape_code(Shape::Key, &value),
            Ok((
                r#"json.set! "first-name", user.first_name"#.to_string(),
                false
            ))
        );
        let value = |key: &str| match key {
            OBJECT_KEY => "customer".to_string(),
            ATTRIBUTES_KEY => "id, :name email".to_string(),
            _ => String::new(),
        };
        assert_eq!(
            shape_code(Shape::Attributes, &value),
            Ok((
                "json.extract! customer, :id, :name, :email".to_string(),
                false
            ))
        );
    }

    #[test]
    fn test_edits() {
        // After a block, a call goes after its `end`, at its indentation.
        let text = applied(
            NESTED,
            addition_edit(NESTED, Some(2), false, "json.id post.id", false).unwrap(),
        );
        assert!(text.contains("    json.name post.author.name\n  end\n  json.id post.id\n  if"));
        // Inside a block, a new block goes before its `end`, one level in.
        let text = applied(
            NESTED,
            addition_edit(NESTED, Some(2), true, "json.links do", true).unwrap(),
        );
        assert!(
            text.contains("    json.name post.author.name\n    json.links do\n    end\n  end\n")
        );
        // With nothing selected, at the end of the template.
        let text = applied(
            "json.id 1",
            addition_edit("json.id 1", None, false, "json.name 2", false).unwrap(),
        );
        assert_eq!(text, "json.id 1\njson.name 2\n");

        let statements = parse_template(NESTED);
        let range = deletion_range(NESTED, &statements[1]);
        assert_eq!(
            &NESTED[range],
            "  # The post's own keys.\n  json.(post, :id, :title)\n"
        );
    }

    #[test]
    fn test_paths() {
        assert!(is_jbuilder_path("app/views/customers/index.json.jbuilder"));
        assert!(!is_jbuilder_path("app/views/customers/index.html.erb"));
        assert_eq!(
            view_folder("/app/app/views/admin/customers/_customer.json.jbuilder"),
            Some(("customers", "_customer.json.jbuilder"))
        );
    }
}
