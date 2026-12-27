//! A visual editor of a locale file in `config/locales`, such as `en.yml`:
//! its translations, a row per key, edited in place. For one of Rails' own
//! keys, such as `errors.messages.blank`, or a model or attribute name, the
//! text Rails shows without a translation is the placeholder. Translations
//! are changed, added and removed touching only their own lines.

use std::{ops::Range, rc::Rc};

use anyhow::Result;
use gpui::{
    Action as _, Anchor, App, ClickEvent, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, Font, FontWeight, KeyContext, MouseButton, MouseDownEvent, Pixels, Render,
    ScrollHandle, Subscription, Task, WeakEntity, Window, actions, anchored, deferred, px,
};
use language::{Buffer, BufferEvent, HighlightedText, Point};
use project::Project;
use ui::{ContextMenu, Tooltip, WithScrollbar as _, prelude::*};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use visual_editor::VisualEditorProvider;
use workspace::{
    ItemHandle, ToolbarItemLocation, Workspace,
    item::{Item, ItemEvent, SaveOptions},
};

use crate::database_editor::{YamlEntry, display_value, parse_yaml, yaml_scalar};
use crate::options_dialog::{self, DialogCommand, InsertHandler, OptionField, OptionsSpec};

actions!(
    locale_editor,
    [
        /// Starts editing the selected translation in its row.
        EditTranslation,
        /// Deletes the selected translation from the file.
        DeleteTranslation,
        /// Shows the code, with the cursor on the selected translation.
        ShowTranslationInCode,
    ]
);

const I18N_GUIDE: &str = "https://guides.rubyonrails.org/i18n.html";
const KEY_COLUMN_WIDTH: Pixels = px(360.);
/// Rails' own keys, with their English text, as Rails' `en` locale files
/// have them.
const RAILS_KEYS: &[(&str, &str)] = &[
    (
        "activerecord.errors.messages.record_invalid",
        "Validation failed: %{errors}",
    ),
    (
        "activerecord.errors.messages.restrict_dependent_destroy.has_many",
        "Cannot delete record because dependent %{record} exist",
    ),
    (
        "activerecord.errors.messages.restrict_dependent_destroy.has_one",
        "Cannot delete record because a dependent %{record} exists",
    ),
    ("date.formats.default", "%Y-%m-%d"),
    ("date.formats.long", "%B %d, %Y"),
    ("date.formats.short", "%b %d"),
    (
        "datetime.distance_in_words.about_x_hours.one",
        "about 1 hour",
    ),
    (
        "datetime.distance_in_words.about_x_hours.other",
        "about %{count} hours",
    ),
    (
        "datetime.distance_in_words.about_x_months.one",
        "about 1 month",
    ),
    (
        "datetime.distance_in_words.about_x_months.other",
        "about %{count} months",
    ),
    (
        "datetime.distance_in_words.about_x_years.one",
        "about 1 year",
    ),
    (
        "datetime.distance_in_words.about_x_years.other",
        "about %{count} years",
    ),
    (
        "datetime.distance_in_words.almost_x_years.one",
        "almost 1 year",
    ),
    (
        "datetime.distance_in_words.almost_x_years.other",
        "almost %{count} years",
    ),
    ("datetime.distance_in_words.half_a_minute", "half a minute"),
    (
        "datetime.distance_in_words.less_than_x_minutes.one",
        "less than a minute",
    ),
    (
        "datetime.distance_in_words.less_than_x_minutes.other",
        "less than %{count} minutes",
    ),
    (
        "datetime.distance_in_words.less_than_x_seconds.one",
        "less than 1 second",
    ),
    (
        "datetime.distance_in_words.less_than_x_seconds.other",
        "less than %{count} seconds",
    ),
    ("datetime.distance_in_words.over_x_years.one", "over 1 year"),
    (
        "datetime.distance_in_words.over_x_years.other",
        "over %{count} years",
    ),
    ("datetime.distance_in_words.x_days.one", "1 day"),
    ("datetime.distance_in_words.x_days.other", "%{count} days"),
    ("datetime.distance_in_words.x_minutes.one", "1 minute"),
    (
        "datetime.distance_in_words.x_minutes.other",
        "%{count} minutes",
    ),
    ("datetime.distance_in_words.x_months.one", "1 month"),
    (
        "datetime.distance_in_words.x_months.other",
        "%{count} months",
    ),
    ("datetime.distance_in_words.x_seconds.one", "1 second"),
    (
        "datetime.distance_in_words.x_seconds.other",
        "%{count} seconds",
    ),
    ("datetime.distance_in_words.x_years.one", "1 year"),
    ("datetime.distance_in_words.x_years.other", "%{count} years"),
    ("datetime.prompts.day", "Day"),
    ("datetime.prompts.hour", "Hour"),
    ("datetime.prompts.minute", "Minute"),
    ("datetime.prompts.month", "Month"),
    ("datetime.prompts.second", "Seconds"),
    ("datetime.prompts.year", "Year"),
    ("errors.format", "%{attribute} %{message}"),
    ("errors.messages.accepted", "must be accepted"),
    ("errors.messages.blank", "can't be blank"),
    ("errors.messages.confirmation", "doesn't match %{attribute}"),
    ("errors.messages.empty", "can't be empty"),
    ("errors.messages.equal_to", "must be equal to %{count}"),
    ("errors.messages.even", "must be even"),
    ("errors.messages.exclusion", "is reserved"),
    (
        "errors.messages.greater_than",
        "must be greater than %{count}",
    ),
    (
        "errors.messages.greater_than_or_equal_to",
        "must be greater than or equal to %{count}",
    ),
    ("errors.messages.in", "must be in %{count}"),
    ("errors.messages.inclusion", "is not included in the list"),
    ("errors.messages.invalid", "is invalid"),
    ("errors.messages.less_than", "must be less than %{count}"),
    (
        "errors.messages.less_than_or_equal_to",
        "must be less than or equal to %{count}",
    ),
    (
        "errors.messages.model_invalid",
        "Validation failed: %{errors}",
    ),
    ("errors.messages.not_a_number", "is not a number"),
    ("errors.messages.not_an_integer", "must be an integer"),
    ("errors.messages.odd", "must be odd"),
    ("errors.messages.other_than", "must be other than %{count}"),
    ("errors.messages.present", "must be blank"),
    ("errors.messages.required", "must exist"),
    ("errors.messages.taken", "has already been taken"),
    (
        "errors.messages.too_long.one",
        "is too long (maximum is 1 character)",
    ),
    (
        "errors.messages.too_long.other",
        "is too long (maximum is %{count} characters)",
    ),
    (
        "errors.messages.too_short.one",
        "is too short (minimum is 1 character)",
    ),
    (
        "errors.messages.too_short.other",
        "is too short (minimum is %{count} characters)",
    ),
    (
        "errors.messages.wrong_length.one",
        "is the wrong length (should be 1 character)",
    ),
    (
        "errors.messages.wrong_length.other",
        "is the wrong length (should be %{count} characters)",
    ),
    ("helpers.select.prompt", "Please select"),
    ("helpers.submit.create", "Create %{model}"),
    ("helpers.submit.submit", "Save %{model}"),
    ("helpers.submit.update", "Update %{model}"),
    ("number.currency.format.delimiter", ","),
    ("number.currency.format.format", "%u%n"),
    ("number.currency.format.negative_format", "-%u%n"),
    ("number.currency.format.precision", "2"),
    ("number.currency.format.separator", "."),
    ("number.currency.format.unit", "$"),
    ("number.format.delimiter", ","),
    ("number.format.precision", "3"),
    ("number.format.separator", "."),
    ("number.percentage.format.format", "%n%"),
    ("support.array.last_word_connector", ", and "),
    ("support.array.two_words_connector", " and "),
    ("support.array.words_connector", ", "),
    ("time.am", "am"),
    ("time.formats.default", "%a, %d %b %Y %H:%M:%S %z"),
    ("time.formats.long", "%B %d, %Y %H:%M"),
    ("time.formats.short", "%d %b %H:%M"),
    ("time.pm", "pm"),
];

