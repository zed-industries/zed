//! A dialog that sets a command's options before it runs, and the commands
//! that open one.

use std::{path::PathBuf, rc::Rc};

use editor::{Editor, SelectionEffects};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Subscription,
    Task, WeakEntity, Window,
};
use language::{Point, ToPoint as _};
use ui::{IconButton, Modal, ModalFooter, ModalHeader, Switch, ToggleState, Tooltip, prelude::*};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{
    combo_box::{combo_box, plain_select, select_box},
    command_picker::is_path_inside_project,
    command_preview,
    kamal::kamal_target,
    project_facts::{self, ProjectFacts, Source},
    run_bundle_command, run_interactive_command, run_kamal_command, run_rails_command,
    settings_layout::{self, DropdownEntry, ScrollingContent},
    test_tasks::{TestFramework, detect_test_framework},
    with_rails_project_root,
};

pub(crate) struct OptionField {
    kind: FieldKind,
    /// The choice or text field, by key, and the values of it under which
    /// this field shows; it always shows when `None`.
    shown_when: Option<(&'static str, ShownWhen)>,
    /// A second condition the field shows under, besides `shown_when`, such
    /// as the kind picked in a dialog that holds the fields of several.
    shown_within: Option<(&'static str, ShownWhen)>,
    /// For a text field drawn as a select: where its items come from, whether
    /// it holds several of them, and the kind of select.
    suggestions: Option<(Source, bool, SelectKind)>,
    /// The value the field starts with, such as the one a route being edited
    /// already has.
    initial: Option<String>,
    /// For a text field: the text field, by key, whose value gives this
    /// field's placeholder, and how.
    placeholder_from: Option<(&'static str, PlaceholderFrom)>,
    /// For a text field: the text field, by key, whose value gives this
    /// field's text, and how.
    text_from: Option<(&'static str, PlaceholderFrom)>,
}

/// The placeholder a text field shows for the value of another field.
pub(crate) type PlaceholderFrom = Rc<dyn Fn(&str) -> String>;

/// Whether a field shows for another field's choice, or its text, trimmed.
pub(crate) type ShownWhen = Rc<dyn Fn(&str) -> bool>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectKind {
    /// A filtered list, for lists that can be long.
    Filtered,
    /// A filtered list that also takes a value of one's own, for fields
    /// whose items are only suggestions.
    Suggestions,
    /// A dropdown of the items, for short lists.
    Dropdown,
}

/// The units a duration field picks from, as Ruby's methods name them.
const DURATION_UNITS: &[&str] = &["seconds", "minutes", "hours", "days"];

enum FieldKind {
    Text {
        key: &'static str,
        title: SharedString,
        description: SharedString,
        placeholder: SharedString,
    },
    Switch {
        key: &'static str,
        title: &'static str,
        description: &'static str,
        on: bool,
    },
    Choice {
        key: &'static str,
        title: &'static str,
        description: &'static str,
        choices: Vec<String>,
    },
    /// A dropdown for picking any number of the items `source` offers; its
    /// value is the items picked, separated by spaces.
    Picks {
        key: &'static str,
        title: &'static str,
        description: &'static str,
        source: Source,
        /// What the dropdown shows while nothing is picked.
        empty_label: &'static str,
    },
    /// A number and a unit, such as `5.minutes`.
    Duration {
        key: &'static str,
        title: &'static str,
        description: &'static str,
        placeholder: &'static str,
    },
    /// Rows the user adds and removes, each with the same columns.
    List {
        key: &'static str,
        title: &'static str,
        description: &'static str,
        add_label: &'static str,
        columns: Vec<ListColumn>,
    },
}

pub(crate) enum ListColumn {
    Text { placeholder: &'static str },
    Choice { choices: Vec<String> },
}

impl OptionField {
    fn new(kind: FieldKind) -> Self {
        Self {
            kind,
            shown_when: None,
            shown_within: None,
            suggestions: None,
            initial: None,
            placeholder_from: None,
            text_from: None,
        }
    }

    /// Fills this text field with the text `text` makes of the value of the
    /// text field `key`, as that value changes, while it is empty or still
    /// holds the text it was last filled with.
    pub(crate) fn text_from(
        mut self,
        key: &'static str,
        text: impl Fn(&str) -> String + 'static,
    ) -> Self {
        self.text_from = Some((key, Rc::new(text)));
        self
    }

    /// Gives this text field the placeholder `placeholder` makes of the
    /// value of the text field `key`, as that value changes.
    pub(crate) fn placeholder_from(
        mut self,
        key: &'static str,
        placeholder: impl Fn(&str) -> String + 'static,
    ) -> Self {
        self.placeholder_from = Some((key, Rc::new(placeholder)));
        self
    }

    /// Draws this text field as a filtered select of the items of `source`;
    /// it holds several of them when `multiple`.
    pub(crate) fn select(mut self, source: Source, multiple: bool) -> Self {
        self.suggestions = Some((source, multiple, SelectKind::Filtered));
        self
    }

    /// Draws this text field as a filtered select of the items of `source`
    /// that also takes a value of one's own; it holds several values when
    /// `multiple`.
    pub(crate) fn suggest(mut self, source: Source, multiple: bool) -> Self {
        self.suggestions = Some((source, multiple, SelectKind::Suggestions));
        self
    }

    /// Draws this text field as a dropdown of the few items of `source`; it
    /// holds several of them when `multiple`.
    pub(crate) fn dropdown(mut self, source: Source, multiple: bool) -> Self {
        self.suggestions = Some((source, multiple, SelectKind::Dropdown));
        self
    }

    pub(crate) fn picks(
        key: &'static str,
        title: &'static str,
        description: &'static str,
        source: Source,
        empty_label: &'static str,
    ) -> Self {
        Self::new(FieldKind::Picks {
            key,
            title,
            description,
            source,
            empty_label,
        })
    }

    /// A number and a unit; `placeholder`, such as `5.minutes`, gives the
    /// number's placeholder and the unit picked at first.
    pub(crate) fn duration(
        key: &'static str,
        title: &'static str,
        description: &'static str,
        placeholder: &'static str,
    ) -> Self {
        Self::new(FieldKind::Duration {
            key,
            title,
            description,
            placeholder,
        })
    }

    pub(crate) fn list(
        key: &'static str,
        title: &'static str,
        description: &'static str,
        add_label: &'static str,
        columns: Vec<ListColumn>,
    ) -> Self {
        Self::new(FieldKind::List {
            key,
            title,
            description,
            add_label,
            columns,
        })
    }

    pub(crate) fn text(
        key: &'static str,
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
    ) -> Self {
        Self::new(FieldKind::Text {
            key,
            title: title.into(),
            description: description.into(),
            placeholder: placeholder.into(),
        })
    }

    pub(crate) fn switch(
        key: &'static str,
        title: &'static str,
        description: &'static str,
        on: bool,
    ) -> Self {
        Self::new(FieldKind::Switch {
            key,
            title,
            description,
            on,
        })
    }

    pub(crate) fn choice(
        key: &'static str,
        title: &'static str,
        description: &'static str,
        choices: Vec<String>,
    ) -> Self {
        Self::new(FieldKind::Choice {
            key,
            title,
            description,
            choices,
        })
    }

    /// Starts this field with `value`: the text of a text field, the choice
    /// of a choice field, or the items of a picks field, separated by spaces.
    pub(crate) fn initial(mut self, value: impl Into<String>) -> Self {
        self.initial = Some(value.into());
        self
    }

    /// Shows this field only while the choice field `key` has one of
    /// `choices`; hidden, it holds no value.
    pub(crate) fn shown_when(
        mut self,
        key: &'static str,
        choices: &'static [&'static str],
    ) -> Self {
        self.shown_when = Some((key, Rc::new(move |choice| choices.contains(&choice))));
        self
    }

    /// Shows this field only while the choice of the choice field `key`, or
    /// the text of the text field `key`, meets `condition`; hidden, it holds
    /// no value.
    pub(crate) fn shown_if(
        mut self,
        key: &'static str,
        condition: impl Fn(&str) -> bool + 'static,
    ) -> Self {
        self.shown_when = Some((key, Rc::new(condition)));
        self
    }

    /// Shows this field only while the choice field `key` has `condition`
    /// met, as well as under its own `shown_when`; hidden, it holds no value.
    pub(crate) fn shown_within(
        mut self,
        key: &'static str,
        condition: impl Fn(&str) -> bool + 'static,
    ) -> Self {
        self.shown_within = Some((key, Rc::new(condition)));
        self
    }

    fn key(&self) -> &'static str {
        match &self.kind {
            FieldKind::Text { key, .. }
            | FieldKind::Switch { key, .. }
            | FieldKind::Choice { key, .. }
            | FieldKind::Picks { key, .. }
            | FieldKind::Duration { key, .. }
            | FieldKind::List { key, .. } => key,
        }
    }
}

/// The number and the unit index a duration field starts with.
fn duration_placeholder(placeholder: &str) -> (&str, usize) {
    let (number, unit) = placeholder
        .split_once('.')
        .unwrap_or((placeholder, "seconds"));
    let unit = DURATION_UNITS
        .iter()
        .position(|candidate| candidate.trim_end_matches('s') == unit.trim_end_matches('s'))
        .unwrap_or(0);
    (number, unit)
}

/// Ruby for `number` of the unit at `unit`, such as `5.minutes`; what was
/// typed when it isn't a whole number, so the command reports it.
fn duration_code(number: &str, unit: usize) -> String {
    let number = number.trim();
    if number.is_empty() || !number.chars().all(|character| character.is_ascii_digit()) {
        return number.to_string();
    }
    let unit = DURATION_UNITS.get(unit).copied().unwrap_or("seconds");
    if number == "1" {
        format!("1.{}", unit.trim_end_matches('s'))
    } else {
        format!("{number}.{unit}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OptionValue {
    Text(String),
    Switch(bool),
    Choice(String),
    /// The rows of a list, each with its columns' text or choice, leaving out
    /// rows whose text is all empty.
    List(Vec<Vec<String>>),
}

/// The values a dialog's fields hold, by key.
#[derive(Clone, Debug, Default)]
pub(crate) struct OptionValues(pub(crate) Vec<(&'static str, OptionValue)>);

impl OptionValues {
    fn value(&self, key: &str) -> Option<&OptionValue> {
        self.0
            .iter()
            .find(|(value_key, _)| *value_key == key)
            .map(|(_, value)| value)
    }

    /// The text typed in a text field, trimmed.
    pub(crate) fn text(&self, key: &str) -> &str {
        match self.value(key) {
            Some(OptionValue::Text(text)) => text.trim(),
            _ => "",
        }
    }

    pub(crate) fn switch(&self, key: &str) -> bool {
        matches!(self.value(key), Some(OptionValue::Switch(true)))
    }

    pub(crate) fn choice(&self, key: &str) -> &str {
        match self.value(key) {
            Some(OptionValue::Choice(choice)) => choice,
            _ => "",
        }
    }

    pub(crate) fn list(&self, key: &str) -> &[Vec<String>] {
        match self.value(key) {
            Some(OptionValue::List(rows)) => rows,
            _ => &[],
        }
    }
}

enum ListCell {
    Text(Entity<InputField>),
    Choice(usize),
}

/// A row of a list field. `id` stays the same while rows are added and
/// removed, so each row keeps its own element ids.
struct ListRow {
    id: usize,
    cells: Vec<ListCell>,
}

#[derive(Default)]
struct ListState {
    rows: Vec<ListRow>,
    next_id: usize,
}

impl ListState {
    fn push(&mut self, columns: &[ListColumn], window: &mut Window, cx: &mut App) {
        let cells = columns
            .iter()
            .map(|column| match column {
                ListColumn::Text { placeholder } => ListCell::Text(
                    cx.new(|cx| InputField::new(window, cx, placeholder).tab_index(0)),
                ),
                ListColumn::Choice { .. } => ListCell::Choice(0),
            })
            .collect();
        self.rows.push(ListRow {
            id: self.next_id,
            cells,
        });
        self.next_id += 1;
    }

    fn first_input(&self) -> Option<&Entity<InputField>> {
        self.rows
            .iter()
            .flat_map(|row| &row.cells)
            .find_map(|cell| match cell {
                ListCell::Text(input) => Some(input),
                ListCell::Choice(_) => None,
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DialogCommand {
    Rails(Vec<String>),
    /// Runs `bin/rails` in a terminal the user works in: a new one, or the
    /// one the server uses.
    RailsInteractive {
        arguments: Vec<String>,
        new_terminal: bool,
    },
    Bundle(Vec<String>),
    Kamal(Vec<String>),
    /// Inserts this code at the cursor of the editor the dialog was opened for.
    Insert(String),
}

pub(crate) type BuildCommand = Rc<dyn Fn(&OptionValues) -> Result<DialogCommand, &'static str>>;

/// Takes the code a dialog builds, for a dialog that writes it somewhere other
/// than an editor's cursor.
pub(crate) type InsertHandler = Rc<dyn Fn(String, &mut Window, &mut App)>;

pub(crate) struct OptionsSpec {
    pub(crate) id: &'static str,
    pub(crate) title: SharedString,
    pub(crate) description: SharedString,
    pub(crate) run_label: &'static str,
    pub(crate) fields: Vec<OptionField>,
    pub(crate) build: BuildCommand,
}

pub(crate) struct OptionsDialog {
    workspace: WeakEntity<Workspace>,
    editor: Option<WeakEntity<Editor>>,
    /// Where the code goes instead of `editor`'s cursor.
    insert_with: Option<InsertHandler>,
    /// Whether the code it builds shows under the options. A dialog that
    /// builds values for its handler rather than code shows only why it
    /// can't save yet.
    show_preview: bool,
    documentation: Option<String>,
    focus_handle: FocusHandle,
    content: ScrollingContent,
    spec: OptionsSpec,
    inputs: Vec<Option<Entity<InputField>>>,
    switches: Vec<bool>,
    selections: Vec<usize>,
    lists: Vec<ListState>,
    /// The items checked in each picks field.
    picked: Vec<Vec<String>>,
    /// The placeholders set from other fields' values, by field index.
    placeholders: Vec<(usize, String)>,
    /// For the fields filled from another field's value, by index: the value
    /// last filled from, and the text filled in.
    filled: Vec<(usize, String, String)>,
    /// Whether the footer says why the dialog can't run yet: once a field
    /// has changed or Enter was pressed, not while it's still untouched.
    show_error: bool,
    project_root: Option<PathBuf>,
    facts: ProjectFacts,
    _load_facts: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl OptionsDialog {
    /// A dialog for code to insert in `editor`, or for a command run in the
    /// project at `project_root`; its fields offer what that project holds.
    fn new(
        workspace: WeakEntity<Workspace>,
        editor: Option<WeakEntity<Editor>>,
        project_root: Option<PathBuf>,
        documentation: Option<String>,
        spec: OptionsSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let inputs = spec
            .fields
            .iter()
            .map(|field| match &field.kind {
                FieldKind::Text { placeholder, .. } => {
                    let input = cx.new(|cx| InputField::new(window, cx, placeholder).tab_index(0));
                    if let Some(initial) = &field.initial {
                        input.update(cx, |input, cx| input.set_text(initial, window, cx));
                    }
                    Some(input)
                }
                FieldKind::Duration { placeholder, .. } => {
                    let (number, _) = duration_placeholder(placeholder);
                    Some(cx.new(|cx| InputField::new(window, cx, number).tab_index(0)))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let switches = spec
            .fields
            .iter()
            .map(|field| matches!(field.kind, FieldKind::Switch { on: true, .. }))
            .collect();
        let selections = spec
            .fields
            .iter()
            .map(|field| match (&field.kind, &field.initial) {
                (FieldKind::Duration { placeholder, .. }, _) => duration_placeholder(placeholder).1,
                (FieldKind::Choice { choices, .. }, Some(initial)) => choices
                    .iter()
                    .position(|choice| choice == initial)
                    .unwrap_or(0),
                _ => 0,
            })
            .collect();
        let picked = spec
            .fields
            .iter()
            .map(|field| match (&field.kind, &field.initial) {
                (FieldKind::Picks { .. }, Some(initial)) => {
                    initial.split_whitespace().map(str::to_string).collect()
                }
                _ => Vec::new(),
            })
            .collect();
        let load_facts = match (&editor, project_root.clone()) {
            (Some(editor), _) => {
                ProjectFacts::load_into(editor, cx, |this: &mut Self, facts| this.facts = facts)
            }
            (None, Some(project_root)) => {
                ProjectFacts::load_root_into(project_root, cx, |this: &mut Self, facts| {
                    this.facts = facts
                })
            }
            (None, None) => Task::ready(()),
        };
        let lists = spec
            .fields
            .iter()
            .map(|field| {
                let mut list = ListState::default();
                if let FieldKind::List { columns, .. } = &field.kind {
                    list.push(columns, window, cx);
                }
                list
            })
            .collect::<Vec<_>>();
        let field_inputs = inputs.iter().flatten();
        let list_inputs = lists
            .iter()
            .flat_map(|list| &list.rows)
            .flat_map(|row| &row.cells)
            .filter_map(|cell| match cell {
                ListCell::Text(input) => Some(input),
                ListCell::Choice(_) => None,
            });
        let subscriptions = field_inputs
            .chain(list_inputs)
            .map(|input| Self::watch_input(input, window, cx))
            .collect();
        Self {
            workspace,
            editor,
            insert_with: None,
            show_preview: true,
            documentation,
            focus_handle: cx.focus_handle(),
            content: ScrollingContent::new(),
            spec,
            inputs,
            switches,
            selections,
            lists,
            picked,
            placeholders: Vec::new(),
            filled: Vec::new(),
            show_error: false,
            project_root,
            facts: ProjectFacts::default(),
            _load_facts: load_facts,
            _subscriptions: subscriptions,
        }
    }

    fn toggle_pick(&mut self, index: usize, item: String, cx: &mut Context<Self>) {
        if let Some(picked) = self.picked.get_mut(index) {
            match picked.iter().position(|picked_item| *picked_item == item) {
                Some(position) => {
                    picked.remove(position);
                }
                None => picked.push(item),
            }
        }
        self.show_error = true;
        cx.notify();
    }

    /// The items checked in the picks field at `index`, in the order offered.
    fn picks_value(&self, index: usize, source: Source) -> String {
        let Some(picked) = self.picked.get(index) else {
            return String::new();
        };
        self.facts
            .items(source)
            .into_iter()
            .filter(|item| picked.contains(item))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Redraws the dialog as `input` is typed in, so the preview follows it.
    fn watch_input(
        input: &Entity<InputField>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        let this = cx.weak_entity();
        let editor = input.read(cx).editor().clone();
        editor.subscribe(
            Box::new(move |event, _, cx| {
                if event == ErasedEditorEvent::BufferEdited {
                    this.update(cx, |this, cx| {
                        this.show_error = true;
                        cx.notify();
                    })
                    .log_err();
                }
            }),
            window,
            cx,
        )
    }

    /// Whether the field at `index` shows, given the choices made so far. A
    /// field that depends on a hidden choice field is hidden too.
    fn is_shown(&self, index: usize, cx: &App) -> bool {
        let Some(field) = self.spec.fields.get(index) else {
            return false;
        };
        [&field.shown_within, &field.shown_when]
            .into_iter()
            .flatten()
            .all(|(key, condition)| self.condition_holds(index, key, condition, cx))
    }

    /// Whether the value of the shown field `key`, other than the field at
    /// `index`, meets `condition`. Several fields may have the same key, each
    /// for a different choice of another field; the shown one counts.
    fn condition_holds(&self, index: usize, key: &str, condition: &ShownWhen, cx: &App) -> bool {
        self.spec
            .fields
            .iter()
            .enumerate()
            .filter(|(choice_index, field)| field.key() == key && *choice_index != index)
            .find(|(choice_index, _)| self.is_shown(*choice_index, cx))
            .and_then(|(choice_index, field)| match &field.kind {
                FieldKind::Choice { choices, .. } => self
                    .selections
                    .get(choice_index)
                    .and_then(|selection| choices.get(*selection))
                    .cloned(),
                FieldKind::Text { .. } => self
                    .inputs
                    .get(choice_index)
                    .and_then(Option::as_ref)
                    .map(|input| input.read(cx).text(cx).trim().to_string()),
                _ => None,
            })
            .is_some_and(|value| condition(&value))
    }

    fn list_rows(&self, index: usize, columns: &[ListColumn], cx: &App) -> Vec<Vec<String>> {
        let Some(list) = self.lists.get(index) else {
            return Vec::new();
        };
        list.rows
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .zip(columns)
                    .map(|(cell, column)| match (cell, column) {
                        (ListCell::Text(input), _) => input.read(cx).text(cx).trim().to_string(),
                        (ListCell::Choice(selection), ListColumn::Choice { choices }) => {
                            choices.get(*selection).cloned().unwrap_or_default()
                        }
                        (ListCell::Choice(_), ListColumn::Text { .. }) => String::new(),
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|cells| {
                cells.iter().zip(columns).any(|(cell, column)| {
                    matches!(column, ListColumn::Text { .. }) && !cell.is_empty()
                })
            })
            .collect()
    }

    fn add_list_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(FieldKind::List { columns, .. }) =
            self.spec.fields.get(index).map(|field| &field.kind)
        else {
            return;
        };
        let Some(list) = self.lists.get_mut(index) else {
            return;
        };
        list.push(columns, window, cx);
        let first_input = list.rows.last().and_then(|row| {
            row.cells.iter().find_map(|cell| match cell {
                ListCell::Text(input) => Some(input.clone()),
                ListCell::Choice(_) => None,
            })
        });
        let new_inputs = list
            .rows
            .last()
            .into_iter()
            .flat_map(|row| &row.cells)
            .filter_map(|cell| match cell {
                ListCell::Text(input) => Some(input.clone()),
                ListCell::Choice(_) => None,
            })
            .collect::<Vec<_>>();
        for input in &new_inputs {
            let subscription = Self::watch_input(input, window, cx);
            self._subscriptions.push(subscription);
        }
        if let Some(input) = first_input {
            window.focus(&input.read(cx).focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn remove_list_row(&mut self, index: usize, id: usize, cx: &mut Context<Self>) {
        if let Some(list) = self.lists.get_mut(index) {
            list.rows.retain(|row| row.id != id);
        }
        cx.notify();
    }

    fn render_list(
        &self,
        index: usize,
        key: &'static str,
        title: &'static str,
        description: &'static str,
        add_label: &'static str,
        columns: &[ListColumn],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = self
            .lists
            .get(index)
            .map(|list| list.rows.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|row| {
                let id = row.id;
                let cells = row.cells.iter().zip(columns).enumerate().map(
                    |(column_index, (cell, column))| match (cell, column) {
                        (ListCell::Text(input), _) => div()
                            .flex_1()
                            .min_w_0()
                            .child(input.clone())
                            .into_any_element(),
                        (ListCell::Choice(selection), ListColumn::Choice { choices }) => {
                            let entries = choices
                                .iter()
                                .enumerate()
                                .map(|(choice_index, choice)| {
                                    let this = cx.weak_entity();
                                    DropdownEntry {
                                        label: choice.clone().into(),
                                        on_select: Rc::new(move |_, cx| {
                                            this.update(cx, |this, cx| {
                                                if let Some(ListCell::Choice(selection)) = this
                                                    .lists
                                                    .get_mut(index)
                                                    .and_then(|list| {
                                                        list.rows
                                                            .iter_mut()
                                                            .find(|row| row.id == id)
                                                    })
                                                    .and_then(|row| row.cells.get_mut(column_index))
                                                {
                                                    *selection = choice_index;
                                                }
                                                cx.notify();
                                            })
                                            .log_err();
                                        }),
                                    }
                                })
                                .collect();
                            settings_layout::dropdown(
                                &format!("{}-{key}-{id}-{column_index}", self.spec.id),
                                choices.get(*selection).cloned().unwrap_or_default(),
                                entries,
                                window,
                                cx,
                            )
                            .into_any_element()
                        }
                        (ListCell::Choice(_), ListColumn::Text { .. }) => div().into_any_element(),
                    },
                );
                h_flex()
                    .w_full()
                    .py_1()
                    .gap_2()
                    .children(cells)
                    .child(
                        IconButton::new((key, id), IconName::Trash)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("Remove"))
                            .tab_index(0isize)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_list_row(index, id, cx)
                            })),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        v_flex()
            .w_full()
            .py_1()
            .child(Label::new(title))
            .child(
                Label::new(description)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(v_flex().w_full().pt_1().children(rows))
            .child(
                h_flex().pt_1().child(
                    Button::new(SharedString::from(format!("{key}-add")), add_label)
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                        .style(ButtonStyle::Subtle)
                        .tab_index(0isize)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.add_list_row(index, window, cx)
                        })),
                ),
            )
            .into_any_element()
    }

    /// Sets the placeholders that follow another field's value, where it
    /// gives a different one than the field shows.
    fn update_placeholders(&mut self, values: &OptionValues, window: &mut Window, cx: &mut App) {
        for (index, field) in self.spec.fields.iter().enumerate() {
            let Some((source, placeholder)) = &field.placeholder_from else {
                continue;
            };
            let Some(input) = self.inputs.get(index).and_then(Option::as_ref) else {
                continue;
            };
            let wanted = placeholder(values.text(source));
            let shown = self
                .placeholders
                .iter()
                .find(|(field, _)| *field == index)
                .map(|(_, shown)| shown);
            if shown == Some(&wanted) {
                continue;
            }
            let editor = input.read(cx).editor().clone();
            editor.set_placeholder_text(&wanted, window, cx);
            self.placeholders.retain(|(field, _)| *field != index);
            self.placeholders.push((index, wanted));
        }
    }

    /// Refills the fields that follow another field's value when that value
    /// changed, leaving alone any text typed in them.
    fn update_filled_fields(&mut self, values: &OptionValues, window: &mut Window, cx: &mut App) {
        for (index, field) in self.spec.fields.iter().enumerate() {
            let Some((source, text)) = &field.text_from else {
                continue;
            };
            let Some(input) = self.inputs.get(index).and_then(Option::as_ref) else {
                continue;
            };
            let source_value = values.text(source);
            let last = self
                .filled
                .iter()
                .find(|(field, _, _)| *field == index)
                .map(|(_, value, filled)| (value.clone(), filled.clone()));
            if last
                .as_ref()
                .is_some_and(|(value, _)| value == source_value)
            {
                continue;
            }
            let current = input.read(cx).text(cx);
            let untouched = current.trim().is_empty()
                || last.as_ref().is_some_and(|(_, filled)| *filled == current);
            let mut filled = last.map(|(_, filled)| filled).unwrap_or_default();
            if untouched {
                filled = text(source_value);
                if filled != current {
                    let editor = input.read(cx).editor().clone();
                    editor.set_text(&filled, window, cx);
                }
            }
            self.filled.retain(|(field, _, _)| *field != index);
            self.filled.push((index, source_value.to_string(), filled));
        }
    }

    fn values(&self, cx: &App) -> OptionValues {
        OptionValues(
            self.spec
                .fields
                .iter()
                .enumerate()
                // A hidden field's value is left out, so what was typed in it
                // before its choice changed doesn't reach the command.
                .filter(|(index, _)| self.is_shown(*index, cx))
                .map(|(index, field)| {
                    let value = match &field.kind {
                        FieldKind::Text { .. } => OptionValue::Text(
                            self.inputs
                                .get(index)
                                .and_then(Option::as_ref)
                                .map(|input| input.read(cx).text(cx))
                                .unwrap_or_default(),
                        ),
                        FieldKind::Switch { .. } => {
                            OptionValue::Switch(self.switches.get(index).copied().unwrap_or(false))
                        }
                        FieldKind::Choice { choices, .. } => OptionValue::Choice(
                            self.selections
                                .get(index)
                                .and_then(|selection| choices.get(*selection))
                                .cloned()
                                .unwrap_or_default(),
                        ),
                        FieldKind::List { columns, .. } => {
                            OptionValue::List(self.list_rows(index, columns, cx))
                        }
                        FieldKind::Picks { source, .. } => {
                            OptionValue::Text(self.picks_value(index, *source))
                        }
                        FieldKind::Duration { .. } => OptionValue::Text(duration_code(
                            &self
                                .inputs
                                .get(index)
                                .and_then(Option::as_ref)
                                .map(|input| input.read(cx).text(cx))
                                .unwrap_or_default(),
                            self.selections.get(index).copied().unwrap_or(0),
                        )),
                    };
                    (field.key(), value)
                })
                .collect(),
        )
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.run(window, cx);
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let command = match (self.spec.build)(&self.values(cx)) {
            Ok(command) => command,
            Err(_) => {
                self.show_error = true;
                cx.notify();
                return;
            }
        };
        cx.emit(DismissEvent);
        if let DialogCommand::Insert(code) = command {
            if let Some(insert) = &self.insert_with {
                insert(code, window, cx);
            } else if let Some(editor) = &self.editor {
                insert_code(editor, &code, Some(&self.facts), window, cx);
            }
            return;
        }
        self.workspace
            .update(cx, |workspace, cx| match command {
                DialogCommand::Rails(arguments) => {
                    run_rails_command(workspace, arguments, window, cx)
                }
                DialogCommand::RailsInteractive {
                    arguments,
                    new_terminal,
                } => run_interactive_command(workspace, arguments, new_terminal, window, cx),
                DialogCommand::Bundle(arguments) => {
                    run_bundle_command(workspace, arguments, window, cx)
                }
                DialogCommand::Kamal(arguments) => {
                    run_kamal_command(workspace, arguments, window, cx)
                }
                DialogCommand::Insert(_) => {}
            })
            .log_err();
    }

    fn render_picks(
        &self,
        index: usize,
        key: &'static str,
        source: Source,
        empty_label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let items = self.facts.items(source);
        if items.is_empty() {
            return Label::new("None found in this project.")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element();
        }
        let picked = self.picked.get(index).cloned().unwrap_or_default();
        let picked = items
            .iter()
            .filter(|item| picked.contains(item))
            .map(|item| SharedString::from(item.clone()))
            .collect::<Vec<_>>();
        let this = cx.weak_entity();
        let on_toggle = Rc::new(move |item: SharedString, _: &mut Window, cx: &mut App| {
            this.update(cx, |this, cx| this.toggle_pick(index, item.to_string(), cx))
                .log_err();
        });
        settings_layout::multi_select(
            &format!("{}-{key}", self.spec.id),
            items.into_iter().map(SharedString::from).collect(),
            &picked,
            empty_label,
            on_toggle,
            window,
            cx,
        )
    }

    fn render_duration(
        &self,
        index: usize,
        key: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(input) = self.inputs.get(index).and_then(Option::as_ref) else {
            return div().into_any_element();
        };
        let selection = self.selections.get(index).copied().unwrap_or(0);
        let entries = DURATION_UNITS
            .iter()
            .enumerate()
            .map(|(unit_index, unit)| {
                let this = cx.weak_entity();
                DropdownEntry {
                    label: (*unit).into(),
                    on_select: Rc::new(move |_, cx| {
                        this.update(cx, |this, cx| {
                            if let Some(selection) = this.selections.get_mut(index) {
                                *selection = unit_index;
                            }
                            cx.notify();
                        })
                        .log_err();
                    }),
                }
            })
            .collect();
        h_flex()
            .w(rems(20.))
            .gap_2()
            .child(div().w(rems(8.)).child(input.clone()))
            .child(settings_layout::dropdown(
                &format!("{}-{key}-unit", self.spec.id),
                DURATION_UNITS
                    .get(selection)
                    .copied()
                    .unwrap_or_default()
                    .to_string(),
                entries,
                window,
                cx,
            ))
            .into_any_element()
    }

    /// The code the dialog would insert, or the command it would run, or why
    /// it can't yet, under the options.
    fn render_preview(
        &self,
        items: Vec<AnyElement>,
        command: &Result<DialogCommand, &'static str>,
        cx: &App,
    ) -> Vec<AnyElement> {
        if !self.show_preview {
            return items;
        }
        if self.editor.is_some() || self.insert_with.is_some() {
            return match command {
                Ok(DialogCommand::Insert(code)) => {
                    settings_layout::with_code_preview(items, Ok::<_, &str>(code.clone()), cx)
                }
                Ok(_) => items,
                Err(error) => settings_layout::with_code_preview(items, Err(*error), cx),
            };
        }
        let command_line = match command {
            Ok(
                DialogCommand::Rails(arguments) | DialogCommand::RailsInteractive { arguments, .. },
            ) => Ok(command_preview("bin/rails", arguments)),
            Ok(DialogCommand::Bundle(arguments)) => Ok(command_preview("bundle", arguments)),
            Ok(DialogCommand::Kamal(arguments)) => {
                let mut arguments = arguments.clone();
                if let Some(project_root) = &self.project_root {
                    arguments.extend(kamal_target(project_root, cx).arguments());
                }
                Ok(command_preview("bin/kamal", &arguments))
            }
            Ok(DialogCommand::Insert(code)) => Ok(code.clone()),
            Err(error) => Err(*error),
        };
        settings_layout::with_command_preview(items, command_line, cx)
    }

    fn render_fields(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let shown = (0..self.spec.fields.len())
            .map(|index| self.is_shown(index, cx))
            .collect::<Vec<_>>();
        let rows = self
            .spec
            .fields
            .iter()
            .enumerate()
            .filter(|(index, _)| shown.get(*index).copied().unwrap_or(false))
            .map(|(index, field)| match &field.kind {
                FieldKind::Text {
                    key,
                    title,
                    description,
                    ..
                } => settings_layout::row(
                    title.clone(),
                    Some(description.clone()),
                    match self.inputs.get(index).and_then(Option::as_ref) {
                        Some(input) => match field.suggestions {
                            Some((source, multiple, SelectKind::Filtered)) => select_box(
                                &format!("{}-{key}", self.spec.id),
                                input,
                                self.facts.items(source),
                                multiple,
                                window,
                                cx,
                            ),
                            Some((source, multiple, SelectKind::Suggestions)) => combo_box(
                                &format!("{}-{key}", self.spec.id),
                                input,
                                self.facts.items(source),
                                multiple,
                                window,
                                cx,
                            ),
                            Some((source, multiple, SelectKind::Dropdown)) => plain_select(
                                &format!("{}-{key}", self.spec.id),
                                input,
                                self.facts.items(source),
                                multiple,
                                cx,
                            ),
                            None => settings_layout::text_input(input).into_any_element(),
                        },
                        None => div().into_any_element(),
                    },
                ),
                FieldKind::Picks {
                    key,
                    title,
                    description,
                    source,
                    empty_label,
                } => settings_layout::row(
                    *title,
                    Some((*description).into()),
                    self.render_picks(index, key, *source, empty_label, window, cx),
                ),
                FieldKind::Duration {
                    key,
                    title,
                    description,
                    ..
                } => settings_layout::row(
                    *title,
                    Some((*description).into()),
                    self.render_duration(index, key, window, cx),
                ),
                FieldKind::Switch {
                    key,
                    title,
                    description,
                    ..
                } => {
                    let this = cx.weak_entity();
                    let on = self.switches.get(index).copied().unwrap_or(false);
                    settings_layout::row(
                        *title,
                        Some((*description).into()),
                        Switch::new(*key, on.into()).tab_index(0isize).on_click(
                            move |state, _, cx| {
                                let on = *state == ToggleState::Selected;
                                this.update(cx, |this, cx| {
                                    if let Some(switch) = this.switches.get_mut(index) {
                                        *switch = on;
                                    }
                                    this.show_error = true;
                                    cx.notify();
                                })
                                .log_err();
                            },
                        ),
                    )
                }
                FieldKind::Choice {
                    key,
                    title,
                    description,
                    choices,
                } => {
                    let selection = self.selections.get(index).copied().unwrap_or(0);
                    let entries = choices
                        .iter()
                        .enumerate()
                        .map(|(choice_index, choice)| {
                            let this = cx.weak_entity();
                            DropdownEntry {
                                label: choice.clone().into(),
                                on_select: Rc::new(move |_, cx| {
                                    this.update(cx, |this, cx| {
                                        if let Some(selection) = this.selections.get_mut(index) {
                                            *selection = choice_index;
                                        }
                                        this.show_error = true;
                                        cx.notify();
                                    })
                                    .log_err();
                                }),
                            }
                        })
                        .collect();
                    settings_layout::row(
                        *title,
                        Some((*description).into()),
                        settings_layout::dropdown(
                            &format!("{}-{key}", self.spec.id),
                            choices.get(selection).cloned().unwrap_or_default(),
                            entries,
                            window,
                            cx,
                        ),
                    )
                }
                FieldKind::List {
                    key,
                    title,
                    description,
                    add_label,
                    columns,
                } => self.render_list(
                    index,
                    key,
                    title,
                    description,
                    add_label,
                    columns,
                    window,
                    cx,
                ),
            })
            .collect();
        settings_layout::group("Options", rows, cx)
    }
}

impl EventEmitter<DismissEvent> for OptionsDialog {}

impl ModalView for OptionsDialog {}

impl Focusable for OptionsDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.inputs
            .iter()
            .enumerate()
            .filter(|(index, _)| self.is_shown(*index, cx))
            .find_map(|(_, input)| input.as_ref())
            .or_else(|| self.lists.iter().find_map(ListState::first_input))
            .map(|input| input.read(cx).focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }
}

impl Render for OptionsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let values = self.values(cx);
        self.update_placeholders(&values, window, cx);
        self.update_filled_fields(&values, window, cx);
        let command = (self.spec.build)(&values);
        let can_run = command.is_ok();
        let error = command.as_ref().err().copied().filter(|_| self.show_error);
        let items = self.render_fields(window, cx);
        let items = self.render_preview(items, &command, cx);
        let items = self.content.render(items, cx);
        v_flex()
            .key_context("RailsOptionsDialog")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                this.content
                    .move_focus(&this.focus_handle, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.content
                    .move_focus(&this.focus_handle, false, window, cx);
            }))
            .elevation_3(cx)
            .w(settings_layout::dialog_width())
            .max_h(rems(44.))
            .child(
                Modal::new(self.spec.id, Some(self.content.scroll_handle()))
                    .header(
                        ModalHeader::new()
                            .headline(self.spec.title.clone())
                            .description(self.spec.description.clone())
                            .show_dismiss_button(true),
                    )
                    .children(items)
                    .footer(
                        ModalFooter::new()
                            .start_slot::<Label>(error.map(settings_layout::error_label))
                            .end_slot(
                                h_flex()
                                    .gap_1()
                                    .children(
                                        self.documentation
                                            .clone()
                                            .map(settings_layout::documentation_button),
                                    )
                                    .child(
                                        Button::new("run", self.spec.run_label)
                                            .style(ButtonStyle::Subtle)
                                            .disabled(!can_run)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.run(window, cx)
                                            })),
                                    ),
                            ),
                    ),
            )
    }
}

fn open(
    workspace: &mut Workspace,
    spec: OptionsSpec,
    project_root: PathBuf,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = cx.weak_entity();
    let documentation = command_documentation(spec.id);
    workspace.toggle_modal(window, cx, |window, cx| {
        OptionsDialog::new(
            workspace_handle,
            None,
            Some(project_root),
            documentation,
            spec,
            window,
            cx,
        )
    });
}

/// The guide that explains the command a dialog runs, by the dialog's id.
fn command_documentation(id: &str) -> Option<String> {
    let page = match id {
        "rails-server-options" => "command_line.html#bin-rails-server",
        "rails-runner-options" => "command_line.html#bin-rails-runner",
        "rails-test-options" | "rails-rspec-options" => "testing.html#running-tests",
        "rails-credentials-fetch" | "rails-credentials-edit" | "rails-credentials-show" => {
            "security.html#custom-credentials"
        }
        "rails-notes" => "command_line.html#bin-rails-notes",
        "rails-time-zones" => "command_line.html#bin-rails-time-zones-all",
        "rails-assets-clean" => "asset_pipeline.html",
        "rails-template-dependencies" => "caching_with_rails.html#dependencies",
        "rails-plugin-new" => "engines.html#generating-an-engine",
        "kamal-logs" | "kamal-exec" => {
            return Some("https://kamal-deploy.org/docs/commands/app/".to_string());
        }
        "kamal-secrets-fetch" | "kamal-secrets-extract" => {
            return Some("https://kamal-deploy.org/docs/commands/secrets/".to_string());
        }
        "bundle-outdated" => {
            return Some("https://bundler.io/man/bundle-outdated.1.html".to_string());
        }
        "bundle-update" => return Some("https://bundler.io/man/bundle-update.1.html".to_string()),
        "bundle-install" => {
            return Some("https://bundler.io/man/bundle-install.1.html".to_string());
        }
        "bundle-config-set" => {
            return Some("https://bundler.io/man/bundle-config.1.html".to_string());
        }
        _ => return None,
    };
    Some(settings_layout::guide_url(page))
}

fn insert_code(
    editor: &WeakEntity<Editor>,
    code: &str,
    facts: Option<&ProjectFacts>,
    window: &mut Window,
    cx: &mut App,
) {
    editor
        .update(cx, |editor, cx| {
            insert_declaration_with(editor, code, facts, window, cx);
            window.focus(&editor.focus_handle(cx), cx);
        })
        .log_err();
}

/// Inserts `code` on a line of its own: at the cursor when it's in the
/// class's body, otherwise in the class, after the declarations like it.
pub(crate) fn insert_declaration(
    editor: &mut Editor,
    code: &str,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    insert_declaration_with(editor, code, None, window, cx)
}

/// [`insert_declaration`], which also adds an empty private method for each
/// method the code names that neither the file nor, given `facts`, the
/// project or Rails defines.
pub(crate) fn insert_declaration_with(
    editor: &mut Editor,
    code: &str,
    facts: Option<&ProjectFacts>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        editor.insert(code, window, cx);
        return;
    };
    let display_snapshot = editor.display_snapshot(cx);
    let cursor_row = editor
        .selections
        .newest::<Point>(&display_snapshot)
        .head()
        .row;
    let snapshot = buffer.read(cx).snapshot();
    let text = snapshot.text();
    let lines = text.split('\n').collect::<Vec<_>>();
    let mut containers = Vec::new();
    let mut methods = Vec::new();
    for item in snapshot.outline(None).items {
        let rows =
            item.range.start.to_point(&snapshot).row..=item.range.end.to_point(&snapshot).row;
        let text = item.text.as_str();
        if text.starts_with("def ") {
            methods.push(rows);
        } else if (text.starts_with("class ") && !text.starts_with("class <<"))
            || text.starts_with("module ")
        {
            containers.push(rows);
        }
    }
    let classes = containers.clone();
    containers.extend(routes_block(&lines));
    let code = code.trim_end_matches('\n');
    let (code, placement) = match concern_target(&lines, &containers, cursor_row, code) {
        Some(ConcernTarget::Included(block)) => (
            code.to_string(),
            placement(&lines, cursor_row, &[block], &methods, code),
        ),
        Some(ConcernTarget::Module(module)) => {
            let wrapped = included_block(code);
            // Past the module's end, so the block goes after its declarations
            // rather than wherever the cursor is.
            let placement = placement(&lines, *module.end() + 1, &[module], &methods, &wrapped);
            (wrapped, placement)
        }
        None => (
            code.to_string(),
            placement(&lines, cursor_row, &containers, &methods, code),
        ),
    };
    let code = code.as_str();
    let line_count = lines.len() as u32;
    let row = placement.row;

    let mut defined = project_facts::defined_methods(&text);
    defined.extend(project_facts::defined_methods(code));
    let missing = referenced_methods(code)
        .into_iter()
        .filter(|method| !defined.contains(method) && !is_provided(method, facts))
        .map(|method| method_definition(code, method))
        .collect::<Vec<_>>();
    let private_methods = classes
        .iter()
        .filter(|class| class.contains(&row) && row > *class.start())
        .max_by_key(|class| *class.start())
        .filter(|_| !missing.is_empty())
        .map(|class| private_methods(&lines, class.clone(), &missing));

    let end_of_line = |row: u32| Point::new(row, snapshot.line_len(row));
    // The code goes in as new lines, each edit starting with a line break at
    // the end of the line above, because the editor's autoindent only indents
    // new lines: code written onto an existing blank line keeps its column.
    let blank_before = if placement.blank_before { "\n" } else { "" };
    let (code_edit, first_code_row) = if row == 0 {
        let start = Point::zero();
        let line_end = if placement.replace_line {
            end_of_line(0)
        } else {
            start
        };
        let line_break = if placement.replace_line { "" } else { "\n" };
        ((start..line_end, format!("{code}{line_break}")), 0)
    } else if placement.replace_line {
        (
            (end_of_line(row - 1)..end_of_line(row), format!("\n{code}")),
            row,
        )
    } else if row >= line_count {
        let end = snapshot.max_point();
        (
            (end..end, format!("\n{blank_before}{code}")),
            end.row + 1 + u32::from(placement.blank_before),
        )
    } else {
        let blank_after = if placement.blank_after { "\n" } else { "" };
        let start = end_of_line(row - 1);
        (
            (start..start, format!("\n{blank_before}{code}{blank_after}")),
            row + u32::from(placement.blank_before),
        )
    };
    let mut target = Point::new(first_code_row + code.matches('\n').count() as u32, 0);
    let methods_edit = private_methods.map(|(methods_row, methods_text)| {
        let start = end_of_line(methods_row.saturating_sub(1));
        let text = format!(
            "\n{}",
            methods_text.strip_suffix('\n').unwrap_or(&methods_text)
        );
        (methods_row, start, text)
    });

    editor.transact(window, cx, |editor, window, cx| {
        // Block indentation indents each edit's first line as the language
        // suggests and keeps the lines after it where they are relative to it.
        let edit = |editor: &mut Editor,
                    edit: (std::ops::Range<Point>, String),
                    cx: &mut Context<Editor>| {
            editor.edit_with_block_indent([edit], Vec::new(), cx);
        };
        // Each piece goes in at the same point, the last first, so a blank
        // line between them isn't inside a block and gets no indentation.
        let insert_pieces =
            |editor: &mut Editor, start: Point, text: &str, cx: &mut Context<Editor>| {
                for piece in split_at_blank_lines(text).into_iter().rev() {
                    edit(editor, (start..start, piece), cx);
                }
            };
        match methods_edit {
            // Edits go from the bottom up so each one's rows still hold.
            Some((methods_row, start, text)) if methods_row >= row => {
                insert_pieces(editor, start, &text, cx);
                edit(editor, code_edit, cx);
            }
            Some((_, start, text)) => {
                target.row += text.matches('\n').count() as u32;
                edit(editor, code_edit, cx);
                insert_pieces(editor, start, &text, cx);
            }
            None => edit(editor, code_edit, cx),
        }
        // The end of the line as it is now: indentation the editor adds to it
        // later goes in before the cursor and moves it along.
        target.column = buffer.read(cx).snapshot().line_len(target.row);
        editor.change_selections(SelectionEffects::default(), window, cx, |selections| {
            selections.select_ranges([target..target])
        });
    });
}

/// `text` split before each line that follows a blank line, so the pieces
/// joined again give back `text`.
fn split_at_blank_lines(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut current = String::new();
    let mut after_blank_line = false;
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            if !line.is_empty() && after_blank_line && !current.trim().is_empty() {
                pieces.push(std::mem::take(&mut current));
            }
            current.push('\n');
        }
        current.push_str(line);
        after_blank_line = line.is_empty();
    }
    pieces.push(current);
    pieces
}

/// The definition to add for `method`, which `code` names, unindented: empty,
/// except that an around callback must yield to run what it wraps, and a
/// custom validation adds an error. Rails calls a `reject_if:` method with
/// the nested attributes.
fn method_definition(code: &str, method: String) -> String {
    let symbol = format!(":{method}");
    let names_method = |line: &str| {
        line.split(|character: char| character == ',' || character.is_whitespace())
            .any(|word| word == symbol)
    };
    let called_by = |calls: &dyn Fn(&str) -> bool| {
        code.lines().any(|line| {
            let line = line.trim();
            calls(first_word(line)) && names_method(line)
        })
    };
    let signature = if code.contains(&format!("reject_if: {symbol}")) {
        format!("{method}(attributes)")
    } else {
        method
    };
    let body =
        if called_by(&|call| call.starts_with("around_") || call.starts_with("prepend_around_")) {
            "  yield\n"
        } else if called_by(&|call| call == "validate") {
            "  errors.add(:base, :invalid)\n"
        } else {
            ""
        };
    format!("def {signature}\n{body}end")
}

/// The first words of the code that stays in a concern's module rather than
/// going in its `included do` block: what defines the module's own methods
/// and constants, or includes other modules, which a concern does itself.
const CONCERN_MODULE_CALLS: &[&str] = &[
    "include",
    "extend",
    "prepend",
    "included",
    "class_methods",
    "prepended",
    "def",
    "private",
    "protected",
    "public",
    "module_function",
    "private_constant",
    "attr_accessor",
    "attr_reader",
    "attr_writer",
    "alias_method",
    "delegate",
    "delegate_missing_to",
    "deprecate",
    "mattr_accessor",
    "mattr_reader",
    "mattr_writer",
    "cattr_accessor",
    "cattr_reader",
    "cattr_writer",
    "thread_mattr_accessor",
    "thread_cattr_accessor",
];

/// Where code that runs in the including class goes in a module that
/// extends ActiveSupport::Concern.
#[derive(Debug, PartialEq)]
enum ConcernTarget {
    /// The rows of its `included do` block.
    Included(std::ops::RangeInclusive<u32>),
    /// The rows of the module, which has no `included do` block yet.
    Module(std::ops::RangeInclusive<u32>),
}

/// Where `code` goes when the file's code is a concern and `code` must run
/// in the class that includes it, such as `has_many` or `validates`; `None`
/// otherwise.
fn concern_target(
    lines: &[&str],
    containers: &[std::ops::RangeInclusive<u32>],
    cursor_row: u32,
    code: &str,
) -> Option<ConcernTarget> {
    if CONCERN_MODULE_CALLS.contains(&first_word(code)) {
        return None;
    }
    let line = |row: u32| lines.get(row as usize).copied().unwrap_or("");
    let body_indent = |container: &std::ops::RangeInclusive<u32>| {
        (container.start() + 1..*container.end())
            .find(|row| !line(*row).trim().is_empty())
            .map(|row| indentation(line(row)))
    };
    let concern = containers
        .iter()
        .filter(|container| first_word(line(*container.start())) == "module")
        .filter(|container| {
            let indent = body_indent(container);
            (container.start() + 1..*container.end()).any(|row| {
                line(row).trim() == "extend ActiveSupport::Concern"
                    && Some(indentation(line(row))) == indent
            })
        })
        .max_by_key(|container| (container.contains(&cursor_row), *container.start()))?;
    let indent = body_indent(concern)?;
    let start = (concern.start() + 1..*concern.end())
        .find(|row| line(*row).trim() == "included do" && indentation(line(*row)) == indent);
    let Some(start) = start else {
        return Some(ConcernTarget::Module(concern.clone()));
    };
    let end = (start + 1..*concern.end())
        .find(|row| line(*row).trim() == "end" && indentation(line(*row)) == indent)?;
    Some(ConcernTarget::Included(start..=end))
}

/// `code` inside a new `included do` block.
fn included_block(code: &str) -> String {
    let body = code
        .lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("  {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("included do\n{body}\nend")
}

/// The methods `code` names that its class must define: those a callback, a
/// custom validation, a layout or `periodically` calls, and those of its
/// `if:`, `unless:`, `with:`, `by:`, `block:`, `reject_if:` and collection
/// callback options.
fn referenced_methods(code: &str) -> Vec<String> {
    let symbol = |text: &str| -> Option<String> {
        let name = text.trim().strip_prefix(':')?;
        let body = name.trim_end_matches(['?', '!']);
        let is_name = !body.is_empty()
            && body
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_lowercase() || character == '_')
            && body
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
            && name.len() - body.len() <= 1;
        is_name.then(|| name.to_string())
    };
    let mut methods = Vec::new();
    for line in code.lines() {
        let line = line.trim();
        let call = first_word(line);
        let calls_methods = ((call.starts_with("before_")
            || call.starts_with("after_")
            || call.starts_with("around_"))
            && call
                .chars()
                .all(|character| character.is_ascii_lowercase() || character == '_'))
            || matches!(call, "validate" | "layout" | "periodically");
        if calls_methods {
            let arguments = line[call.len()..].trim_start().trim_start_matches('(');
            for argument in arguments.split(',') {
                let argument = argument.trim();
                let is_option = argument
                    .split_once(':')
                    .is_some_and(|(key, _)| !key.is_empty() && !key.contains(' '));
                if is_option {
                    break;
                }
                methods.extend(symbol(argument));
            }
        }
        for key in [
            "if",
            "unless",
            "with",
            "by",
            "block",
            "reject_if",
            "before_add",
            "after_add",
            "before_remove",
            "after_remove",
        ] {
            let option = format!("{key}: ");
            for (index, _) in line.match_indices(&option) {
                let starts_word = line[..index]
                    .chars()
                    .next_back()
                    .is_none_or(|character| !(character.is_alphanumeric() || character == '_'));
                if !starts_word {
                    continue;
                }
                let value = &line[index + option.len()..];
                if let Some(list) = value.strip_prefix('[') {
                    let list = list.split(']').next().unwrap_or_default();
                    methods.extend(list.split(',').filter_map(symbol));
                } else {
                    methods.extend(
                        value
                            .split(|character: char| character == ',' || character == ')')
                            .next()
                            .and_then(symbol),
                    );
                }
            }
        }
    }
    let mut unique = Vec::new();
    // Rails' own `reject_if: :all_blank`.
    methods.retain(|method| method != "all_blank");
    for method in methods {
        if !unique.contains(&method) {
            unique.push(method);
        }
    }
    unique
}

/// Whether Rails or the project already defines the method `name`, so an
/// empty one would hide it.
fn is_provided(name: &str, facts: Option<&ProjectFacts>) -> bool {
    const RAILS_METHODS: &[&str] = &[
        "new_record?",
        "persisted?",
        "destroyed?",
        "changed?",
        "valid?",
        "invalid?",
        "blank?",
        "present?",
        "frozen?",
        "readonly?",
        "previously_new_record?",
        "has_changes_to_save?",
        "saved_changes?",
        "marked_for_destruction?",
    ];
    RAILS_METHODS.contains(&name)
        || name.ends_with("_changed?")
        || name.starts_with("saved_change_to_")
        || name.starts_with("will_save_change_to_")
        // Devise's, which come from a gem rather than the project.
        || (name.starts_with("authenticate_") && name.ends_with('!'))
        || facts.is_some_and(|facts| facts.provides_method(name))
}

/// Where the definitions `methods` go in the class at `class`, and their
/// text, unindented, to insert at the start of that row: under its `private`,
/// which is added when it has none.
fn private_methods(
    lines: &[&str],
    class: std::ops::RangeInclusive<u32>,
    methods: &[String],
) -> (u32, String) {
    let start = *class.start();
    let end = *class.end();
    let line = |row: u32| lines.get(row as usize).copied().unwrap_or("");
    let is_blank = |row: u32| line(row).trim().is_empty();
    let body_indent = (start + 1..end)
        .find(|row| !is_blank(*row))
        .map(|row| indentation(line(row)))
        .unwrap_or(indentation(line(start)) + 2);
    let at_body_level =
        |row: u32, word: &str| line(row).trim() == word && indentation(line(row)) == body_indent;
    let private_row = (start + 1..end).find(|row| at_body_level(*row, "private"));
    let row = private_row
        .and_then(|private_row| {
            (private_row + 1..end)
                .find(|row| at_body_level(*row, "public") || at_body_level(*row, "protected"))
        })
        .unwrap_or(end);
    let after_blank_line = row == 0 || is_blank(row - 1) || row - 1 == start;
    let mut text = String::new();
    if private_row.is_none() {
        if !after_blank_line {
            text.push('\n');
        }
        text.push_str("private\n");
    }
    for (index, method) in methods.iter().enumerate() {
        if index > 0 || private_row.is_none() || !after_blank_line {
            text.push('\n');
        }
        text.push_str(method);
        text.push('\n');
    }
    if row != end {
        text.push('\n');
    }
    (row, text)
}

/// Where [`insert_declaration`] puts code: at the start of `row`, on an
/// empty line made for it, or on `row` itself when that line is blank.
#[derive(Debug, PartialEq)]
struct Placement {
    row: u32,
    replace_line: bool,
    blank_before: bool,
    blank_after: bool,
}

impl Placement {
    fn before(row: u32) -> Self {
        Self {
            row,
            replace_line: false,
            blank_before: false,
            blank_after: false,
        }
    }
}

/// The rows of the routes file's `routes.draw do` block, which declarations
/// in `config/routes.rb` go in as they go in a class.
fn routes_block(lines: &[&str]) -> Option<std::ops::RangeInclusive<u32>> {
    let start = lines
        .iter()
        .position(|line| line.trim_end().ends_with(".routes.draw do"))?;
    let indent = indentation(lines.get(start)?);
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| line.trim() == "end" && indentation(line) == indent)?
        .0;
    Some(start as u32..=end as u32)
}

fn indentation(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn first_word(line: &str) -> &str {
    line.trim_start()
        .split(|character: char| character.is_whitespace() || character == '(')
        .next()
        .unwrap_or("")
}

/// Where `code` goes given the cursor's row, the rows of the file's classes,
/// modules or routes block (`containers`) and of its methods.
fn placement(
    lines: &[&str],
    cursor_row: u32,
    containers: &[std::ops::RangeInclusive<u32>],
    methods: &[std::ops::RangeInclusive<u32>],
    code: &str,
) -> Placement {
    let is_blank = |row: u32| {
        lines
            .get(row as usize)
            .is_none_or(|line| line.trim().is_empty())
    };
    let at_cursor = || {
        if is_blank(cursor_row) {
            Placement {
                replace_line: true,
                ..Placement::before(cursor_row)
            }
        } else {
            Placement::before(cursor_row + 1)
        }
    };
    if containers.is_empty() {
        return at_cursor();
    }
    let enclosing = containers
        .iter()
        .filter(|container| container.contains(&cursor_row))
        .max_by_key(|container| *container.start());
    let in_method = methods.iter().any(|method| method.contains(&cursor_row));
    let container = match enclosing {
        Some(container) if !in_method => {
            return if cursor_row == *container.end() {
                Placement::before(cursor_row)
            } else {
                at_cursor()
            };
        }
        Some(container) => container,
        // Outside every class, the one nested deepest, which is the class in
        // `module Admin; class UsersController`.
        None => containers
            .iter()
            .max_by_key(|container| {
                let depth = containers
                    .iter()
                    .filter(|other| {
                        other.start() < container.start() && other.end() >= container.end()
                    })
                    .count();
                (depth, std::cmp::Reverse(*container.start()))
            })
            .unwrap_or(&containers[0]),
    };
    let start = *container.start();
    let end = *container.end();
    let line = |row: u32| lines.get(row as usize).copied().unwrap_or("");
    let Some(body_indent) = (start + 1..end)
        .find(|row| !is_blank(*row))
        .map(|row| indentation(line(row)))
    else {
        return Placement::before(end);
    };
    let in_any_method = |row: u32| methods.iter().any(|method| method.contains(&row));
    let at_body_level = |row: u32| !is_blank(row) && indentation(line(row)) == body_indent;
    let declarations_end = (start + 1..end)
        .find(|row| {
            let word = first_word(line(*row));
            at_body_level(*row)
                && (word == "def"
                    || (matches!(word, "private" | "protected" | "public")
                        && line(*row).trim() == word))
        })
        .unwrap_or(end);
    // A declaration's own lines: those indented further, and the `end` or
    // closing bracket of a block it opens.
    let statement_end = |row: u32| {
        let mut last = row;
        for next in row + 1..end {
            let indent = indentation(line(next));
            let closes =
                indent == body_indent && matches!(line(next).trim(), "end" | "}" | ")" | "]");
            if is_blank(next) || !(indent > body_indent || closes) {
                break;
            }
            last = next;
        }
        last
    };
    let declarations = (start + 1..declarations_end)
        .filter(|row| at_body_level(*row) && !in_any_method(*row))
        .collect::<Vec<_>>();
    let keyword = first_word(code);
    if let Some(row) = declarations
        .iter()
        .rev()
        .find(|row| first_word(line(**row)) == keyword)
    {
        return Placement::before(statement_end(*row) + 1);
    }
    let after = match declarations.last() {
        Some(row) => statement_end(*row) + 1,
        None => start + 1,
    };
    Placement {
        row: after,
        replace_line: false,
        blank_before: !declarations.is_empty(),
        blank_after: after != end && !is_blank(after),
    }
}

/// Opens the dialog `spec` builds for code to insert in the active editor, or
/// inserts the code right away when it has nothing to ask.
pub(crate) fn open_insert(
    workspace: &mut Workspace,
    spec: OptionsSpec,
    documentation: String,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace.active_item_as::<Editor>(cx) else {
        workspace.show_error("Open a file to insert code into.".to_string(), cx);
        return;
    };
    let editor = editor.downgrade();
    if spec.fields.is_empty() {
        match (spec.build)(&OptionValues::default()) {
            Ok(DialogCommand::Insert(code)) => insert_code(&editor, &code, None, window, cx),
            Ok(_) => {}
            Err(error) => workspace.show_error(error.to_string(), cx),
        }
        return;
    }
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        OptionsDialog::new(
            workspace_handle,
            Some(editor),
            None,
            Some(documentation),
            spec,
            window,
            cx,
        )
    });
}

/// Opens the dialog `spec` builds for code that `insert` writes, or hands the
/// code over right away when the dialog has nothing to ask.
pub(crate) fn open_insert_with(
    workspace: &mut Workspace,
    spec: OptionsSpec,
    documentation: String,
    insert: InsertHandler,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_handled(workspace, spec, documentation, insert, true, window, cx);
}

/// Opens the dialog `spec` builds for values that `insert` writes, without
/// showing what it builds, which isn't code to read.
pub(crate) fn open_without_preview(
    workspace: &mut Workspace,
    spec: OptionsSpec,
    documentation: String,
    insert: InsertHandler,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_handled(workspace, spec, documentation, insert, false, window, cx);
}

/// Like [`open_without_preview`], with fields that offer what the project at
/// `project_root` holds, such as its jobs or databases.
pub(crate) fn open_without_preview_in_project(
    workspace: &mut Workspace,
    spec: OptionsSpec,
    documentation: String,
    insert: InsertHandler,
    project_root: PathBuf,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        let mut dialog = OptionsDialog::new(
            workspace_handle,
            None,
            Some(project_root),
            Some(documentation),
            spec,
            window,
            cx,
        );
        dialog.insert_with = Some(insert);
        dialog.show_preview = false;
        dialog
    });
}

fn open_handled(
    workspace: &mut Workspace,
    spec: OptionsSpec,
    documentation: String,
    insert: InsertHandler,
    show_preview: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if spec.fields.is_empty() {
        match (spec.build)(&OptionValues::default()) {
            Ok(DialogCommand::Insert(code)) => insert(code, window, cx),
            Ok(_) => {}
            Err(error) => workspace.show_error(error.to_string(), cx),
        }
        return;
    }
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        let mut dialog = OptionsDialog::new(
            workspace_handle,
            None,
            None,
            Some(documentation),
            spec,
            window,
            cx,
        );
        dialog.insert_with = Some(insert);
        dialog.show_preview = show_preview;
        dialog
    });
}