/// What Rails says for `key` when no locale file has it: the English text
/// of one of its own keys, or the name it makes of a model or attribute,
/// such as "First name" for `activerecord.attributes.user.first_name`.
fn rails_default(key: &str) -> Option<String> {
    if let Some((_, english)) = RAILS_KEYS.iter().find(|(rails_key, _)| *rails_key == key) {
        return Some(english.to_string());
    }
    // Active Record looks for a validation message under `activerecord.`
    // first, and says the same as the `errors.messages` key without it.
    if let Some(message) = key.strip_prefix("activerecord.errors.messages.") {
        let fallback = format!("errors.messages.{message}");
        if let Some((_, english)) = RAILS_KEYS
            .iter()
            .find(|(rails_key, _)| *rails_key == fallback)
        {
            return Some(english.to_string());
        }
    }
    if let Some(model) = key.strip_prefix("activerecord.models.") {
        return Some(humanize(model.rsplit('/').next().unwrap_or(model)));
    }
    let attribute = key.strip_prefix("activerecord.attributes.")?;
    let (_, name) = attribute.rsplit_once('.')?;
    Some(humanize(name))
}

/// `name` as Rails' `humanize` writes it: `first_name` as "First name", and
/// `author_id` as "Author".
pub(crate) fn humanize(name: &str) -> String {
    let name = name.strip_suffix("_id").unwrap_or(name);
    let words = name.replace('_', " ");
    let mut characters = words.trim().chars();
    characters
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + characters.as_str())
        .unwrap_or_default()
}

/// Words YAML reads as something other than text, which are quoted.
const YAML_WORDS: &[&str] = &[
    "true", "false", "yes", "no", "on", "off", "y", "n", "null", "~",
];

// The file