/// Opens the dialog `spec` builds, in a Rails project.
fn open_in_project(
    workspace: &mut Workspace,
    spec: fn() -> OptionsSpec,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    with_rails_project_root(
        workspace,
        window,
        cx,
        move |workspace, project_root, window, cx| {
            open(workspace, spec(), project_root, window, cx)
        },
    );
}

fn split_words(text: &str) -> Vec<String> {
    shlex::split(text).unwrap_or_else(|| text.split_whitespace().map(str::to_string).collect())
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|character| character.is_ascii_digit())
}

/// A typed number, or none when the field is empty.
fn number<'text>(
    text: &'text str,
    error: &'static str,
) -> Result<Option<&'text str>, &'static str> {
    match text {
        "" => Ok(None),
        text if is_number(text) => Ok(Some(text)),
        _ => Err(error),
    }
}

fn server_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let mut arguments = vec!["server".to_string()];
    if let Some(port) = number(
        values.text("port"),
        "Port takes a whole number, such as 3001.",
    )? {
        arguments.push(format!("--port={port}"));
    }
    if values.choice("binding") == OTHER_DEVICES {
        arguments.push("--binding=0.0.0.0".to_string());
    }
    let environment = values.text("environment");
    if !environment.is_empty() {
        arguments.push(format!("--environment={environment}"));
    }
    // The server runs in its own terminal tab, like Run Project.
    Ok(DialogCommand::RailsInteractive {
        arguments,
        new_terminal: false,
    })
}