/// A translation in a locale file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Translation {
    pub(crate) locale: String,
    /// Its key below the locale, such as `errors.messages.blank`.
    pub(crate) key: String,
    /// Its text, without the quotes around it.
    pub(crate) value: String,
    /// Where its key starts in the file.
    start: usize,
    /// Whether its value goes on over lines of its own, such as a list,
    /// which is changed in the code.
    pub(crate) multiline: bool,
}

/// The translations of a locale file's `entries`, under the locales at the
/// top of it.
pub(crate) fn translations(entries: &[YamlEntry]) -> Vec<Translation> {
    fn walk(entry: &YamlEntry, locale: &str, prefix: &str, translations: &mut Vec<Translation>) {
        for child in &entry.children {
            let key = if prefix.is_empty() {
                child.key.clone()
            } else {
                format!("{prefix}.{}", child.key)
            };
            if child.value.is_empty() && !child.children.is_empty() {
                walk(child, locale, &key, translations);
            } else {
                translations.push(Translation {
                    locale: locale.to_string(),
                    key,
                    value: display_value(&child.value),
                    start: child
                        .value_range
                        .start
                        .min(child.lines.start + child.indent),
                    multiline: child.multiline,
                });
            }
        }
    }
    let mut found = Vec::new();
    for root in entries {
        walk(root, &root.key, "", &mut found);
    }
    found
}

/// The entries from the locale `locale` down to `key`, as far as the file
/// has them, with the segments of `key` past them.
fn entries_to<'a>(
    entries: &'a [YamlEntry],
    locale: &str,
    key: &'a str,
) -> Option<(Vec<&'a YamlEntry>, Vec<&'a str>)> {
    let root = entries.iter().find(|entry| entry.key == locale)?;
    let mut chain = vec![root];
    let mut segments = key.split('.').collect::<Vec<_>>();
    segments.reverse();
    while let Some(segment) = segments.last() {
        let Some(current) = chain.last() else {
            break;
        };
        let Some(child) = current.children.iter().find(|child| child.key == *segment) else {
            break;
        };
        chain.push(child);
        segments.pop();
    }
    segments.reverse();
    Some((chain, segments))
}

/// `value` as a YAML translation: quoted when YAML would read it as
/// something other than text, such as `yes` or `3`, in the quotes of the
/// value it `replaces`, if any.
fn translation_scalar(value: &str, replaces: Option<&str>) -> String {
    let trimmed = value.trim();
    let reads_as_other =
        YAML_WORDS.contains(&trimmed.to_lowercase().as_str()) || trimmed.parse::<f64>().is_ok();
    let replaces_quoted = replaces.filter(|replaced| {
        replaced.len() > 1 && (replaced.starts_with('"') || replaced.starts_with('\''))
    });
    if reads_as_other {
        yaml_scalar(trimmed, Some(replaces_quoted.unwrap_or("\"\"")))
    } else {
        yaml_scalar(trimmed, replaces_quoted)
    }
}