const OTHER_DEVICES: &str = "This computer and other devices";

/// The environments every Rails app has, offered before one's own.
const ENVIRONMENTS: &[&str] = &["development", "test", "production"];

fn server_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-server-options",
        title: "Start Server".into(),
        description: "Starts the app's server, with bin/rails server.".into(),
        run_label: "Start",
        fields: vec![
            OptionField::text(
                "port",
                "Port",
                "The port to listen on. Leave empty for 3000.",
                "3000",
            ),
            OptionField::choice(
                "binding",
                "Reachable from",
                "Other devices on the network, such as a phone, need the second.",
                vec!["This computer".to_string(), OTHER_DEVICES.to_string()],
            ),
            OptionField::text(
                "environment",
                "Environment",
                "The environment the app runs in. Leave empty for development.",
                "development",
            )
            .suggest(Source::Fixed(ENVIRONMENTS), false),
        ],
        build: Rc::new(server_command),
    }
}

fn run_code_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let code = values.text("code");
    if code.is_empty() {
        return Err("Enter the code to run.");
    }
    // The code is one argument, so `runner` gets it as typed.
    Ok(DialogCommand::Rails(vec![
        "runner".to_string(),
        code.to_string(),
    ]))
}

fn run_code_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-runner-options",
        title: "Run Code".into(),
        description: "Runs Ruby code with the app loaded, with bin/rails runner.".into(),
        run_label: "Run",
        fields: vec![OptionField::text(
            "code",
            "Code",
            "The Ruby code to run.",
            "puts User.count",
        )],
        build: Rc::new(run_code_command),
    }
}

fn test_command(
    framework: TestFramework,
    values: &OptionValues,
) -> Result<DialogCommand, &'static str> {
    let paths = split_words(values.text("paths"));
    let name = values.text("name");
    let seed = number(
        values.text("seed"),
        "Seed takes a whole number, such as 12345.",
    )?;
    match framework {
        TestFramework::Minitest => {
            let mut arguments = vec!["test".to_string()];
            arguments.extend(paths);
            if !name.is_empty() {
                arguments.push(format!("--name={name}"));
            }
            if let Some(seed) = seed {
                arguments.push(format!("--seed={seed}"));
            }
            if values.switch("fail_fast") {
                arguments.push("--fail-fast".to_string());
            }
            if values.switch("verbose") {
                arguments.push("--verbose".to_string());
            }
            Ok(DialogCommand::Rails(arguments))
        }
        TestFramework::Rspec => {
            let mut arguments = vec!["exec".to_string(), "rspec".to_string()];
            arguments.extend(paths);
            if !name.is_empty() {
                arguments.push(format!("--example={name}"));
            }
            if let Some(seed) = seed {
                arguments.push(format!("--seed={seed}"));
            }
            if values.switch("fail_fast") {
                arguments.push("--fail-fast".to_string());
            }
            if values.switch("verbose") {
                arguments.push("--format=documentation".to_string());
            }
            Ok(DialogCommand::Bundle(arguments))
        }
    }
}