/// `segment` as a YAML key, quoted unless it's a plain word.
fn yaml_key(segment: &str) -> String {
    let plain = segment
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && segment
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        && !YAML_WORDS.contains(&segment.to_lowercase().as_str());
    if plain {
        segment.to_string()
    } else {
        format!("\"{}\"", segment.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Whether `key` names a translation: words joined by dots.
fn is_translation_key(key: &str) -> bool {
    !key.is_empty()
        && key.split('.').all(|segment| {
            !segment.is_empty()
                && segment.chars().all(|character| {
                    character.is_alphanumeric() || matches!(character, '_' | '-' | '/')
                })
        })
}

/// The edit that sets the translation of `key` in `locale` to `value` in a
/// file of `text` with `entries`, adding the keys it's nested under as
/// needed.
fn set_translation_edit(
    text: &str,
    entries: &[YamlEntry],
    locale: &str,
    key: &str,
    value: &str,
) -> Result<(Range<usize>, String), String> {
    let Some((chain, missing)) = entries_to(entries, locale, key) else {
        // A file without the locale gets it at its end.
        let mut code = String::new();
        if !text.is_empty() && !text.ends_with('\n') {
            code.push('\n');
        }
        code.push_str(&format!("{}:\n", yaml_key(locale)));
        code.push_str(&nested_keys(
            &key.split('.').collect::<Vec<_>>(),
            2,
            2,
            value,
        ));
        return Ok((text.len()..text.len(), code));
    };
    let Some(last) = chain.last() else {
        return Err("The locale isn't in the file.".to_string());
    };
    if missing.is_empty() {
        if last.multiline {
            return Err(format!(
                "{key} goes on over several lines. Switch to Code to change it."
            ));
        }
        if !last.children.is_empty() {
            return Err(format!(
                "{key} holds other keys, so it can't be a translation."
            ));
        }
        let scalar = translation_scalar(value, Some(&last.value));
        return Ok(if last.value.is_empty() {
            (last.value_range.clone(), format!(" {scalar}"))
        } else {
            (last.value_range.clone(), scalar)
        });
    }
    // Only the locale itself or a key that holds others can take more keys.
    if chain.len() > 1 && !last.value.is_empty() {
        return Err(format!(
            "{} is a translation, so it can't hold other keys.",
            last.key
        ));
    }
    let indent = last
        .children
        .first()
        .map_or(last.indent + 2, |child| child.indent);
    let step = indent.saturating_sub(last.indent).max(2);
    let mut code = String::new();
    let position = last.lines.end;
    if !text.get(..position).unwrap_or_default().ends_with('\n') {
        code.push('\n');
    }
    code.push_str(&nested_keys(&missing, indent, step, value));
    Ok((position..position, code))
}

/// The lines of `segments` nested one in another, from `indent`, the last
/// one with `value`.
fn nested_keys(segments: &[&str], indent: usize, step: usize, value: &str) -> String {
    let mut code = String::new();
    for (depth, segment) in segments.iter().enumerate() {
        let spaces = " ".repeat(indent + depth * step);
        if depth + 1 == segments.len() {
            code.push_str(&format!(
                "{spaces}{}: {}\n",
                yaml_key(segment),
                translation_scalar(value, None)
            ));
        } else {
            code.push_str(&format!("{spaces}{}:\n", yaml_key(segment)));
        }
    }
    code
}

/// The lines that removing `key` from `locale` takes out: the translation
/// and the comment above it, and the keys it's nested under that hold
/// nothing else.
fn removal_range(entries: &[YamlEntry], locale: &str, key: &str) -> Option<Range<usize>> {
    let (chain, missing) = entries_to(entries, locale, key)?;
    let mut target = *chain.last()?;
    if !missing.is_empty() || chain.len() < 2 || !target.children.is_empty() {
        return None;
    }
    for ancestor in chain.iter().skip(1).rev().skip(1) {
        if ancestor.children.len() == 1 {
            target = ancestor;
        } else {
            break;
        }
    }
    Some(target.comment_start..target.lines.end)
}

// Opening the editor

pub(crate) struct LocaleVisualEditor;

impl VisualEditorProvider for LocaleVisualEditor {
    fn handles(&self, buffer: &Buffer, _cx: &App) -> bool {
        buffer
            .file()
            .is_some_and(|file| locales_folder(file.path().as_unix_str()).is_some())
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
        Box::new(cx.new(|cx| LocaleEditor::new(workspace_handle, project, buffer, window, cx)))
    }

    fn code_point(&self, visual: &dyn ItemHandle, cx: &App) -> Option<Point> {
        visual
            .downcast::<LocaleEditor>()?
            .read(cx)
            .selected_point(cx)
    }
}

/// The `config/locales` folder a YAML file at `path` is in, if it is in one.
pub(crate) fn locales_folder(path: &str) -> Option<&str> {
    if !(path.ends_with(".yml") || path.ends_with(".yaml")) {
        return None;
    }
    let folder_end = if path.starts_with("config/locales/") {
        "config/locales".len()
    } else {
        path.find("/config/locales/")? + "/config/locales".len()
    };
    path.get(..folder_end)
}

// The view

pub(crate) struct LocaleEditor {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    /// The file's keys, or `None` when it holds YAML the editor doesn't
    /// follow.
    entries: Option<Vec<YamlEntry>>,
    /// The locales at the top of the file, in its order.
    locales: Vec<String>,
    rows: Vec<Translation>,
    /// The selected row, by locale and key.
    selected: Option<(String, String)>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    search: Entity<InputField>,
    editing: Option<InlineEdit>,
    context_menu: Option<(Entity<ContextMenu>, gpui::Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

/// A translation being typed in its own row.
struct InlineEdit {
    locale: String,
    key: String,
    input: Entity<InputField>,
    _blur_subscription: Subscription,
}

impl LocaleEditor {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let buffer_subscription =
            cx.subscribe(&buffer, |this, _, event: &BufferEvent, cx| match event {
                BufferEvent::Edited { .. } | BufferEvent::Reloaded => this.reparse(cx),
                BufferEvent::DirtyChanged | BufferEvent::Saved | BufferEvent::FileHandleChanged => {
                    cx.emit(ItemEvent::UpdateTab);
                }
                _ => {}
            });
        let search = cx.new(|cx| InputField::new(window, cx, "Search keys and translations…"));
        let search_subscription = {
            let this = cx.weak_entity();
            let editor = search.read(cx).editor().clone();
            editor.subscribe(
                Box::new(move |event, _, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        this.update(cx, |_, cx| cx.notify()).log_err();
                    }
                }),
                window,
                cx,
            )
        };
        let mut this = Self {
            workspace,
            project,
            buffer,
            entries: None,
            locales: Vec::new(),
            rows: Vec::new(),
            selected: None,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            search,
            editing: None,
            context_menu: None,
            _subscriptions: vec![buffer_subscription, search_subscription],
        };
        this.reparse(cx);
        this
    }

    fn reparse(&mut self, cx: &mut Context<Self>) {
        self.entries = parse_yaml(&self.buffer.read(cx).text());
        let entries = self.entries.as_deref().unwrap_or_default();
        self.locales = entries.iter().map(|root| root.key.clone()).collect();
        let mut rows = translations(entries);
        let locales = &self.locales;
        rows.sort_by_cached_key(|row| {
            (
                locales.iter().position(|locale| *locale == row.locale),
                row.key.clone(),
            )
        });
        self.rows = rows;
        cx.notify();
    }

    /// The rows the search shows, by index.
    fn shown_rows(&self, cx: &App) -> Vec<usize> {
        let query = self.search.read(cx).text(cx).to_lowercase();
        let query = query.trim();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                query.is_empty()
                    || row.key.to_lowercase().contains(query)
                    || row.value.to_lowercase().contains(query)
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn selected_row(&self) -> Option<&Translation> {
        let (locale, key) = self.selected.as_ref()?;
        self.rows
            .iter()
            .find(|row| row.locale == *locale && row.key == *key)
    }

    fn select(&mut self, row: Option<&Translation>, cx: &mut Context<Self>) {
        self.selected = row.map(|row| (row.locale.clone(), row.key.clone()));
        cx.notify();
    }

    fn select_offset(&mut self, offset: isize, cx: &mut Context<Self>) {
        let shown = self.shown_rows(cx);
        if shown.is_empty() {
            return;
        }
        let current = self.selected.as_ref().and_then(|(locale, key)| {
            shown.iter().position(|index| {
                self.rows
                    .get(*index)
                    .is_some_and(|row| row.locale == *locale && row.key == *key)
            })
        });
        let next = match current {
            Some(current) => current
                .saturating_add_signed(offset)
                .min(shown.len().saturating_sub(1)),
            None if offset < 0 => shown.len() - 1,
            None => 0,
        };
        let row = shown
            .get(next)
            .and_then(|index| self.rows.get(*index))
            .cloned();
        self.select(row.as_ref(), cx);
    }

    fn show_error(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.workspace
            .update(cx, |workspace, cx| workspace.show_error(message, cx))
            .log_err();
    }

    fn file_name(&self, cx: &App) -> String {
        self.buffer
            .read(cx)
            .file()
            .and_then(|file| file.path().file_name().map(|name| name.to_string()))
            .unwrap_or_else(|| "The file".to_string())
    }

    fn unreadable_message(&self, cx: &App) -> String {
        format!(
            "{} holds YAML the visual editor can't show. Switch to Code to change it.",
            self.file_name(cx)
        )
    }

    /// Sets the translation of `key` in `locale` to `value`, or removes it
    /// for an empty `value`, in the file as it is now.
    fn set_translation(&mut self, locale: &str, key: &str, value: &str, cx: &mut Context<Self>) {
        let Some(entries) = self.entries.as_deref() else {
            self.show_error(self.unreadable_message(cx), cx);
            return;
        };
        let edit = if value.trim().is_empty() {
            match removal_range(entries, locale, key) {
                Some(range) => (range, String::new()),
                None => return,
            }
        } else {
            let text = self.buffer.read(cx).text();
            match set_translation_edit(&text, entries, locale, key, value) {
                Ok(edit) => edit,
                Err(error) => {
                    self.show_error(error, cx);
                    return;
                }
            }
        };
        self.buffer
            .update(cx, |buffer, cx| buffer.edit([edit], None, cx));
    }

    fn open_dialog(
        &self,
        spec: OptionsSpec,
        insert: InsertHandler,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    options_dialog::open_without_preview(
                        workspace,
                        spec,
                        I18N_GUIDE.to_string(),
                        insert,
                        window,
                        cx,
                    )
                })
                .log_err();
        });
    }

    /// Turns the selected row's translation into a field to type in.
    fn edit_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if row.multiline {
            self.show_error(
                format!(
                    "{} goes on over several lines. Switch to Code to change it.",
                    row.key
                ),
                cx,
            );
            return;
        }
        let placeholder = rails_default(&row.key).unwrap_or_default();
        let input = cx.new(|cx| InputField::new(window, cx, &placeholder));
        let editor = input.read(cx).editor().clone();
        editor.set_text(&row.value, window, cx);
        editor.select_all(window, cx);
        let blur_subscription = {
            let this = cx.weak_entity();
            editor.subscribe(
                Box::new(move |event, window, cx| {
                    if event == ErasedEditorEvent::Blurred {
                        this.update(cx, |this, cx| this.finish_editing(true, window, cx))
                            .log_err();
                    }
                }),
                window,
                cx,
            )
        };
        window.focus(&editor.focus_handle(cx), cx);
        self.editing = Some(InlineEdit {
            locale: row.locale,
            key: row.key,
            input,
            _blur_subscription: blur_subscription,
        });
        cx.notify();
    }

    /// Ends the inline edit, writing what was typed when `save`. An emptied
    /// translation is left as it was: Delete takes a translation out.
    fn finish_editing(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        let value = editing.input.read(cx).text(cx);
        if editing.input.focus_handle(cx).contains_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
        }
        let unchanged = self
            .rows
            .iter()
            .find(|row| row.locale == editing.locale && row.key == editing.key)
            .is_some_and(|row| row.value == value);
        if save && !unchanged && !value.trim().is_empty() {
            self.set_translation(&editing.locale, &editing.key, &value, cx);
        }
        cx.notify();
    }

    /// Escape: ends the inline edit without saving, or clears the search and
    /// goes back to the list.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.finish_editing(false, window, cx);
        } else if self.search.focus_handle(cx).contains_focused(window, cx) {
            self.search
                .update(cx, |search, cx| search.set_text("", window, cx));
            window.focus(&self.focus_handle, cx);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn is_editing(&self, row: &Translation) -> bool {
        self.editing
            .as_ref()
            .is_some_and(|editing| editing.locale == row.locale && editing.key == row.key)
    }

    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        self.set_translation(&row.locale, &row.key, "", cx);
    }

    fn add_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(locale) = self
            .selected_row()
            .map(|row| row.locale.clone())
            .or_else(|| self.locales.first().cloned())
        else {
            self.show_error(
                "The file has no locale at its top, such as en:. Add one in the code.",
                cx,
            );
            return;
        };
        let existing = self
            .rows
            .iter()
            .filter(|row| row.locale == locale)
            .map(|row| row.key.clone())
            .collect::<Vec<_>>();
        let spec = OptionsSpec {
            id: "rails-locale-add-key",
            title: "Add Key".into(),
            description: format!("Adds a {locale} translation to the file.").into(),
            run_label: "Add",
            fields: vec![
                OptionField::text(
                    "key",
                    "Key",
                    "Words joined by dots, as t(\"…\") looks it up, such as users.index.title or activerecord.attributes.user.email.",
                    "users.index.title",
                ),
                OptionField::text(
                    "translation",
                    "Translation",
                    "Placeholders such as %{count} are filled in when it's used.",
                    "",
                )
                .placeholder_from("key", |key| rails_default(key).unwrap_or_default()),
            ],
            build: Rc::new(move |values| {
                let key = values.text("key");
                if key.is_empty() {
                    return Err("Enter the key.");
                }
                if !is_translation_key(key) {
                    return Err("Key takes words joined by dots, such as users.index.title.");
                }
                if existing.iter().any(|existing| existing == key) {
                    return Err("The file has that key already. Edit it instead.");
                }
                let translation = values.text("translation");
                if translation.is_empty() {
                    return Err("Enter the translation.");
                }
                Ok(DialogCommand::Insert(format!("{key}\n{translation}")))
            }),
        };
        let this = cx.weak_entity();
        let insert: InsertHandler = Rc::new(move |built, _, cx| {
            let Some((key, translation)) = built.split_once('\n') else {
                return;
            };
            this.update(cx, |this, cx| {
                this.set_translation(&locale, key, translation, cx);
                this.selected = Some((locale.clone(), key.to_string()));
            })
            .log_err();
        });
        self.open_dialog(spec, insert, window, cx);
    }

    fn selected_point(&self, cx: &App) -> Option<Point> {
        let translation = self.selected_row()?;
        let snapshot = self.buffer.read(cx).snapshot();
        Some(snapshot.offset_to_point(translation.start.min(snapshot.len())))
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
        let row = self.rows.get(index).cloned();
        self.select(row.as_ref(), cx);
        let focus_handle = self.focus_handle.clone();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            menu.context(focus_handle)
                .action("Edit", EditTranslation.boxed_clone())
                .separator()
                .action("Show in Code", ShowTranslationInCode.boxed_clone())
                .separator()
                .action("Delete", DeleteTranslation.boxed_clone())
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
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(div().flex_1().min_w_0().child(self.search.clone()))
            .child(
                Button::new("add-key", "Add Key")
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                    .tooltip(Tooltip::text(
                        "Adds a translation, of one of Rails' own keys or one of yours.",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.add_key(window, cx))),
            )
    }

    fn render_header(&self) -> AnyElement {
        let heading =
            |text: &'static str| Label::new(text).size(LabelSize::Small).color(Color::Muted);
        h_flex()
            .w_full()
            .py_0p5()
            .child(
                div()
                    .w(KEY_COLUMN_WIDTH)
                    .flex_none()
                    .px_2()
                    .child(heading("Key")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .child(heading("Translation")),
            )
            .into_any_element()
    }

    fn render_locale(&self, locale: String) -> AnyElement {
        h_flex()
            .flex_none()
            .px_2()
            .pt_2()
            .pb_0p5()
            .child(
                Label::new(locale)
                    .size(LabelSize::Small)
                    .weight(FontWeight::SEMIBOLD)
                    .color(Color::Muted),
            )
            .into_any_element()
    }

    fn render_row(
        &self,
        index: usize,
        row: &Translation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let input = self
            .editing
            .as_ref()
            .filter(|_| self.is_editing(row))
            .map(|editing| editing.input.read(cx).editor().render(window, cx));
        let selected = self
            .selected
            .as_ref()
            .is_some_and(|(locale, key)| *locale == row.locale && *key == row.key);
        let text = if row.multiline {
            format!("{} …", row.value)
        } else {
            row.value.clone()
        };
        h_flex()
            .id(SharedString::from(format!("translation-{index}")))
            .flex_none()
            .w_full()
            .py_0p5()
            .when(selected, |row| row.bg(colors.element_selected))
            .when(!selected, |row| {
                row.hover(|style| style.bg(colors.ghost_element_hover))
            })
            .child(
                div()
                    .w(KEY_COLUMN_WIDTH)
                    .flex_none()
                    .overflow_x_hidden()
                    .px_2()
                    .child(
                        Label::new(row.key.clone())
                            .size(LabelSize::Small)
                            .color(Color::Accent)
                            .buffer_font(cx)
                            .truncate(),
                    ),
            )
            .child(match input {
                Some(input) => div()
                    .flex_1()
                    .min_w_0()
                    .mx_1()
                    .px_1()
                    .rounded_sm()
                    .bg(colors.editor_background)
                    .border_1()
                    .border_color(colors.border_focused)
                    .text_sm()
                    .child(input),
                None => div()
                    .flex_1()
                    .min_w_0()
                    .overflow_x_hidden()
                    .px_2()
                    .child(Label::new(text).size(LabelSize::Small).truncate()),
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.deploy_context_menu(index, event.position, window, cx);
                }),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let row = this.rows.get(index).cloned();
                // A click in the field being typed in places the cursor.
                if row.as_ref().is_some_and(|row| this.is_editing(row)) {
                    return;
                }
                window.focus(&this.focus_handle, cx);
                this.select(row.as_ref(), cx);
                if event.click_count() >= 2 {
                    this.edit_selected(window, cx);
                }
            }))
            .into_any_element()
    }
}