fn test_spec(framework: TestFramework) -> OptionsSpec {
    let (id, description, paths_description, paths_placeholder) = match framework {
        TestFramework::Minitest => (
            "rails-test-options",
            "Runs the tests, with bin/rails test.",
            "Folders or files to run. A file with :line, such as \
             test/models/user_test.rb:12, runs one test. Leave empty for all.",
            "All tests",
        ),
        TestFramework::Rspec => (
            "rails-rspec-options",
            "Runs the specs, with bundle exec rspec.",
            "Folders or files to run. A file with :line, such as \
             spec/models/user_spec.rb:12, runs one example. Leave empty for all.",
            "All specs",
        ),
    };
    let paths = OptionField::text("paths", "Paths", paths_description, paths_placeholder);
    let paths = match framework {
        TestFramework::Minitest => paths.suggest(Source::TestPaths, true),
        TestFramework::Rspec => paths,
    };
    OptionsSpec {
        id,
        title: "Run Tests".into(),
        description: description.into(),
        run_label: "Run",
        fields: vec![
            paths,
            OptionField::text(
                "name",
                "Name",
                "Only the tests with this name, or matching this /pattern/. Leave empty \
                 for all.",
                "/valid/",
            ),
            OptionField::text(
                "seed",
                "Seed",
                "The seed a run printed, to run the tests in its order again. Leave empty \
                 for a random order.",
                "12345",
            ),
            OptionField::switch(
                "fail_fast",
                "Stop at first failure",
                "Stop the run when a test fails or errors.",
                false,
            ),
            OptionField::switch(
                "verbose",
                "Verbose",
                "Print each test's name as it runs.",
                false,
            ),
        ],
        build: Rc::new(move |values| test_command(framework, values)),
    }
}

/// `--environment` for the credentials of `environment`, or nothing for the
/// shared ones in config/credentials.yml.enc.
fn credentials_environment(values: &OptionValues) -> Vec<String> {
    let environment = values.text("environment");
    if environment.is_empty() {
        Vec::new()
    } else {
        vec!["--environment".to_string(), environment.to_string()]
    }
}

fn credentials_environment_field() -> OptionField {
    OptionField::text(
        "environment",
        "Environment",
        "The environment whose own credentials, in config/credentials, to use. Leave empty \
         for the shared ones in config/credentials.yml.enc.",
        "Shared",
    )
    .suggest(Source::Fixed(ENVIRONMENTS), false)
}

fn credentials_fetch_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let key = values.text("key");
    if key.is_empty() {
        return Err("Enter the key.");
    }
    let mut arguments = vec!["credentials:fetch".to_string(), key.to_string()];
    arguments.extend(credentials_environment(values));
    Ok(DialogCommand::Rails(arguments))
}

fn credentials_fetch_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-credentials-fetch",
        title: "Fetch Credential".into(),
        description: "Prints one value from the credentials, with bin/rails credentials:fetch."
            .into(),
        run_label: "Fetch",
        fields: vec![
            OptionField::text(
                "key",
                "Key",
                "The value's key, with dots between nested keys.",
                "aws.access_key_id",
            ),
            credentials_environment_field(),
        ],
        build: Rc::new(credentials_fetch_command),
    }
}

fn credentials_show_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-credentials-show",
        title: "Show Credentials".into(),
        description: "Prints the decrypted credentials, with bin/rails credentials:show.".into(),
        run_label: "Show",
        fields: vec![credentials_environment_field()],
        build: Rc::new(|values| {
            let mut arguments = vec!["credentials:show".to_string()];
            arguments.extend(credentials_environment(values));
            Ok(DialogCommand::Rails(arguments))
        }),
    }
}

fn credentials_edit_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-credentials-edit",
        title: "Edit Credentials".into(),
        description: "Opens the decrypted credentials in a tab, with bin/rails \
                      credentials:edit. Close the tab to encrypt them again."
            .into(),
        run_label: "Edit",
        fields: vec![credentials_environment_field()],
        build: Rc::new(|values| {
            let mut arguments = vec!["credentials:edit".to_string()];
            arguments.extend(credentials_environment(values));
            Ok(DialogCommand::RailsInteractive {
                arguments,
                new_terminal: true,
            })
        }),
    }
}

fn notes_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let mut arguments = vec!["notes".to_string()];
    let annotations = values.text("annotations");
    if !annotations.is_empty() {
        arguments.push("--annotations".to_string());
        arguments.extend(annotations.split_whitespace().map(str::to_string));
    }
    Ok(DialogCommand::Rails(arguments))
}

fn notes_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-notes",
        title: "List Notes".into(),
        description: "Lists the annotated comments in the code, with bin/rails notes.".into(),
        run_label: "List",
        fields: vec![
            OptionField::text(
                "annotations",
                "Annotations",
                "The tags to list, or one of your own. Leave empty for TODO, FIXME and OPTIMIZE.",
                "TODO, FIXME and OPTIMIZE",
            )
            .suggest(
                Source::Fixed(&["TODO", "FIXME", "OPTIMIZE", "HACK", "REVIEW", "NOTE"]),
                true,
            ),
        ],
        build: Rc::new(notes_command),
    }
}

fn time_zones_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let filter = values.text("filter");
    Ok(DialogCommand::Rails(vec![if filter.is_empty() {
        "time:zones".to_string()
    } else {
        format!("time:zones[{filter}]")
    }]))
}

fn time_zones_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-time-zones",
        title: "List Time Zones".into(),
        description: "Lists the time zone names Rails knows, with bin/rails time:zones.".into(),
        run_label: "List",
        fields: vec![OptionField::text(
            "filter",
            "Filter",
            "A country code or UTC offset. Leave empty for every zone.",
            "US",
        )],
        build: Rc::new(time_zones_command),
    }
}

fn assets_clean_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let keep = number(
        values.text("keep"),
        "Versions to keep takes a whole number, such as 2.",
    )?;
    Ok(DialogCommand::Rails(vec![match keep {
        Some(keep) => format!("assets:clean[{keep}]"),
        None => "assets:clean".to_string(),
    }]))
}

fn assets_clean_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-assets-clean",
        title: "Clean Assets".into(),
        description: "Removes old compiled assets, with bin/rails assets:clean.".into(),
        run_label: "Clean",
        fields: vec![OptionField::text(
            "keep",
            "Versions to keep",
            "How many old versions of each asset to keep. Leave empty to keep 2.",
            "2",
        )],
        build: Rc::new(assets_clean_command),
    }
}

fn template_dependencies_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let template = values.text("template");
    if template.is_empty() {
        return Err("Pick the template.");
    }
    let task = if values.switch("nested") {
        "cache_digests:nested_dependencies"
    } else {
        "cache_digests:dependencies"
    };
    Ok(DialogCommand::Rails(vec![
        task.to_string(),
        format!("TEMPLATE={template}"),
    ]))
}

fn template_dependencies_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-template-dependencies",
        title: "List Template Dependencies".into(),
        description: "Lists the templates a template renders, which its cache key depends on, \
                      with bin/rails cache_digests:dependencies."
            .into(),
        run_label: "List",
        fields: vec![
            OptionField::text(
                "template",
                "Template",
                "A template in app/views.",
                "posts/show",
            )
            .select(Source::Templates, false),
            OptionField::switch(
                "nested",
                "Nested",
                "Also list what those templates render, all the way down.",
                false,
            ),
        ],
        build: Rc::new(template_dependencies_command),
    }
}

fn kamal_logs_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let mut arguments = vec!["app".to_string(), "logs".to_string()];
    if let Some(lines) = number(
        values.text("lines"),
        "Lines takes a whole number, such as 100.",
    )? {
        arguments.push(format!("--lines={lines}"));
    }
    let search = values.text("search");
    if !search.is_empty() {
        arguments.push(format!("--grep={search}"));
    }
    let since = match values.choice("since_kind") {
        "Last 10 minutes" => "10m",
        "Last hour" => "1h",
        "Last day" => "24h",
        "Custom" => values.text("since"),
        _ => "",
    };
    if !since.is_empty() {
        arguments.push(format!("--since={since}"));
    }
    if values.switch("follow") {
        arguments.push("-f".to_string());
    }
    Ok(DialogCommand::Kamal(arguments))
}

fn kamal_logs_spec() -> OptionsSpec {
    OptionsSpec {
        id: "kamal-logs",
        title: "Show App Logs".into(),
        description: "Shows the app's logs from the servers, with bin/kamal app logs.".into(),
        run_label: "Show",
        fields: vec![
            OptionField::text(
                "lines",
                "Lines",
                "How many lines to show from each server.",
                "100",
            ),
            OptionField::text(
                "search",
                "Search",
                "Only the lines that match, such as a request id.",
                "ERROR",
            ),
            OptionField::choice(
                "since_kind",
                "Since",
                "Only the lines from this far back.",
                [
                    "Any time",
                    "Last 10 minutes",
                    "Last hour",
                    "Last day",
                    "Custom",
                ]
                .map(str::to_string)
                .to_vec(),
            ),
            OptionField::text(
                "since",
                "Since when",
                "A while back, such as 42m or 3h, or a time, such as 2026-01-02T13:00.",
                "42m",
            )
            .shown_when("since_kind", &["Custom"]),
            OptionField::switch(
                "follow",
                "Follow",
                "Keep showing new lines from the primary server.",
                true,
            ),
        ],
        build: Rc::new(kamal_logs_command),
    }
}

fn kamal_exec_command(
    accessory: Option<&str>,
    values: &OptionValues,
) -> Result<DialogCommand, &'static str> {
    let command = values.text("command");
    if command.is_empty() {
        return Err("Enter the command.");
    }
    let mut arguments = match accessory {
        Some(accessory) => vec![
            "accessory".to_string(),
            "exec".to_string(),
            accessory.to_string(),
        ],
        None => vec!["app".to_string(), "exec".to_string()],
    };
    if values.switch("interactive") {
        arguments.push("--interactive".to_string());
    }
    if values.switch("reuse") {
        arguments.push("--reuse".to_string());
    }
    arguments.push(command.to_string());
    Ok(DialogCommand::Kamal(arguments))
}

fn kamal_exec_spec(accessory: Option<String>) -> OptionsSpec {
    let (title, description) = match &accessory {
        Some(accessory) => (
            format!("Run in {accessory}"),
            format!("Runs a command in the {accessory} accessory, with bin/kamal accessory exec."),
        ),
        None => (
            "Run in App Container".to_string(),
            "Runs a command in the app container, with bin/kamal app exec.".to_string(),
        ),
    };
    OptionsSpec {
        id: "kamal-exec",
        title: title.into(),
        description: description.into(),
        run_label: "Run",
        fields: vec![
            OptionField::text(
                "command",
                "Command",
                "The command to run.",
                "bin/rails db:seed",
            ),
            OptionField::switch(
                "interactive",
                "Interactive",
                "Run it over SSH so you can answer it, as a console or shell needs.",
                true,
            ),
            OptionField::switch(
                "reuse",
                "Use the running container",
                "Run it in the container that's running instead of a new one.",
                true,
            ),
        ],
        build: Rc::new(move |values| kamal_exec_command(accessory.as_deref(), values)),
    }
}

fn bundle_outdated_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let mut arguments = vec!["outdated".to_string()];
    match values.choice("level") {
        "Major" => arguments.push("--filter-major".to_string()),
        "Minor" => arguments.push("--filter-minor".to_string()),
        "Patch" => arguments.push("--filter-patch".to_string()),
        _ => {}
    }
    if values.switch("only_explicit") {
        arguments.push("--only-explicit".to_string());
    }
    Ok(DialogCommand::Bundle(arguments))
}

fn bundle_outdated_spec() -> OptionsSpec {
    OptionsSpec {
        id: "bundle-outdated",
        title: "List Outdated Gems".into(),
        description: "Lists the gems that have newer versions, with bundle outdated.".into(),
        run_label: "List",
        fields: vec![
            OptionField::choice(
                "level",
                "Updates",
                "Only the gems whose newest version is this kind of update.",
                ["Any", "Major", "Minor", "Patch"]
                    .map(str::to_string)
                    .to_vec(),
            ),
            OptionField::switch(
                "only_explicit",
                "Only Gemfile gems",
                "Leave out the gems only other gems depend on.",
                false,
            ),
        ],
        build: Rc::new(bundle_outdated_command),
    }
}

fn bundle_update_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let mut arguments = vec!["update".to_string()];
    let gems = split_words(values.text("gems"));
    if gems.is_empty() {
        arguments.push("--all".to_string());
    } else {
        arguments.extend(gems);
    }
    let level = match values.choice("level") {
        "Patch" => Some("--patch"),
        "Minor" => Some("--minor"),
        "Major" => Some("--major"),
        _ => None,
    };
    if let Some(level) = level {
        // Without --strict, Bundler only prefers the level and can go past it.
        arguments.extend([level.to_string(), "--strict".to_string()]);
    }
    if values.switch("conservative") {
        arguments.push("--conservative".to_string());
    }
    Ok(DialogCommand::Bundle(arguments))
}

fn bundle_update_spec() -> OptionsSpec {
    OptionsSpec {
        id: "bundle-update",
        title: "Update Gems".into(),
        description: "Updates gems and rewrites Gemfile.lock, with bundle update.".into(),
        run_label: "Update",
        fields: vec![
            OptionField::text(
                "gems",
                "Gems",
                "The Gemfile's gems to update. Leave empty to update every gem.",
                "Every gem",
            )
            .select(Source::Gems, true),
            OptionField::choice(
                "level",
                "Up to",
                "The biggest kind of update to allow.",
                ["Latest allowed", "Patch", "Minor", "Major"]
                    .map(str::to_string)
                    .to_vec(),
            ),
            OptionField::switch(
                "conservative",
                "Conservative",
                "Leave the gems they depend on as they are, unless they must change.",
                false,
            ),
        ],
        build: Rc::new(bundle_update_command),
    }
}

fn bundle_install_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let mut arguments = vec!["install".to_string()];
    if let Some(jobs) = number(values.text("jobs"), "Jobs takes a whole number, such as 4.")? {
        arguments.push(format!("--jobs={jobs}"));
    }
    if values.switch("prefer_local") {
        arguments.push("--prefer-local".to_string());
    }
    if values.switch("local") {
        arguments.push("--local".to_string());
    }
    Ok(DialogCommand::Bundle(arguments))
}

fn bundle_install_spec() -> OptionsSpec {
    OptionsSpec {
        id: "bundle-install",
        title: "Install Gems".into(),
        description: "Installs the gems in Gemfile.lock, with bundle install.".into(),
        run_label: "Install",
        fields: vec![
            OptionField::text(
                "jobs",
                "Jobs",
                "How many gems to install at once. Leave empty for Bundler's default.",
                "4",
            ),
            OptionField::switch(
                "prefer_local",
                "Prefer installed gems",
                "Use gems already on this Mac when they fit, before downloading.",
                false,
            ),
            OptionField::switch(
                "local",
                "Offline",
                "Use only gems already on this Mac or in vendor/cache.",
                false,
            ),
        ],
        build: Rc::new(bundle_install_command),
    }
}