impl EventEmitter<ItemEvent> for LocaleEditor {}

impl Focusable for LocaleEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for LocaleEditor {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.buffer
            .read(cx)
            .file()
            .and_then(|file| file.path().file_name().map(|name| name.to_string()))
            .unwrap_or_else(|| "Locale".to_string())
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

impl Render for LocaleEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("RailsLocaleEditor");
        // Keys such as Backspace act on the selected translation only while
        // nothing is being typed in.
        let typing = self.search.focus_handle(cx).contains_focused(window, cx)
            || self
                .editing
                .as_ref()
                .is_some_and(|editing| editing.input.focus_handle(cx).contains_focused(window, cx));
        if !typing {
            key_context.add("not_editing");
        }
        let shown = self.shown_rows(cx);
        let searching = !self.search.read(cx).is_empty(cx);
        let message: Option<SharedString> = if self.entries.is_none() {
            Some(self.unreadable_message(cx).into())
        } else if self.locales.is_empty() {
            Some("The file has no locale at its top, such as en:. Add one in the code.".into())
        } else if shown.is_empty() && searching {
            Some("No keys match the search.".into())
        } else if shown.is_empty() {
            Some("No translations yet. Use Add Key to add one.".into())
        } else {
            None
        };
        // Locales show as headings only when the file has several.
        let show_locales = self.locales.len() > 1;
        let mut rows = Vec::new();
        let mut locale_shown: Option<String> = None;
        for index in shown {
            let Some(row) = self.rows.get(index).cloned() else {
                continue;
            };
            if show_locales && locale_shown.as_ref() != Some(&row.locale) {
                locale_shown = Some(row.locale.clone());
                rows.push(self.render_locale(row.locale.clone()));
            }
            rows.push(self.render_row(index, &row, window, cx));
        }
        v_flex()
            .size_full()
            // The pane puts its toolbar above the item, so the item has to
            // shrink to fit under it rather than keep its content's height.
            .min_h_0()
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .bg(colors.editor_background)
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                this.finish_editing(true, window, cx);
                this.select_offset(1, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.finish_editing(true, window, cx);
                this.select_offset(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.editing.is_some() {
                    this.finish_editing(true, window, cx);
                } else {
                    this.edit_selected(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.cancel(window, cx)))
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    this.cancel(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &editor::actions::Undo, _, cx| {
                this.buffer.update(cx, |buffer, cx| {
                    buffer.undo(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &editor::actions::Redo, _, cx| {
                this.buffer.update(cx, |buffer, cx| {
                    buffer.redo(cx);
                });
            }))
            .on_action(
                cx.listener(|this, _: &zed_actions::search::FocusSearch, window, cx| {
                    this.finish_editing(true, window, cx);
                    window.focus(&this.search.focus_handle(cx), cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &EditTranslation, window, cx| this.edit_selected(window, cx)),
            )
            .on_action(cx.listener(|this, _: &DeleteTranslation, _, cx| this.delete_selected(cx)))
            .on_action(cx.listener(|this, _: &ShowTranslationInCode, window, cx| {
                this.show_in_code(window, cx)
            }))
            .child(self.render_toolbar(cx))
            .when(!self.locales.is_empty(), |this| {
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
                            .id("locale-rows")
                            .size_full()
                            .pb_2()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .children(rows)
                            .when_some(message, |list, message| {
                                list.child(
                                    div().p_2().child(
                                        Label::new(message)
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

    const ENGLISH: &str = r#"# Files in the config/locales directory are used for internationalization.

en:
  hello: "Hello world"
  users:
    index:
      # The page's heading.
      title: Users
      empty: No users yet
  errors:
    messages:
      blank: "must be filled in"
"#;

    /// `text` with `edits` made, which must be in file order and not touch.
    fn apply(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
        edits.sort_by_key(|(range, _)| range.start);
        for pair in edits.windows(2) {
            assert!(pair[0].0.end < pair[1].0.start, "edits touch: {edits:?}");
        }
        let mut edited = text.to_string();
        for (range, new_text) in edits.into_iter().rev() {
            edited.replace_range(range, &new_text);
        }
        edited
    }

    fn set(text: &str, locale: &str, key: &str, value: &str) -> String {
        let entries = parse_yaml(text).expect("parses");
        let edit = set_translation_edit(text, &entries, locale, key, value).expect("edits");
        apply(text, vec![edit])
    }

    #[test]
    fn test_translations() {
        let entries = parse_yaml(ENGLISH).expect("parses");
        let found = translations(&entries)
            .into_iter()
            .map(|translation| (translation.locale, translation.key, translation.value))
            .collect::<Vec<_>>();
        let expected = [
            ("en", "hello", "Hello world"),
            ("en", "users.index.title", "Users"),
            ("en", "users.index.empty", "No users yet"),
            ("en", "errors.messages.blank", "must be filled in"),
        ]
        .map(|(locale, key, value)| (locale.to_string(), key.to_string(), value.to_string()));
        assert_eq!(found, expected);
    }

    #[test]
    fn test_set_translation() {
        // A translation the file has is changed in place, keeping its quotes.
        let edited = set(ENGLISH, "en", "hello", "Hi there");
        assert!(edited.contains("  hello: \"Hi there\"\n"));
        let edited = set(ENGLISH, "en", "users.index.title", "People");
        assert!(edited.contains("      title: People\n"));
        // A new key goes under the keys it's nested under that the file has.
        let edited = set(ENGLISH, "en", "users.index.subtitle", "All of them");
        assert!(
            edited.contains("      empty: No users yet\n      subtitle: All of them\n  errors:\n")
        );
        let edited = set(ENGLISH, "en", "users.show.title", "%{name}");
        assert!(edited.contains(
            "      empty: No users yet\n    show:\n      title: \"%{name}\"\n  errors:\n"
        ));
        // Words YAML reads as something else are quoted.
        let edited = set(ENGLISH, "en", "answer", "yes");
        assert!(edited.contains("      blank: \"must be filled in\"\n  answer: \"yes\"\n"));
        // A file with only its locale gets the key nested under it.
        let edited = set("pt-BR:\n", "pt-BR", "users.index.title", "Usuários");
        assert_eq!(
            edited,
            "pt-BR:\n  users:\n    index:\n      title: Usuários\n"
        );
        let entries = parse_yaml(ENGLISH).expect("parses");
        assert!(set_translation_edit(ENGLISH, &entries, "en", "hello.world", "x").is_err());
        assert!(set_translation_edit(ENGLISH, &entries, "en", "users", "x").is_err());
    }

    #[test]
    fn test_removal() {
        let entries = parse_yaml(ENGLISH).expect("parses");
        // The comment above a translation goes with it.
        let range = removal_range(&entries, "en", "users.index.title").expect("there");
        let mut edited = ENGLISH.to_string();
        edited.replace_range(range, "");
        assert!(edited.contains("    index:\n      empty: No users yet\n"));
        // So do the keys it's nested under that hold nothing else.
        let range = removal_range(&entries, "en", "errors.messages.blank").expect("there");
        let mut edited = ENGLISH.to_string();
        edited.replace_range(range, "");
        assert!(edited.ends_with("      empty: No users yet\n"));
        assert_eq!(removal_range(&entries, "en", "users.index"), None);
    }

    #[test]
    fn test_paths_and_codes() {
        assert_eq!(
            locales_folder("config/locales/en.yml"),
            Some("config/locales")
        );
        assert_eq!(
            locales_folder("config/locales/models/pt-BR.yml"),
            Some("config/locales")
        );
        assert_eq!(
            locales_folder("app/config/locales/en.yml"),
            Some("app/config/locales")
        );
        assert_eq!(locales_folder("config/database.yml"), None);
        assert!(is_translation_key("users.index.title"));
        assert!(!is_translation_key("users..title"));
        assert!(is_translation_key("activerecord.models.admin/user"));
        assert_eq!(
            rails_default("activerecord.attributes.user.first_name").as_deref(),
            Some("First name")
        );
        assert_eq!(
            rails_default("activerecord.attributes.post.author_id").as_deref(),
            Some("Author")
        );
        assert_eq!(
            rails_default("activerecord.models.admin/line_item").as_deref(),
            Some("Line item")
        );
        assert_eq!(
            rails_default("errors.messages.blank").as_deref(),
            Some("can't be blank")
        );
        assert_eq!(yaml_key("yes"), "\"yes\"");
        assert_eq!(yaml_key("pt-BR"), "pt-BR");
    }
}