fn plugin_new_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let path = values.text("path");
    if !is_path_inside_project(path) {
        return Err("Enter a path inside the project, such as engines/billing.");
    }
    let mut arguments = vec!["plugin".to_string(), "new".to_string(), path.to_string()];
    match values.choice("kind") {
        "Full engine" => arguments.push("--full".to_string()),
        "Mountable engine" => arguments.push("--mountable".to_string()),
        _ => {}
    }
    Ok(DialogCommand::Rails(arguments))
}

fn plugin_new_spec() -> OptionsSpec {
    OptionsSpec {
        id: "rails-plugin-new",
        title: "New Plugin".into(),
        description: "Creates a plugin or engine inside the project, with bin/rails plugin new."
            .into(),
        run_label: "Create",
        fields: vec![
            OptionField::text(
                "path",
                "Path",
                "Where it goes, inside the project.",
                "engines/billing",
            ),
            OptionField::choice(
                "kind",
                "Kind",
                "An engine has its own app folder. A mountable one also keeps its routes, \
                 models and controllers in its own namespace.",
                ["Plugin", "Full engine", "Mountable engine"]
                    .map(str::to_string)
                    .to_vec(),
            ),
        ],
        build: Rc::new(plugin_new_command),
    }
}

/// The `bundle config` settings people set most, offered before one's own.
const BUNDLE_SETTINGS: &[&str] = &[
    "path",
    "jobs",
    "without",
    "with",
    "deployment",
    "frozen",
    "retry",
    "force_ruby_platform",
    "cache_all",
    "clean",
    "auto_install",
];

fn bundle_config_set_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let setting = values.text("setting");
    if setting.is_empty() || setting.contains(char::is_whitespace) {
        return Err("Pick the setting.");
    }
    let value = split_words(values.text("value"));
    if value.is_empty() {
        return Err("Enter the value.");
    }
    let mut arguments = vec![
        "config".to_string(),
        "set".to_string(),
        "--local".to_string(),
        setting.to_string(),
    ];
    arguments.extend(value);
    Ok(DialogCommand::Bundle(arguments))
}

fn bundle_config_set_spec() -> OptionsSpec {
    OptionsSpec {
        id: "bundle-config-set",
        title: "Set Bundler Setting".into(),
        description: "Sets a Bundler setting for this project, with bundle config set --local."
            .into(),
        run_label: "Set",
        fields: vec![
            OptionField::text(
                "setting",
                "Setting",
                "A common setting, or the name of another.",
                "jobs",
            )
            .suggest(Source::Fixed(BUNDLE_SETTINGS), false),
            OptionField::text(
                "value",
                "Value",
                "The setting's value; for without and with, the groups.",
                "4",
            ),
        ],
        build: Rc::new(bundle_config_set_command),
    }
}

/// The adapters `kamal secrets fetch` takes, by the name it shows and the name
/// it's given.
const SECRETS_ADAPTERS: &[(&str, &str)] = &[
    ("1Password", "1password"),
    ("Bitwarden", "bitwarden"),
    ("Bitwarden Secrets Manager", "bitwarden-sm"),
    ("LastPass", "lastpass"),
    ("AWS Secrets Manager", "aws_secrets_manager"),
    ("Doppler", "doppler"),
    ("Google Cloud Secret Manager", "gcp"),
    ("Passbolt", "passbolt"),
    ("Enpass", "enpass"),
];

fn kamal_secrets_fetch_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let secrets = split_words(values.text("secrets"));
    if secrets.is_empty() {
        return Err("Enter the secrets.");
    }
    let adapter = SECRETS_ADAPTERS
        .iter()
        .find(|(label, _)| *label == values.choice("adapter"))
        .map_or("1password", |(_, name)| name);
    let mut arguments = vec![
        "secrets".to_string(),
        "fetch".to_string(),
        format!("--adapter={adapter}"),
    ];
    for key in ["account", "from"] {
        let value = values.text(key);
        if !value.is_empty() {
            arguments.push(format!("--{key}={value}"));
        }
    }
    arguments.extend(secrets);
    Ok(DialogCommand::Kamal(arguments))
}

fn kamal_secrets_fetch_spec() -> OptionsSpec {
    OptionsSpec {
        id: "kamal-secrets-fetch",
        title: "Fetch Secrets".into(),
        description: "Fetches secrets from a password manager as JSON, with kamal secrets fetch, \
                      for .kamal/secrets to extract."
            .into(),
        run_label: "Fetch",
        fields: vec![
            OptionField::choice(
                "adapter",
                "Password manager",
                "Where the secrets are kept.",
                SECRETS_ADAPTERS
                    .iter()
                    .map(|(label, _)| label.to_string())
                    .collect(),
            ),
            OptionField::text(
                "account",
                "Account",
                "The account or user name. Leave empty when the password manager needs none.",
                "my-team",
            ),
            OptionField::text(
                "from",
                "From",
                "The vault, folder or item they're in. Leave empty to name them in full.",
                "Deploy/Production",
            ),
            OptionField::text(
                "secrets",
                "Secrets",
                "The names of the secrets to fetch.",
                "REGISTRY_PASSWORD DB_PASSWORD",
            ),
        ],
        build: Rc::new(kamal_secrets_fetch_command),
    }
}

fn kamal_secrets_extract_command(values: &OptionValues) -> Result<DialogCommand, &'static str> {
    let name = values.text("name");
    if name.is_empty() || name.contains(char::is_whitespace) {
        return Err("Enter the secret's name.");
    }
    let secrets = fetched_secrets(values.text("secrets"))
        .ok_or("Paste the JSON that Fetch Secrets printed.")?;
    Ok(DialogCommand::Kamal(vec![
        "secrets".to_string(),
        "extract".to_string(),
        name.to_string(),
        secrets,
    ]))
}

/// The JSON in what `kamal secrets fetch` printed, which shell-escapes it,
/// as in `\{\"KEY\":\ \"value\"\}`; plain JSON is taken as it is.
fn fetched_secrets(text: &str) -> Option<String> {
    let text = text.trim();
    let json = if text.starts_with('{') {
        text.to_string()
    } else {
        match shlex::split(text)?.as_slice() {
            [word] => word.clone(),
            _ => return None,
        }
    };
    (json.starts_with('{') && json.ends_with('}')).then_some(json)
}

fn kamal_secrets_extract_spec() -> OptionsSpec {
    OptionsSpec {
        id: "kamal-secrets-extract",
        title: "Extract Secret".into(),
        description: "Prints one secret from what Fetch Secrets printed, with kamal secrets \
                      extract."
            .into(),
        run_label: "Extract",
        fields: vec![
            OptionField::text(
                "name",
                "Secret",
                "The secret's name, or the end of it, such as DB_PASSWORD.",
                "DB_PASSWORD",
            ),
            OptionField::text(
                "secrets",
                "Fetched JSON",
                "The JSON that Fetch Secrets printed.",
                "{\"Deploy/Production/DB_PASSWORD\": \"…\"}",
            ),
        ],
        build: Rc::new(kamal_secrets_extract_command),
    }
}

pub(crate) fn toggle_kamal_secrets_extract(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, kamal_secrets_extract_spec, window, cx);
}

pub(crate) fn toggle_plugin_new(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, plugin_new_spec, window, cx);
}

pub(crate) fn toggle_bundle_config_set(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, bundle_config_set_spec, window, cx);
}

pub(crate) fn toggle_kamal_secrets_fetch(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, kamal_secrets_fetch_spec, window, cx);
}

pub(crate) fn toggle_server(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, server_spec, window, cx);
}

pub(crate) fn toggle_run_code(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, run_code_spec, window, cx);
}

pub(crate) fn toggle_tests(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    with_rails_project_root(
        workspace,
        window,
        cx,
        move |workspace, project_root, window, cx| {
            let fs = workspace.app_state().fs.clone();
            cx.spawn_in(window, async move |workspace, cx| {
                let framework = detect_test_framework(&fs, &project_root).await;
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        open(workspace, test_spec(framework), project_root, window, cx)
                    })
                    .log_err();
            })
            .detach();
        },
    );
}

pub(crate) fn toggle_credentials_fetch(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, credentials_fetch_spec, window, cx);
}

pub(crate) fn toggle_credentials_show(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, credentials_show_spec, window, cx);
}

pub(crate) fn toggle_credentials_edit(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, credentials_edit_spec, window, cx);
}

pub(crate) fn toggle_notes(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, notes_spec, window, cx);
}

pub(crate) fn toggle_time_zones(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, time_zones_spec, window, cx);
}

pub(crate) fn toggle_assets_clean(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, assets_clean_spec, window, cx);
}

pub(crate) fn toggle_template_dependencies(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, template_dependencies_spec, window, cx);
}

pub(crate) fn toggle_kamal_logs(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, kamal_logs_spec, window, cx);
}

/// Opens the dialog that runs a command in the app container, or in
/// `accessory`'s.
pub(crate) fn toggle_kamal_exec(
    workspace: &mut Workspace,
    accessory: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    with_rails_project_root(
        workspace,
        window,
        cx,
        move |workspace, project_root, window, cx| {
            open(
                workspace,
                kamal_exec_spec(accessory),
                project_root,
                window,
                cx,
            )
        },
    );
}

pub(crate) fn toggle_bundle_outdated(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, bundle_outdated_spec, window, cx);
}

pub(crate) fn toggle_bundle_update(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, bundle_update_spec, window, cx);
}

pub(crate) fn toggle_bundle_install(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_in_project(workspace, bundle_install_spec, window, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: &str = "\
class Post < ApplicationRecord
  belongs_to :author
  has_many :comments

  validates :title, presence: true

  def publish
    update(published: true)
  end
end
";

    fn place(text: &str, cursor_row: u32, code: &str) -> Placement {
        let lines = text.split('\n').collect::<Vec<_>>();
        let containers = vec![0..=9];
        let methods = vec![6..=8];
        placement(&lines, cursor_row, &containers, &methods, code)
    }

    #[test]
    fn test_placement_at_cursor() {
        // On a declaration line: a new line below it.
        assert_eq!(place(MODEL, 1, "scope :x"), Placement::before(2));
        // On a blank line: that line.
        assert_eq!(
            place(MODEL, 3, "scope :x"),
            Placement {
                replace_line: true,
                ..Placement::before(3)
            }
        );
        // On the class's `end`: before it, inside the class.
        assert_eq!(place(MODEL, 9, "scope :x"), Placement::before(9));
    }

    #[test]
    fn test_placement_moved_into_class() {
        // Inside a method, after the last declaration like it.
        assert_eq!(place(MODEL, 7, "has_many :tags"), Placement::before(3));
        // Outside the class, too.
        assert_eq!(place(MODEL, 10, "belongs_to :editor"), Placement::before(2));
        // A new kind starts its own group after the last declaration.
        assert_eq!(
            place(MODEL, 7, "scope :published"),
            Placement {
                row: 5,
                replace_line: false,
                blank_before: true,
                blank_after: false,
            }
        );
    }

    #[test]
    fn test_placement_without_class() {
        let lines = ["import x", "", "y()"];
        assert_eq!(placement(&lines, 0, &[], &[], "z"), Placement::before(1));
        assert_eq!(
            placement(&lines, 1, &[], &[], "z"),
            Placement {
                replace_line: true,
                ..Placement::before(1)
            }
        );
    }

    #[test]
    fn test_routes_block() {
        let lines = [
            "Rails.application.routes.draw do",
            "  resources :posts",
            "end",
        ];
        assert_eq!(routes_block(&lines), Some(0..=2));
        assert_eq!(routes_block(&["x"]), None);
    }

    #[test]
    fn test_duration() {
        assert_eq!(duration_placeholder("5.minutes"), ("5", 1));
        assert_eq!(duration_placeholder("3.seconds"), ("3", 0));
        assert_eq!(duration_code("5", 1), "5.minutes");
        assert_eq!(duration_code("1", 2), "1.hour");
        assert_eq!(duration_code("", 2), "");
        assert_eq!(duration_code("abc", 2), "abc");
    }

    #[test]
    fn test_split_at_blank_lines() {
        assert_eq!(
            split_at_blank_lines("\n\nprivate\n\ndef a\nend\n\ndef b?\nend\n"),
            vec!["\n\nprivate\n", "\ndef a\nend\n", "\ndef b?\nend\n"]
        );
        assert_eq!(split_at_blank_lines("\ndef a\nend"), vec!["\ndef a\nend"]);
    }

    #[test]
    fn test_referenced_methods() {
        assert_eq!(
            referenced_methods("before_action :set_post, :authorize!, only: %i[show], if: :admin?"),
            vec!["set_post", "authorize!", "admin?"]
        );
        assert_eq!(
            referenced_methods("after_commit :notify, on: :create, unless: [:muted?, :draft?]"),
            vec!["notify", "muted?", "draft?"]
        );
        assert_eq!(
            referenced_methods("rescue_from ActiveRecord::RecordNotFound, with: :not_found"),
            vec!["not_found"]
        );
        assert_eq!(
            referenced_methods("has_many :tags, before_add: :check_limit"),
            vec!["check_limit"]
        );
        assert_eq!(
            referenced_methods("validates :title, presence: true, if: -> { published? }"),
            Vec::<String>::new()
        );
        assert_eq!(referenced_methods("layout \"admin\""), Vec::<String>::new());
        assert_eq!(
            referenced_methods(
                "rate_limit to: 10, within: 3.minutes, by: :rate_limit_key, with: :redirect_to_busy"
            ),
            vec!["redirect_to_busy", "rate_limit_key"]
        );
        assert_eq!(
            referenced_methods("allow_browser versions: :modern, block: :handle_outdated_browser"),
            vec!["handle_outdated_browser"]
        );
        let nested = "accepts_nested_attributes_for :tags, reject_if: :blank_tag?";
        assert_eq!(referenced_methods(nested), vec!["blank_tag?"]);
        assert_eq!(
            method_definition(nested, "blank_tag?".to_string()),
            "def blank_tag?(attributes)\nend"
        );
        assert_eq!(
            method_definition("around_save :log_time", "log_time".to_string()),
            "def log_time\n  yield\nend"
        );
        assert_eq!(
            method_definition(
                "validate :check_card, on: :update",
                "check_card".to_string()
            ),
            "def check_card\n  errors.add(:base, :invalid)\nend"
        );
        assert_eq!(
            method_definition("before_save :check, if: :ready?", "ready?".to_string()),
            "def ready?\nend"
        );
        assert_eq!(
            referenced_methods("accepts_nested_attributes_for :tags, reject_if: :all_blank"),
            Vec::<String>::new()
        );
        assert!(is_provided("email_changed?", None));
        assert!(!is_provided("admin?", None));
    }

    #[test]
    fn test_private_methods() {
        let lines = [
            "class Post < ApplicationRecord",
            "  validates :title, presence: true",
            "end",
        ];
        assert_eq!(
            private_methods(&lines, 0..=2, &["def check\nend".to_string()]),
            (2, "\nprivate\n\ndef check\nend\n".to_string())
        );

        let lines = [
            "class Post < ApplicationRecord",
            "  private",
            "",
            "  def secret",
            "  end",
            "",
            "  public",
            "",
            "  def shown",
            "  end",
            "end",
        ];
        assert_eq!(
            private_methods(
                &lines,
                0..=10,
                &["def a\nend".to_string(), "def b?\n  yield\nend".to_string()]
            ),
            (6, "def a\nend\n\ndef b?\n  yield\nend\n\n".to_string())
        );

        let lines = ["class Post", "end"];
        assert_eq!(
            private_methods(&lines, 0..=1, &["def check\nend".to_string()]),
            (1, "private\n\ndef check\nend\n".to_string())
        );
    }

    #[test]
    fn test_concern_target() {
        let concern = [
            "module Taggable",
            "  extend ActiveSupport::Concern",
            "",
            "  included do",
            "    has_many :taggings",
            "  end",
            "",
            "  def tag_names",
            "  end",
            "end",
        ];
        let containers = [0..=9];
        assert_eq!(
            concern_target(&concern, &containers, 7, "has_many :tags"),
            Some(ConcernTarget::Included(3..=5))
        );
        assert_eq!(
            concern_target(&concern, &containers, 7, "include Comparable"),
            None
        );
        assert_eq!(
            placement(&concern, 7, &[3..=5], &[7..=8], "has_many :tags"),
            Placement::before(5)
        );

        let concern = [
            "module Taggable",
            "  extend ActiveSupport::Concern",
            "",
            "  def tag_names",
            "  end",
            "end",
        ];
        assert_eq!(
            concern_target(&concern, &[0..=5], 3, "validates :name, presence: true"),
            Some(ConcernTarget::Module(0..=5))
        );
        let wrapped = included_block("validates :name, presence: true");
        assert_eq!(
            wrapped,
            "included do\n  validates :name, presence: true\nend"
        );
        assert_eq!(
            placement(&concern, 6, &[0..=5], &[3..=4], &wrapped),
            Placement {
                row: 2,
                replace_line: false,
                blank_before: true,
                blank_after: false,
            }
        );

        let plain_module = ["module Helpers", "  def x", "  end", "end"];
        assert_eq!(
            concern_target(&plain_module, &[0..=3], 1, "has_many :tags"),
            None
        );
    }

    fn values(entries: &[(&'static str, OptionValue)]) -> OptionValues {
        OptionValues(entries.to_vec())
    }

    fn text(text: &str) -> OptionValue {
        OptionValue::Text(text.to_string())
    }

    fn choice(choice: &str) -> OptionValue {
        OptionValue::Choice(choice.to_string())
    }

    fn rails(arguments: &[&str]) -> DialogCommand {
        DialogCommand::Rails(
            arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect(),
        )
    }

    fn interactive(arguments: &[&str], new_terminal: bool) -> DialogCommand {
        DialogCommand::RailsInteractive {
            arguments: arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect(),
            new_terminal,
        }
    }

    fn arguments(command: Result<DialogCommand, &'static str>) -> Vec<String> {
        match command {
            Ok(
                DialogCommand::Rails(arguments)
                | DialogCommand::RailsInteractive { arguments, .. }
                | DialogCommand::Bundle(arguments)
                | DialogCommand::Kamal(arguments),
            ) => arguments,
            Ok(DialogCommand::Insert(code)) => panic!("unexpected code: {code}"),
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    #[test]
    fn test_server_command() {
        assert_eq!(
            server_command(&OptionValues::default()),
            Ok(interactive(&["server"], false))
        );
        assert_eq!(
            server_command(&values(&[
                ("port", text(" 3001 ")),
                ("binding", choice(OTHER_DEVICES)),
            ])),
            Ok(interactive(
                &["server", "--port=3001", "--binding=0.0.0.0"],
                false
            ))
        );
        assert_eq!(
            server_command(&values(&[("binding", choice("This computer"))])),
            Ok(interactive(&["server"], false))
        );
        assert_eq!(
            server_command(&values(&[("environment", text("production"))])),
            Ok(interactive(&["server", "--environment=production"], false))
        );
        assert!(server_command(&values(&[("port", text("abc"))])).is_err());
    }

    #[test]
    fn test_kamal_secrets_extract() {
        let escaped = r#"\{\"Deploy/DB_PASSWORD\":\ \"s3cret\"\}"#;
        assert_eq!(
            arguments(kamal_secrets_extract_command(&values(&[
                ("name", text("DB_PASSWORD")),
                ("secrets", text(escaped)),
            ]))),
            [
                "secrets",
                "extract",
                "DB_PASSWORD",
                r#"{"Deploy/DB_PASSWORD": "s3cret"}"#
            ]
        );
        assert_eq!(
            fetched_secrets(r#"{"KEY": "value"}"#).as_deref(),
            Some(r#"{"KEY": "value"}"#)
        );
        assert_eq!(fetched_secrets("KEY value"), None);
        assert!(
            kamal_secrets_extract_command(&values(&[
                ("name", text("DB_PASSWORD")),
                ("secrets", text("")),
            ]))
            .is_err()
        );
    }

    #[test]
    fn test_command_dialogs() {
        assert_eq!(
            plugin_new_command(&values(&[
                ("path", text("engines/billing")),
                ("kind", choice("Mountable engine")),
            ])),
            Ok(rails(&["plugin", "new", "engines/billing", "--mountable"]))
        );
        assert_eq!(
            plugin_new_command(&values(&[
                ("path", text("vendor/audit")),
                ("kind", choice("Plugin")),
            ])),
            Ok(rails(&["plugin", "new", "vendor/audit"]))
        );
        assert!(plugin_new_command(&values(&[("path", text("../billing"))])).is_err());
        assert!(plugin_new_command(&OptionValues::default()).is_err());

        assert_eq!(
            arguments(bundle_config_set_command(&values(&[
                ("setting", text("without")),
                ("value", text("development test")),
            ]))),
            ["config", "set", "--local", "without", "development", "test"]
        );
        assert!(bundle_config_set_command(&values(&[("setting", text("jobs"))])).is_err());
        assert!(
            bundle_config_set_command(&values(&[
                ("setting", text("jobs 4")),
                ("value", text("4")),
            ]))
            .is_err()
        );

        assert_eq!(
            arguments(kamal_secrets_fetch_command(&values(&[
                ("adapter", choice("Bitwarden Secrets Manager")),
                ("from", text("Deploy/Production")),
                ("secrets", text("REGISTRY_PASSWORD DB_PASSWORD")),
            ]))),
            [
                "secrets",
                "fetch",
                "--adapter=bitwarden-sm",
                "--from=Deploy/Production",
                "REGISTRY_PASSWORD",
                "DB_PASSWORD"
            ]
        );
        assert!(kamal_secrets_fetch_command(&values(&[("adapter", choice("1Password"))])).is_err());

        assert_eq!(
            arguments(kamal_logs_command(&values(&[(
                "since_kind",
                choice("Last hour")
            )]))),
            ["app", "logs", "--since=1h"]
        );
        assert_eq!(
            arguments(kamal_logs_command(&values(&[
                ("since_kind", choice("Custom")),
                ("since", text("2h30m")),
            ]))),
            ["app", "logs", "--since=2h30m"]
        );
        assert_eq!(
            arguments(kamal_logs_command(&values(&[
                ("since_kind", choice("Any time")),
                ("since", text("2h")),
            ]))),
            ["app", "logs"]
        );
    }

    #[test]
    fn test_run_code_command() {
        assert!(run_code_command(&OptionValues::default()).is_err());
        assert_eq!(
            run_code_command(&values(&[("code", text("puts User.count"))])),
            Ok(rails(&["runner", "puts User.count"]))
        );
    }

    #[test]
    fn test_test_command() {
        let minitest = |values: &OptionValues| test_command(TestFramework::Minitest, values);
        assert_eq!(arguments(minitest(&OptionValues::default())), ["test"]);
        assert_eq!(
            test_command(
                TestFramework::Rspec,
                &values(&[
                    ("paths", text("spec/models")),
                    ("name", text("saves")),
                    ("verbose", OptionValue::Switch(true)),
                ])
            ),
            Ok(DialogCommand::Bundle(
                [
                    "exec",
                    "rspec",
                    "spec/models",
                    "--example=saves",
                    "--format=documentation"
                ]
                .map(str::to_string)
                .to_vec()
            ))
        );
        assert_eq!(
            arguments(minitest(&values(&[
                ("paths", text("test/models test/models/user_test.rb:12")),
                ("name", text("/valid/")),
                ("seed", text("12345")),
                ("fail_fast", OptionValue::Switch(true)),
                ("verbose", OptionValue::Switch(true)),
            ]))),
            [
                "test",
                "test/models",
                "test/models/user_test.rb:12",
                "--name=/valid/",
                "--seed=12345",
                "--fail-fast",
                "--verbose"
            ]
        );
        assert!(minitest(&values(&[("seed", text("one"))])).is_err());
    }

    #[test]
    fn test_credentials_fetch_command() {
        assert!(credentials_fetch_command(&OptionValues::default()).is_err());
        assert_eq!(
            credentials_fetch_command(&values(&[("key", text("aws.access_key_id"))])),
            Ok(rails(&["credentials:fetch", "aws.access_key_id"]))
        );
        assert_eq!(
            credentials_fetch_command(&values(&[
                ("key", text("aws.access_key_id")),
                ("environment", text("production")),
            ])),
            Ok(rails(&[
                "credentials:fetch",
                "aws.access_key_id",
                "--environment",
                "production"
            ]))
        );
    }

    #[test]
    fn test_small_rails_commands() {
        assert_eq!(
            notes_command(&OptionValues::default()),
            Ok(rails(&["notes"]))
        );
        assert_eq!(
            notes_command(&values(&[("annotations", text("HACK REVIEW"))])),
            Ok(rails(&["notes", "--annotations", "HACK", "REVIEW"]))
        );
        assert_eq!(
            time_zones_command(&values(&[("filter", text("US"))])),
            Ok(rails(&["time:zones[US]"]))
        );
        assert_eq!(
            assets_clean_command(&OptionValues::default()),
            Ok(rails(&["assets:clean"]))
        );
        assert_eq!(
            assets_clean_command(&values(&[("keep", text("3"))])),
            Ok(rails(&["assets:clean[3]"]))
        );
        assert_eq!(
            template_dependencies_command(&values(&[
                ("template", text("posts/show")),
                ("nested", OptionValue::Switch(true)),
            ])),
            Ok(rails(&[
                "cache_digests:nested_dependencies",
                "TEMPLATE=posts/show"
            ]))
        );
    }

    #[test]
    fn test_kamal_commands() {
        assert_eq!(
            arguments(kamal_logs_command(&values(&[
                ("lines", text("100")),
                ("search", text("ERROR")),
                ("since_kind", choice("Last hour")),
                ("follow", OptionValue::Switch(true)),
            ]))),
            [
                "app",
                "logs",
                "--lines=100",
                "--grep=ERROR",
                "--since=1h",
                "-f"
            ]
        );
        let exec = values(&[
            ("command", text("bin/rails db:seed")),
            ("interactive", OptionValue::Switch(true)),
            ("reuse", OptionValue::Switch(false)),
        ]);
        assert_eq!(
            arguments(kamal_exec_command(None, &exec)),
            ["app", "exec", "--interactive", "bin/rails db:seed"]
        );
        assert_eq!(
            arguments(kamal_exec_command(Some("db"), &exec)),
            [
                "accessory",
                "exec",
                "db",
                "--interactive",
                "bin/rails db:seed"
            ]
        );
        assert!(kamal_exec_command(None, &OptionValues::default()).is_err());
    }

    #[test]
    fn test_bundle_commands() {
        assert_eq!(
            arguments(bundle_outdated_command(&values(&[
                ("level", choice("Minor")),
                ("only_explicit", OptionValue::Switch(true)),
            ]))),
            ["outdated", "--filter-minor", "--only-explicit"]
        );
        assert_eq!(
            arguments(bundle_update_command(&values(&[(
                "level",
                choice("Latest allowed")
            )]))),
            ["update", "--all"]
        );
        assert_eq!(
            arguments(bundle_update_command(&values(&[
                ("gems", text("rails puma")),
                ("level", choice("Patch")),
                ("conservative", OptionValue::Switch(true)),
            ]))),
            [
                "update",
                "rails",
                "puma",
                "--patch",
                "--strict",
                "--conservative"
            ]
        );
        assert_eq!(
            arguments(bundle_install_command(&values(&[
                ("jobs", text("4")),
                ("local", OptionValue::Switch(true)),
            ]))),
            ["install", "--jobs=4", "--local"]
        );
    }
}
