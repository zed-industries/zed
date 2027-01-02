use acp_thread::{Elicitation, ElicitationEntryId, ElicitationStatus};
use agent_client_protocol::{schema::IndexMap, v2::schema as acp};
use collections::{HashMap, HashSet};
use component::{Component, ComponentScope, example_group_with_title, single_example};
use editor::Editor;
use futures::channel::oneshot;
use gpui::{
    AnyElement, App, Div, Empty, Entity, FocusHandle, Focusable, Role, SharedString, Window, div,
};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use ui::{
    Button, ButtonStyle, Checkbox, ChoiceCard, Color, Icon, IconName, IconSize, KeyBinding, Label,
    LabelSize, ToggleState, prelude::*,
};

#[derive(Clone)]
struct ElicitationOption {
    value: String,
    label: SharedString,
    description: Option<SharedString>,
}

enum ElicitationFieldState {
    Text(Entity<Editor>),
    Boolean(bool),
    SingleSelect {
        value: Option<String>,
        is_required: bool,
    },
    MultiSelect(HashSet<String>),
}

#[derive(PartialEq, Eq)]
enum ElicitationFieldValue {
    Text(String),
    Boolean(bool),
    SingleSelect { value: Option<String> },
    MultiSelect(HashSet<String>),
}

#[derive(PartialEq, Eq)]
pub(crate) struct ElicitationFormSubmission {
    fields: HashMap<String, ElicitationFieldValue>,
    v1_string_patterns: Arc<BTreeMap<String, String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElicitationStepDirection {
    Previous,
    Next,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ElicitationFormStep {
    field_names: Vec<String>,
}

pub(crate) struct ElicitationFormState {
    fields: HashMap<String, ElicitationFieldState>,
    steps: Vec<ElicitationFormStep>,
    current_step: usize,
    field_errors: HashMap<String, SharedString>,
    is_submitting: bool,
    v1_string_patterns: Arc<BTreeMap<String, String>>,
}

impl ElicitationFormState {
    fn new(schema: &acp::ElicitationSchema, window: &mut Window, cx: &mut App) -> Self {
        Self::with_v1_string_patterns(schema, BTreeMap::new(), window, cx)
    }

    pub(crate) fn with_v1_string_patterns(
        schema: &acp::ElicitationSchema,
        v1_string_patterns: BTreeMap<String, String>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let required = schema.required.as_deref().unwrap_or_default();
        let mut fields = HashMap::default();
        let mut steps: Vec<ElicitationFormStep> = Vec::new();

        for (name, property) in &schema.properties {
            // The store rejects forms whose required properties can't be rendered, so these
            // are optional and left out of the form.
            if !acp_thread::is_renderable_elicitation_property(property) {
                continue;
            }
            let is_required = required.iter().any(|required| required == name);
            let title = property_title(name, property);
            let field = match property {
                acp::ElicitationPropertySchema::String(schema) => {
                    let options = single_select_options(schema);
                    if options.is_empty() {
                        let pattern = v1_string_patterns.get(name).map(String::as_str);
                        let default = schema.default.as_ref().filter(|default| {
                            validate_string_value(title.clone(), schema, pattern, default).is_ok()
                        });
                        let editor = cx.new(|cx| {
                            let mut editor = if schema.format.is_none() {
                                let mut editor = Editor::auto_height(1, 6, window, cx);
                                editor.set_soft_wrap_mode(
                                    language::language_settings::SoftWrap::EditorWidth,
                                    cx,
                                );
                                editor
                            } else {
                                Editor::single_line(window, cx)
                            };
                            if let Some(default) = default {
                                editor.set_text(default.clone(), window, cx);
                            }
                            editor
                        });
                        ElicitationFieldState::Text(editor)
                    } else {
                        let value = single_select_default_value(schema, &options).or_else(|| {
                            is_required
                                .then(|| options.first().map(|option| option.value.clone()))
                                .flatten()
                        });
                        ElicitationFieldState::SingleSelect { value, is_required }
                    }
                }
                acp::ElicitationPropertySchema::Number(schema) => {
                    let default =
                        schema
                            .default
                            .map(|default| default.to_string())
                            .filter(|default| {
                                validate_number_value(title.clone(), schema, default).is_ok()
                            });
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        if let Some(default) = default {
                            editor.set_text(default, window, cx);
                        }
                        editor
                    });
                    ElicitationFieldState::Text(editor)
                }
                acp::ElicitationPropertySchema::Integer(schema) => {
                    let default =
                        schema
                            .default
                            .map(|default| default.to_string())
                            .filter(|default| {
                                validate_integer_value(title.clone(), schema, default).is_ok()
                            });
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        if let Some(default) = default {
                            editor.set_text(default, window, cx);
                        }
                        editor
                    });
                    ElicitationFieldState::Text(editor)
                }
                acp::ElicitationPropertySchema::Boolean(schema) => {
                    ElicitationFieldState::Boolean(schema.default.unwrap_or(false))
                }
                acp::ElicitationPropertySchema::Array(schema) => {
                    ElicitationFieldState::MultiSelect(
                        multi_select_default_value(schema)
                            .unwrap_or_default()
                            .into_iter()
                            .collect(),
                    )
                }
                _ => continue,
            };
            let is_optional_free_text = !is_required
                && matches!(
                    property,
                    acp::ElicitationPropertySchema::String(schema)
                        if single_select_options(schema).is_empty() && schema.format.is_none()
                );
            let can_pair_with_previous = is_optional_free_text
                && steps.last().is_some_and(|step| {
                    step.field_names.len() == 1
                        && step.field_names.first().is_some_and(|previous_name| {
                            matches!(
                                fields.get(previous_name),
                                Some(
                                    ElicitationFieldState::SingleSelect { .. }
                                        | ElicitationFieldState::MultiSelect(_)
                                )
                            )
                        })
                });
            if can_pair_with_previous {
                if let Some(step) = steps.last_mut() {
                    step.field_names.push(name.clone());
                }
            } else {
                steps.push(ElicitationFormStep {
                    field_names: vec![name.clone()],
                });
            }
            fields.insert(name.clone(), field);
        }

        Self {
            fields,
            steps,
            current_step: 0,
            field_errors: HashMap::default(),
            is_submitting: false,
            v1_string_patterns: Arc::new(v1_string_patterns),
        }
    }

    fn snapshot(&self, cx: &App) -> ElicitationFormSubmission {
        ElicitationFormSubmission {
            v1_string_patterns: self.v1_string_patterns.clone(),
            fields: self
                .fields
                .iter()
                .map(|(name, field)| {
                    let value = match field {
                        ElicitationFieldState::Text(editor) => {
                            ElicitationFieldValue::Text(editor.read(cx).text(cx))
                        }
                        ElicitationFieldState::Boolean(value) => {
                            ElicitationFieldValue::Boolean(*value)
                        }
                        ElicitationFieldState::SingleSelect { value, .. } => {
                            ElicitationFieldValue::SingleSelect {
                                value: value.clone(),
                            }
                        }
                        ElicitationFieldState::MultiSelect(values) => {
                            ElicitationFieldValue::MultiSelect(values.clone())
                        }
                    };
                    (name.clone(), value)
                })
                .collect(),
        }
    }

    pub(crate) fn begin_submission(&mut self, cx: &App) -> Option<ElicitationFormSubmission> {
        if self.is_submitting {
            return None;
        }
        self.is_submitting = true;
        Some(self.snapshot(cx))
    }

    pub(crate) fn validation_matches_current_values(
        &mut self,
        submission: &ElicitationFormSubmission,
        cx: &App,
    ) -> bool {
        let is_current = self.snapshot(cx) == *submission;
        if !is_current {
            self.is_submitting = false;
        }
        is_current
    }

    #[cfg(test)]
    pub(crate) fn collect(
        &self,
        schema: &acp::ElicitationSchema,
        cx: &App,
    ) -> Result<IndexMap<String, acp::ElicitationContentValue>, HashMap<String, SharedString>> {
        self.snapshot(cx).validate(schema)
    }

    pub(crate) fn set_errors(&mut self, errors: HashMap<String, SharedString>) {
        self.field_errors = errors;
        self.is_submitting = false;
    }

    pub(crate) fn set_field_error(
        &mut self,
        field_name: impl Into<String>,
        error: impl Into<SharedString>,
    ) {
        self.field_errors.insert(field_name.into(), error.into());
    }

    pub(crate) fn set_boolean(&mut self, field_name: &str, value: bool) {
        if let Some(ElicitationFieldState::Boolean(field)) = self.fields.get_mut(field_name) {
            *field = value;
            self.field_errors.remove(field_name);
        }
    }

    pub(crate) fn set_single_select(&mut self, field_name: &str, value: Option<String>) {
        if let Some(ElicitationFieldState::SingleSelect {
            value: selected,
            is_required,
        }) = self.fields.get_mut(field_name)
        {
            if value.is_some() || !*is_required {
                *selected = value;
                self.field_errors.remove(field_name);
            }
        }
    }

    pub(crate) fn set_multi_select(&mut self, field_name: &str, value: String, selected: bool) {
        if let Some(ElicitationFieldState::MultiSelect(values)) = self.fields.get_mut(field_name) {
            if selected {
                values.insert(value);
            } else {
                values.remove(&value);
            }
            self.field_errors.remove(field_name);
        }
    }

    pub(crate) fn single_select_value(&self, field_name: &str) -> Option<&str> {
        match self.fields.get(field_name) {
            Some(ElicitationFieldState::SingleSelect { value, .. }) => value.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn step_count(&self) -> usize {
        self.steps.len()
    }

    pub(crate) fn is_multi_step(&self) -> bool {
        self.steps.len() > 1
    }

    pub(crate) fn current_step(&self) -> usize {
        self.current_step
    }

    pub(crate) fn is_first_step(&self) -> bool {
        self.current_step == 0
    }

    pub(crate) fn is_last_step(&self) -> bool {
        self.current_step + 1 >= self.steps.len()
    }

    fn current_step_fields(&self) -> &[String] {
        self.steps
            .get(self.current_step)
            .map_or(&[], |step| step.field_names.as_slice())
    }

    fn step_index_for_field(&self, field_name: &str) -> Option<usize> {
        self.steps
            .iter()
            .position(|step| step.field_names.iter().any(|name| name == field_name))
    }

    pub(crate) fn step(&mut self, direction: ElicitationStepDirection) -> bool {
        if self.is_submitting {
            return false;
        }
        match direction {
            ElicitationStepDirection::Previous => {
                if self.current_step > 0 {
                    self.current_step -= 1;
                    true
                } else {
                    false
                }
            }
            ElicitationStepDirection::Next => {
                if self.current_step + 1 < self.steps.len() {
                    self.current_step += 1;
                    true
                } else {
                    false
                }
            }
        }
    }

    pub(crate) fn jump_to_first_error_step(
        &mut self,
        errors: &HashMap<String, SharedString>,
    ) -> Option<String> {
        for (step_ix, step) in self.steps.iter().enumerate() {
            if let Some(field_name) = step
                .field_names
                .iter()
                .find(|name| errors.contains_key(name.as_str()))
            {
                self.current_step = step_ix;
                return Some(field_name.clone());
            }
        }
        None
    }

    fn paired_non_empty_text_field(&self, step_ix: usize, cx: &App) -> Option<&str> {
        let step = self.steps.get(step_ix)?;
        if step.field_names.len() != 2 {
            return None;
        }
        let text_field_name = step.field_names.get(1)?;
        let editor = self.text_editor(text_field_name)?;
        (!editor.read(cx).text(cx).is_empty()).then_some(text_field_name.as_str())
    }

    fn multi_select_is_empty(&self, field_name: &str) -> bool {
        matches!(
            self.fields.get(field_name),
            Some(ElicitationFieldState::MultiSelect(values)) if values.is_empty()
        )
    }

    fn has_toggle_fields_in_current_step(&self) -> bool {
        self.current_step_fields().iter().any(|field_name| {
            matches!(
                self.fields.get(field_name),
                Some(ElicitationFieldState::Boolean(_) | ElicitationFieldState::MultiSelect(_))
            )
        })
    }

    fn text_editor(&self, field_name: &str) -> Option<&Entity<Editor>> {
        match self.fields.get(field_name) {
            Some(ElicitationFieldState::Text(editor)) => Some(editor),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum ElicitationControlTarget {
    Text {
        field_name: String,
        step_index: usize,
        focus_handle: FocusHandle,
    },
    Boolean {
        field_name: String,
        step_index: usize,
        focus_handle: FocusHandle,
    },
    SingleSelectOption {
        field_name: String,
        value: String,
        step_index: usize,
        focus_handle: FocusHandle,
    },
    MultiSelectOption {
        field_name: String,
        value: String,
        step_index: usize,
        focus_handle: FocusHandle,
    },
    PreviousStepButton {
        focus_handle: FocusHandle,
    },
    NextStepButton {
        focus_handle: FocusHandle,
    },
    AcceptButton {
        focus_handle: FocusHandle,
    },
    DeclineButton {
        focus_handle: FocusHandle,
    },
    CancelButton {
        focus_handle: FocusHandle,
    },
    DismissUrlButton {
        focus_handle: FocusHandle,
    },
}

impl ElicitationControlTarget {
    fn focus_handle(&self) -> &FocusHandle {
        match self {
            Self::Text { focus_handle, .. }
            | Self::Boolean { focus_handle, .. }
            | Self::SingleSelectOption { focus_handle, .. }
            | Self::MultiSelectOption { focus_handle, .. }
            | Self::PreviousStepButton { focus_handle }
            | Self::NextStepButton { focus_handle }
            | Self::AcceptButton { focus_handle }
            | Self::DeclineButton { focus_handle }
            | Self::CancelButton { focus_handle }
            | Self::DismissUrlButton { focus_handle } => focus_handle,
        }
    }

    fn is_action_button(&self) -> bool {
        matches!(
            self,
            Self::PreviousStepButton { .. }
                | Self::NextStepButton { .. }
                | Self::AcceptButton { .. }
                | Self::DeclineButton { .. }
                | Self::CancelButton { .. }
                | Self::DismissUrlButton { .. }
        )
    }

    fn is_visible(&self, current_step: usize, is_last_step: bool) -> bool {
        match self {
            Self::Text { step_index, .. }
            | Self::Boolean { step_index, .. }
            | Self::SingleSelectOption { step_index, .. }
            | Self::MultiSelectOption { step_index, .. } => *step_index == current_step,
            Self::PreviousStepButton { .. } => true,
            Self::NextStepButton { .. } => !is_last_step,
            Self::AcceptButton { .. } => is_last_step,
            Self::DeclineButton { .. }
            | Self::CancelButton { .. }
            | Self::DismissUrlButton { .. } => true,
        }
    }

    fn is_disabled(&self, current_step: usize, is_submitting: bool) -> bool {
        match self {
            Self::PreviousStepButton { .. } => current_step == 0 || is_submitting,
            Self::NextStepButton { .. } | Self::AcceptButton { .. } => is_submitting,
            _ => false,
        }
    }

    fn field_name(&self) -> Option<&str> {
        match self {
            Self::Text { field_name, .. }
            | Self::Boolean { field_name, .. }
            | Self::SingleSelectOption { field_name, .. }
            | Self::MultiSelectOption { field_name, .. } => Some(field_name.as_str()),
            Self::PreviousStepButton { .. }
            | Self::NextStepButton { .. }
            | Self::AcceptButton { .. }
            | Self::DeclineButton { .. }
            | Self::CancelButton { .. }
            | Self::DismissUrlButton { .. } => None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ElicitationFocusState {
    card_focus_handle: FocusHandle,
    controls: Vec<ElicitationControlTarget>,
    is_accepted_url: bool,
}

impl ElicitationFocusState {
    pub(crate) fn new(
        mode: &acp::ElicitationMode,
        is_pending: bool,
        is_accepted_url: bool,
        form_state: Option<&ElicitationFormState>,
        cx: &mut App,
    ) -> Self {
        let controls =
            Self::build_controls(mode, is_pending, is_accepted_url, form_state, None, cx);
        Self {
            card_focus_handle: cx.focus_handle(),
            controls,
            is_accepted_url,
        }
    }

    pub(crate) fn sync(
        &mut self,
        mode: &acp::ElicitationMode,
        is_pending: bool,
        is_accepted_url: bool,
        form_state: Option<&ElicitationFormState>,
        cx: &mut App,
    ) {
        if self.is_accepted_url != is_accepted_url {
            let existing_accept = self.accept_button_focus_handle().cloned();
            self.controls = Self::build_controls(
                mode,
                is_pending,
                is_accepted_url,
                form_state,
                existing_accept,
                cx,
            );
            self.is_accepted_url = is_accepted_url;
        }
    }

    fn build_controls(
        mode: &acp::ElicitationMode,
        is_pending: bool,
        is_accepted_url: bool,
        form_state: Option<&ElicitationFormState>,
        existing_accept: Option<FocusHandle>,
        cx: &mut App,
    ) -> Vec<ElicitationControlTarget> {
        let mut controls = Vec::new();
        let is_multi_step = matches!(mode, acp::ElicitationMode::Form(_))
            && is_pending
            && form_state.is_some_and(|state| state.is_multi_step());

        if let acp::ElicitationMode::Form(mode) = mode
            && is_pending
            && let Some(form_state) = form_state
        {
            for (field_name, property) in &mode.requested_schema.properties {
                if !form_state.fields.contains_key(field_name) {
                    continue;
                }
                let step_index = form_state.step_index_for_field(field_name).unwrap_or(0);
                match property {
                    acp::ElicitationPropertySchema::String(schema) => {
                        let options = single_select_options(schema);
                        if options.is_empty() {
                            if let Some(editor) = form_state.text_editor(field_name) {
                                controls.push(ElicitationControlTarget::Text {
                                    field_name: field_name.clone(),
                                    step_index,
                                    focus_handle: editor.focus_handle(cx),
                                });
                            }
                        } else {
                            for option in options {
                                controls.push(ElicitationControlTarget::SingleSelectOption {
                                    field_name: field_name.clone(),
                                    value: option.value,
                                    step_index,
                                    focus_handle: cx.focus_handle(),
                                });
                            }
                        }
                    }
                    acp::ElicitationPropertySchema::Number(_)
                    | acp::ElicitationPropertySchema::Integer(_) => {
                        if let Some(editor) = form_state.text_editor(field_name) {
                            controls.push(ElicitationControlTarget::Text {
                                field_name: field_name.clone(),
                                step_index,
                                focus_handle: editor.focus_handle(cx),
                            });
                        }
                    }
                    acp::ElicitationPropertySchema::Boolean(_) => {
                        controls.push(ElicitationControlTarget::Boolean {
                            field_name: field_name.clone(),
                            step_index,
                            focus_handle: cx.focus_handle(),
                        });
                    }
                    acp::ElicitationPropertySchema::Array(schema) => {
                        for option in multi_select_options(schema) {
                            controls.push(ElicitationControlTarget::MultiSelectOption {
                                field_name: field_name.clone(),
                                value: option.value,
                                step_index,
                                focus_handle: cx.focus_handle(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        if is_multi_step && !is_accepted_url {
            controls.push(ElicitationControlTarget::PreviousStepButton {
                focus_handle: cx.focus_handle(),
            });
            controls.push(ElicitationControlTarget::NextStepButton {
                focus_handle: cx.focus_handle(),
            });
        }

        let accept_focus_handle = existing_accept.unwrap_or_else(|| cx.focus_handle());
        controls.push(ElicitationControlTarget::AcceptButton {
            focus_handle: accept_focus_handle,
        });
        if is_accepted_url {
            controls.push(ElicitationControlTarget::DismissUrlButton {
                focus_handle: cx.focus_handle(),
            });
        } else {
            controls.push(ElicitationControlTarget::DeclineButton {
                focus_handle: cx.focus_handle(),
            });
            controls.push(ElicitationControlTarget::CancelButton {
                focus_handle: cx.focus_handle(),
            });
        }
        controls
    }

    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.card_focus_handle.contains_focused(window, cx)
            || self
                .controls
                .iter()
                .any(|control| control.focus_handle().is_focused(window))
    }

    pub(crate) fn focus_initial(
        &self,
        form_state: Option<&mut ElicitationFormState>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let current_step = form_state
            .as_deref()
            .map_or(0, |state| state.current_step());
        let is_last_step = form_state
            .as_deref()
            .map_or(true, |state| state.is_last_step());
        let is_submitting = form_state
            .as_deref()
            .is_some_and(|state| state.is_submitting);
        let first_visible = self
            .controls
            .iter()
            .find(|control| control.is_visible(current_step, is_last_step));

        match first_visible {
            Some(ElicitationControlTarget::SingleSelectOption {
                field_name,
                value,
                step_index,
                focus_handle,
            }) => {
                if let Some(selected_value) = form_state
                    .as_deref()
                    .and_then(|state| state.single_select_value(field_name))
                    && let Some(selected_handle) =
                        self.single_select_focus_handle(field_name, selected_value)
                {
                    window.focus(selected_handle, cx);
                    return true;
                }
                if let Some(text_field) = form_state
                    .as_deref()
                    .and_then(|state| state.paired_non_empty_text_field(*step_index, cx))
                    && let Some(text_handle) = self.text_focus_handle(text_field)
                {
                    window.focus(text_handle, cx);
                    return true;
                }
                if let Some(form_state) = form_state {
                    form_state.set_single_select(field_name, Some(value.clone()));
                }
                window.focus(focus_handle, cx);
                return true;
            }
            Some(ElicitationControlTarget::MultiSelectOption {
                field_name,
                step_index,
                ..
            }) => {
                if form_state
                    .as_deref()
                    .is_some_and(|state| state.multi_select_is_empty(field_name))
                    && let Some(text_field) = form_state
                        .as_deref()
                        .and_then(|state| state.paired_non_empty_text_field(*step_index, cx))
                    && let Some(text_handle) = self.text_focus_handle(text_field)
                {
                    window.focus(text_handle, cx);
                    return true;
                }
            }
            _ => {}
        }

        if let Some(first_enabled) = self.controls.iter().find(|control| {
            control.is_visible(current_step, is_last_step)
                && !control.is_disabled(current_step, is_submitting)
        }) {
            window.focus(first_enabled.focus_handle(), cx);
            return true;
        }

        false
    }

    pub(crate) fn focus_first_error(
        &self,
        errors: &HashMap<String, SharedString>,
        form_state: Option<&mut ElicitationFormState>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(form_state) = form_state
            && let Some(errored_field) = form_state.jump_to_first_error_step(errors)
            && let Some(control) = self
                .controls
                .iter()
                .find(|control| control.field_name() == Some(errored_field.as_str()))
        {
            window.focus(control.focus_handle(), cx);
            return;
        }

        if let Some(control) = self.controls.iter().find(|control| {
            control
                .field_name()
                .is_some_and(|name| errors.contains_key(name))
        }) {
            window.focus(control.focus_handle(), cx);
        }
    }

    fn focused_control(&self, window: &Window) -> Option<&ElicitationControlTarget> {
        self.controls
            .iter()
            .find(|control| control.focus_handle().is_focused(window))
    }

    fn preceding_single_select_field(&self, text_field_name: &str) -> Option<&str> {
        let (text_ix, text_step_index) =
            self.controls
                .iter()
                .enumerate()
                .find_map(|(index, control)| match control {
                    ElicitationControlTarget::Text {
                        field_name,
                        step_index,
                        ..
                    } if field_name == text_field_name => Some((index, *step_index)),
                    _ => None,
                })?;
        let previous = self.controls.get(text_ix.checked_sub(1)?)?;
        match previous {
            ElicitationControlTarget::SingleSelectOption {
                field_name,
                step_index,
                ..
            } if *step_index == text_step_index => Some(field_name.as_str()),
            _ => None,
        }
    }

    fn focus_step(
        &self,
        forward: bool,
        action_buttons_only: bool,
        current_step: usize,
        is_last_step: bool,
        is_submitting: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<&ElicitationControlTarget> {
        let candidates: Vec<&ElicitationControlTarget> = self
            .controls
            .iter()
            .filter(|control| {
                control.is_visible(current_step, is_last_step)
                    && (!action_buttons_only || control.is_action_button())
            })
            .collect();
        let len = candidates.len();
        if len == 0 {
            return None;
        }

        let current_ix = candidates
            .iter()
            .position(|control| control.focus_handle().is_focused(window));

        if let Some(current_ix) = current_ix {
            for offset in 1..=len {
                let next_ix = if forward {
                    (current_ix + offset) % len
                } else {
                    (current_ix + len - offset) % len
                };
                if !candidates[next_ix].is_disabled(current_step, is_submitting) {
                    window.focus(candidates[next_ix].focus_handle(), cx);
                    return Some(candidates[next_ix]);
                }
            }
            None
        } else {
            let target = if forward {
                candidates
                    .iter()
                    .find(|control| !control.is_disabled(current_step, is_submitting))
            } else {
                candidates
                    .iter()
                    .rev()
                    .find(|control| !control.is_disabled(current_step, is_submitting))
            }
            .copied();
            if let Some(target) = target {
                window.focus(target.focus_handle(), cx);
            }
            target
        }
    }

    fn text_focus_handle(&self, field_name: &str) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::Text {
                field_name: name,
                focus_handle,
                ..
            } if name == field_name => Some(focus_handle),
            _ => None,
        })
    }

    fn boolean_focus_handle(&self, field_name: &str) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::Boolean {
                field_name: name,
                focus_handle,
                ..
            } if name == field_name => Some(focus_handle),
            _ => None,
        })
    }

    fn single_select_focus_handle(&self, field_name: &str, value: &str) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::SingleSelectOption {
                field_name: name,
                value: option_value,
                focus_handle,
                ..
            } if name == field_name && option_value == value => Some(focus_handle),
            _ => None,
        })
    }

    fn multi_select_focus_handle(&self, field_name: &str, value: &str) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::MultiSelectOption {
                field_name: name,
                value: option_value,
                focus_handle,
                ..
            } if name == field_name && option_value == value => Some(focus_handle),
            _ => None,
        })
    }

    fn previous_step_button_focus_handle(&self) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::PreviousStepButton { focus_handle } => Some(focus_handle),
            _ => None,
        })
    }

    fn next_step_button_focus_handle(&self) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::NextStepButton { focus_handle } => Some(focus_handle),
            _ => None,
        })
    }

    fn accept_button_focus_handle(&self) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::AcceptButton { focus_handle } => Some(focus_handle),
            _ => None,
        })
    }

    fn decline_button_focus_handle(&self) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::DeclineButton { focus_handle } => Some(focus_handle),
            _ => None,
        })
    }

    fn cancel_button_focus_handle(&self) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::CancelButton { focus_handle } => Some(focus_handle),
            _ => None,
        })
    }

    fn dismiss_url_button_focus_handle(&self) -> Option<&FocusHandle> {
        self.controls.iter().find_map(|control| match control {
            ElicitationControlTarget::DismissUrlButton { focus_handle } => Some(focus_handle),
            _ => None,
        })
    }
}

impl ElicitationFormSubmission {
    pub(crate) fn validate(
        &self,
        schema: &acp::ElicitationSchema,
    ) -> Result<IndexMap<String, acp::ElicitationContentValue>, HashMap<String, SharedString>> {
        let required = schema.required.as_deref().unwrap_or_default();
        let mut content = IndexMap::new();
        let mut errors = HashMap::default();

        for (name, property) in &schema.properties {
            let is_required = required.iter().any(|required| required == name);
            let Some(field) = self.fields.get(name) else {
                continue;
            };
            let pattern = self.v1_string_patterns.get(name).map(String::as_str);

            let field_content = match (property, field) {
                (
                    acp::ElicitationPropertySchema::String(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{} is required", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_string_value(
                            property_title(name, property),
                            schema,
                            pattern,
                            value,
                        )
                        .map(|()| Some(value.clone().into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::String(schema),
                    ElicitationFieldValue::SingleSelect { value },
                ) => {
                    if let Some(value) = value {
                        validate_single_select_value(property_title(name, property), schema, value)
                            .and_then(|()| {
                                validate_string_value(
                                    property_title(name, property),
                                    schema,
                                    pattern,
                                    value,
                                )
                            })
                            .map(|()| Some(value.clone().into()))
                    } else if is_required {
                        Err(format!("{} is required", property_title(name, property)).into())
                    } else {
                        Ok(None)
                    }
                }
                (
                    acp::ElicitationPropertySchema::Number(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    let value = value.trim();
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{} is required", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_number_value(property_title(name, property), schema, value)
                            .map(|parsed| Some(parsed.into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::Integer(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    let value = value.trim();
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{} is required", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_integer_value(property_title(name, property), schema, value)
                            .map(|parsed| Some(parsed.into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::Boolean(schema),
                    ElicitationFieldValue::Boolean(value),
                ) => {
                    if is_required || *value || schema.default.is_some() {
                        Ok(Some((*value).into()))
                    } else {
                        Ok(None)
                    }
                }
                (
                    acp::ElicitationPropertySchema::Array(schema),
                    ElicitationFieldValue::MultiSelect(selected),
                ) => {
                    let mut values = multi_select_options(schema)
                        .into_iter()
                        .filter_map(|option| {
                            selected.contains(&option.value).then_some(option.value)
                        })
                        .collect::<Vec<_>>();
                    values.sort();
                    if values.is_empty() && !is_required {
                        Ok(None)
                    } else if schema
                        .min_items
                        .is_some_and(|min_items| values.len() < min_items as usize)
                    {
                        Err(
                            format!("{} needs more selections", property_title(name, property))
                                .into(),
                        )
                    } else if schema
                        .max_items
                        .is_some_and(|max_items| values.len() > max_items as usize)
                    {
                        Err(
                            format!("{} has too many selections", property_title(name, property))
                                .into(),
                        )
                    } else {
                        Ok(Some(values.into()))
                    }
                }
                _ => Ok(None),
            };

            match field_content {
                Ok(Some(value)) => {
                    content.insert(name.clone(), value);
                }
                Ok(None) => {}
                Err(error) => {
                    errors.insert(name.clone(), error);
                }
            }
        }

        if errors.is_empty() {
            Ok(content)
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{KeyUpEvent, Keystroke, PlatformInput, TestAppContext, VisualTestContext};
    use std::cell::RefCell;

    struct TestElicitationView {
        elicitation: Elicitation,
        form_state: ElicitationFormState,
        focus_state: ElicitationFocusState,
        events: Rc<RefCell<Vec<String>>>,
    }

    impl TestElicitationView {
        fn new(schema: acp::ElicitationSchema, window: &mut Window, cx: &mut App) -> Self {
            let form_state = ElicitationFormState::new(&schema, window, cx);
            let elicitation = Elicitation {
                id: ElicitationEntryId("keyboard-test".into()),
                request: acp::CreateElicitationRequest::new(
                    acp::ElicitationFormMode::new(preview_request_scope(0), schema),
                    "Choose an answer.",
                ),
                v1_string_patterns: BTreeMap::new(),
                status: pending_status(),
            };
            let focus_state = ElicitationFocusState::new(
                &elicitation.request.mode,
                true,
                false,
                Some(&form_state),
                cx,
            );
            Self {
                form_state,
                focus_state,
                elicitation,
                events: Rc::default(),
            }
        }

        fn new_url(window: &mut Window, cx: &mut App) -> Self {
            let schema = acp::ElicitationSchema::new();
            let form_state = ElicitationFormState::new(&schema, window, cx);
            let elicitation = Elicitation {
                id: ElicitationEntryId("url-test".into()),
                request: acp::CreateElicitationRequest::new(
                    acp::ElicitationUrlMode::new(
                        preview_request_scope(1),
                        acp::ElicitationId::new("url-test"),
                        "https://example.com/authorize",
                    ),
                    "Authorize access.",
                ),
                v1_string_patterns: BTreeMap::new(),
                status: pending_status(),
            };
            let focus_state =
                ElicitationFocusState::new(&elicitation.request.mode, true, false, None, cx);
            Self {
                form_state,
                focus_state,
                elicitation,
                events: Rc::default(),
            }
        }

        fn editor(&self, field_name: &str) -> Entity<Editor> {
            match self.form_state.fields.get(field_name) {
                Some(ElicitationFieldState::Text(editor)) => editor.clone(),
                _ => panic!("expected a text field named {field_name}"),
            }
        }
    }

    impl Render for TestElicitationView {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let is_pending = matches!(self.elicitation.status, ElicitationStatus::Pending { .. });
            let is_accepted_url = matches!(
                (&self.elicitation.status, &self.elicitation.request.mode),
                (ElicitationStatus::Accepted, acp::ElicitationMode::Url(_))
            );
            self.focus_state.sync(
                &self.elicitation.request.mode,
                is_pending,
                is_accepted_url,
                Some(&self.form_state),
                cx,
            );
            let response_handler = |response: &'static str| -> RespondHandler {
                let events = self.events.clone();
                let expected_id = self.elicitation.id.clone();
                Rc::new(move |id, _, _| {
                    assert_eq!(id, expected_id);
                    events.borrow_mut().push(response.into());
                })
            };
            let handlers = ElicitationCardHandlers {
                on_submit: response_handler("submit"),
                on_decline: response_handler("decline"),
                on_cancel: response_handler("cancel"),
                on_dismiss_url: response_handler("dismiss"),
                on_escape: response_handler("escape"),
                on_open_url: {
                    let events = self.events.clone();
                    let expected_id = self.elicitation.id.clone();
                    Rc::new(move |id, url, _, _| {
                        assert_eq!(id, expected_id);
                        events.borrow_mut().push(format!("open: {url}"));
                    })
                },
                on_boolean_change: {
                    let events = self.events.clone();
                    Rc::new(move |_, name, value, _| {
                        events.borrow_mut().push(format!("{name}: {value}"));
                    })
                },
                on_single_select_change: {
                    let events = self.events.clone();
                    let view = cx.entity().downgrade();
                    Rc::new(move |_, name, value, cx| {
                        if let Some(value) = &value {
                            events.borrow_mut().push(format!("{name}: {value}"));
                        }
                        view.update(cx, |this, cx| {
                            this.form_state.set_single_select(&name, value);
                            cx.notify();
                        })
                        .ok();
                    })
                },
                on_multi_select_change: {
                    let events = self.events.clone();
                    Rc::new(move |_, name, value, selected, _| {
                        events
                            .borrow_mut()
                            .push(format!("{name}: {value} = {selected}"));
                    })
                },
                on_step_change: {
                    let view = cx.entity().downgrade();
                    Rc::new(move |_, direction, window, cx| {
                        view.update(cx, |this, cx| {
                            if this.form_state.step(direction) {
                                this.focus_state.focus_initial(
                                    Some(&mut this.form_state),
                                    window,
                                    cx,
                                );
                                cx.notify();
                            }
                        })
                        .ok();
                    })
                },
            };

            div()
                .key_context("AcpThread")
                .on_action(|_: &crate::CycleModeSelector, _, _| {
                    panic!("form navigation must not cycle the agent mode");
                })
                .on_action(|_: &zed_actions::agent::Chat, _, _| {
                    panic!("form submission must not send a chat message");
                })
                .on_action(|_: &crate::ScrollOutputLineUp, _, _| {
                    panic!("up inside elicitation must not scroll thread output");
                })
                .on_action(|_: &crate::ScrollOutputLineDown, _, _| {
                    panic!("down inside elicitation must not scroll thread output");
                })
                .on_action(|_: &menu::Cancel, _, _| {
                    panic!("escape inside elicitation must not cancel thread generation");
                })
                .child(
                    ElicitationCard::new(
                        0,
                        &self.elicitation,
                        "Claude Code".into(),
                        Some(&self.form_state),
                        Some(&self.focus_state),
                        handlers,
                    )
                    .render(window, cx),
                )
        }
    }

    fn init_keyboard_test(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(bindings);
        });
    }

    fn press_keys(cx: &mut VisualTestContext, keys: &str) {
        for key in keys.split_whitespace() {
            cx.simulate_keystrokes(key);
            cx.update(|window, cx| {
                // Click handlers activate buttons on key release, not key press.
                window.dispatch_event(
                    PlatformInput::KeyUp(KeyUpEvent {
                        keystroke: Keystroke::parse_with_os(key, cx.platform_info().os)
                            .expect("valid test keystroke"),
                    }),
                    cx,
                );
            });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn form_text_fields_submit_on_enter(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let cases = [
            (
                "other",
                acp::ElicitationSchema::new().string("other", true),
                "  My answer  ",
            ),
            (
                "count",
                acp::ElicitationSchema::new().property(
                    "count",
                    acp::IntegerPropertySchema::new(),
                    true,
                ),
                "2",
            ),
            (
                "amount",
                acp::ElicitationSchema::new().property(
                    "amount",
                    acp::NumberPropertySchema::new(),
                    true,
                ),
                "1.5",
            ),
        ];

        for (field_name, schema, value) in cases {
            let (view, cx) =
                cx.add_window_view(|window, cx| TestElicitationView::new(schema, window, cx));
            let (editor, events) =
                view.read_with(cx, |view, _| (view.editor(field_name), view.events.clone()));
            cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
            cx.simulate_input(value);
            press_keys(cx, "enter");
            assert_eq!(editor.read_with(cx, |editor, cx| editor.text(cx)), value);
            assert_eq!(*events.borrow(), ["submit"]);

            view.update(cx, |view, cx| {
                assert!(view.form_state.begin_submission(cx).is_some());
                cx.notify();
            });
            press_keys(cx, "enter");
            assert_eq!(events.borrow().len(), 1);
        }
    }

    #[gpui::test]
    fn form_tab_navigation_reaches_fields_and_actions(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new().enum_values(vec!["first".into()]),
                        false,
                    )
                    .string("other", false),
                window,
                cx,
            )
        });
        let (other, events) =
            view.read_with(cx, |view, _| (view.editor("other"), view.events.clone()));
        view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        let choice_focus =
            cx.update(|window, cx| window.focused(cx).expect("Choice should be focused"));

        press_keys(cx, "tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "shift-tab");
        cx.update(|window, _| assert!(choice_focus.is_focused(window)));

        press_keys(cx, "tab tab");
        let submit_focus =
            cx.update(|window, cx| window.focused(cx).expect("Submit should be focused"));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(submit_focus.is_focused(window)));
        press_keys(cx, "enter tab enter tab space");
        assert_eq!(
            *events.borrow(),
            ["choice: first", "submit", "decline", "cancel"]
        );

        press_keys(cx, "shift-tab space");
        assert_eq!(
            *events.borrow(),
            ["choice: first", "submit", "decline", "cancel", "decline"]
        );
        let decline_focus =
            cx.update(|window, cx| window.focused(cx).expect("Decline should be focused"));

        cx.update(|window, cx| window.focus(&submit_focus, cx));
        view.update(cx, |view, cx| {
            assert!(view.form_state.begin_submission(cx).is_some());
            cx.notify();
        });
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(decline_focus.is_focused(window)));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(decline_focus.is_focused(window)));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));

        view.update(cx, |view, cx| {
            view.form_state.set_errors(HashMap::default());
            cx.notify();
        });
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(submit_focus.is_focused(window)));
    }

    #[gpui::test]
    fn form_choices_are_keyboard_accessible(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("answer", false)
                    .property("boolean", acp::BooleanPropertySchema::new(), false)
                    .property(
                        "choice",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["first".into(), "second".into()]),
                        false,
                    )
                    .property(
                        "multiple",
                        acp::MultiSelectPropertySchema::new(vec!["first".into(), "second".into()]),
                        false,
                    ),
                window,
                cx,
            )
        });
        let (editor, events) =
            view.read_with(cx, |view, _| (view.editor("answer"), view.events.clone()));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        // Step 1 (text) -> Enter -> Step 2 (boolean) -> Space, Enter -> Step 3 (choice: auto-selects first)
        press_keys(cx, "enter space enter");
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("choice")
                .map(str::to_owned)),
            Some("first".to_string())
        );
        // Step 3 (choice) -> Down selects second, Enter -> Step 4 (multiple) -> Space, Tab, Space, Tab (Back), Tab (Submit), Enter
        press_keys(cx, "down enter space tab space tab tab enter");
        assert_eq!(
            *events.borrow(),
            [
                "boolean: true",
                "choice: second",
                "multiple: first = true",
                "multiple: second = true",
                "submit",
            ]
        );
    }

    #[gpui::test]
    fn form_arrows_navigate_and_wrap_without_scrolling_thread(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["first".into(), "second".into()]),
                        true,
                    )
                    .string("other", false),
                window,
                cx,
            )
        });
        let (editor, events) =
            view.read_with(cx, |view, _| (view.editor("other"), view.events.clone()));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));

        // Up from the text field moves to the second radio choice and selects it right away.
        press_keys(cx, "up");
        assert_eq!(*events.borrow(), ["choice: second"]);

        // Down returns to the text field; Down again moves to Submit; Right moves to Decline; Left returns to Submit.
        press_keys(cx, "down");
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
        press_keys(cx, "down right enter");
        assert_eq!(*events.borrow(), ["choice: second", "decline"]);

        // Wrapping: Right from Decline goes to Cancel; Down from Cancel wraps back to the first radio choice and selects it.
        press_keys(cx, "right down");
        assert_eq!(
            *events.borrow(),
            ["choice: second", "decline", "choice: first"]
        );
    }

    #[gpui::test]
    fn form_enter_submits_and_selects_radio_while_ctrl_enter_always_submits(
        cx: &mut TestAppContext,
    ) {
        init_keyboard_test(cx);

        // Boolean: Space toggles, Enter submits without toggling again.
        let (boolean_view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new().property(
                    "remember",
                    acp::BooleanPropertySchema::new(),
                    false,
                ),
                window,
                cx,
            )
        });
        let boolean_events = boolean_view.read_with(cx, |view, _| view.events.clone());
        boolean_view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        press_keys(cx, "space enter");
        assert_eq!(*boolean_events.borrow(), ["remember: true", "submit"]);

        // Multi-select: Space toggles, Enter submits without toggling again.
        let (multi_view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new().property(
                    "multiple",
                    acp::MultiSelectPropertySchema::new(vec!["alpha".into(), "beta".into()]),
                    false,
                ),
                window,
                cx,
            )
        });
        let multi_events = multi_view.read_with(cx, |view, _| view.events.clone());
        multi_view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        press_keys(cx, "down space enter");
        assert_eq!(*multi_events.borrow(), ["multiple: beta = true", "submit"]);

        // Single-select + optional free-text: Enter submits; Ctrl+Enter from Decline submits.
        let (choice_view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["first".into(), "second".into()]),
                        false,
                    )
                    .string("other", false),
                window,
                cx,
            )
        });
        let (editor, choice_events) =
            choice_view.read_with(cx, |view, _| (view.editor("other"), view.events.clone()));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        press_keys(cx, "up enter");
        assert_eq!(*choice_events.borrow(), ["choice: second", "submit"]);

        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        press_keys(cx, "down right ctrl-enter");
        assert_eq!(
            *choice_events.borrow(),
            ["choice: second", "submit", "submit"]
        );
    }

    #[gpui::test]
    fn form_escape_does_not_bubble_cancel_to_thread(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["first".into(), "second".into()]),
                        false,
                    )
                    .string("other", false),
                window,
                cx,
            )
        });
        let (editor, events) =
            view.read_with(cx, |view, _| (view.editor("other"), view.events.clone()));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));

        press_keys(cx, "escape");
        press_keys(cx, "up escape");
        assert_eq!(
            *events.borrow(),
            ["escape", "choice: second", "escape"],
            "escape should trigger on_escape without canceling the elicitation or thread"
        );
    }

    #[gpui::test]
    fn single_select_focus_immediately_selects_option(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new().enum_values(vec![
                            "first".into(),
                            "second".into(),
                            "third".into(),
                        ]),
                        false,
                    )
                    .property(
                        "multiple",
                        acp::MultiSelectPropertySchema::new(vec!["alpha".into()]),
                        false,
                    )
                    .property("remember", acp::BooleanPropertySchema::new(), false),
                window,
                cx,
            )
        });
        let events = view.read_with(cx, |view, _| view.events.clone());

        // Optional single-select starts unselected until focused.
        assert_eq!(
            view.read_with(cx, |view, _| {
                view.form_state
                    .single_select_value("choice")
                    .map(str::to_owned)
            }),
            None
        );

        // Focusing the card selects the first radio option immediately.
        view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        assert_eq!(
            view.read_with(cx, |view, _| {
                view.form_state
                    .single_select_value("choice")
                    .map(str::to_owned)
            }),
            Some("first".to_string())
        );

        // Navigating across radio options selects each focused option right away without Space,
        // while moving onto multi-select / boolean does not toggle them.
        press_keys(cx, "down down down down");
        assert_eq!(*events.borrow(), ["choice: second", "choice: third"]);
    }

    #[gpui::test]
    fn moving_focus_to_free_text_clears_preceding_optional_single_select(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["first".into(), "second".into()]),
                        false,
                    )
                    .string("other", false),
                window,
                cx,
            )
        });
        let editor = view.read_with(cx, |view, _| view.editor("other"));

        view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        assert_eq!(
            view.read_with(cx, |view, _| {
                view.form_state
                    .single_select_value("choice")
                    .map(str::to_owned)
            }),
            Some("first".to_string())
        );

        // Down selects second option.
        press_keys(cx, "down");
        assert_eq!(
            view.read_with(cx, |view, _| {
                view.form_state
                    .single_select_value("choice")
                    .map(str::to_owned)
            }),
            Some("second".to_string())
        );

        // Down moves into the free-text "other" field and clears the preceding optional radio selection.
        press_keys(cx, "down");
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
        assert_eq!(
            view.read_with(cx, |view, _| {
                view.form_state
                    .single_select_value("choice")
                    .map(str::to_owned)
            }),
            None
        );

        // Up moves back onto the last radio option and selects it again.
        press_keys(cx, "up");
        assert_eq!(
            view.read_with(cx, |view, _| {
                view.form_state
                    .single_select_value("choice")
                    .map(str::to_owned)
            }),
            Some("second".to_string())
        );
    }

    #[gpui::test]
    fn form_shift_enter_inserts_newline_in_free_text_and_never_submits(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["first".into(), "second".into()]),
                        false,
                    )
                    .string("other", false)
                    .property("count", acp::IntegerPropertySchema::new(), false),
                window,
                cx,
            )
        });
        let (other_editor, count_editor, events) = view.read_with(cx, |view, _| {
            (
                view.editor("other"),
                view.editor("count"),
                view.events.clone(),
            )
        });

        // Shift-Enter on a radio option must not submit.
        view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        press_keys(cx, "shift-enter");
        assert!(
            events.borrow().is_empty(),
            "shift-enter on radio option must not submit, got {:?}",
            *events.borrow()
        );

        // Shift-Enter in free-form text inserts a newline instead of submitting.
        cx.update(|window, cx| window.focus(&other_editor.focus_handle(cx), cx));
        cx.simulate_input("line 1");
        press_keys(cx, "shift-enter");
        cx.simulate_input("line 2");
        assert_eq!(
            other_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "line 1\nline 2"
        );
        assert!(
            events.borrow().is_empty(),
            "shift-enter in free-form text must not submit, got {:?}",
            *events.borrow()
        );

        // Up from line 2 moves to line 1 inside the editor; another Up leaves to the radio option.
        press_keys(cx, "up");
        cx.update(|window, cx| assert!(other_editor.focus_handle(cx).is_focused(window)));
        press_keys(cx, "up");
        cx.update(|window, cx| assert!(!other_editor.focus_handle(cx).is_focused(window)));

        // Advance to step 2 (single-line integer field): Shift-Enter must not submit or add a newline.
        press_keys(cx, "right");
        cx.update(|window, cx| assert!(count_editor.focus_handle(cx).is_focused(window)));
        cx.simulate_input("42");
        press_keys(cx, "shift-enter");
        assert_eq!(
            count_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "42"
        );

        // Shift-Enter on Back / Submit / Decline / Cancel buttons must not activate them.
        press_keys(
            cx,
            "down shift-enter right shift-enter right shift-enter right shift-enter",
        );
        assert!(
            !events
                .borrow()
                .iter()
                .any(|event| matches!(event.as_str(), "submit" | "decline" | "cancel")),
            "shift-enter on action buttons must not submit/decline/cancel, got {:?}",
            *events.borrow()
        );
    }

    #[gpui::test]
    fn url_card_keyboard_navigation_and_actions(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (url, cx) = cx.add_window_view(|window, cx| TestElicitationView::new_url(window, cx));
        let url_events = url.read_with(cx, |url, _| url.events.clone());

        cx.update(|window, cx| {
            let focus_state = url.read(cx).focus_state.clone();
            assert!(focus_state.focus_initial(None, window, cx));
        });

        press_keys(cx, "enter");
        assert_eq!(
            *url_events.borrow(),
            ["open: https://example.com/authorize", "submit"]
        );

        press_keys(cx, "right enter right enter right enter");
        assert_eq!(
            *url_events.borrow(),
            [
                "open: https://example.com/authorize",
                "submit",
                "decline",
                "cancel",
                "open: https://example.com/authorize",
                "submit",
            ]
        );

        // Ctrl+Enter from Cancel still opens and submits.
        press_keys(cx, "left ctrl-enter");
        assert_eq!(
            *url_events.borrow(),
            [
                "open: https://example.com/authorize",
                "submit",
                "decline",
                "cancel",
                "open: https://example.com/authorize",
                "submit",
                "open: https://example.com/authorize",
                "submit",
            ]
        );

        // Transition to Accepted URL: Open Again <-> Cancel (dismiss).
        url.update(cx, |url, cx| {
            url.elicitation.status = ElicitationStatus::Accepted;
            cx.notify();
        });
        cx.update(|window, cx| {
            let focus_state = url.read(cx).focus_state.clone();
            assert!(focus_state.focus_initial(None, window, cx));
        });
        press_keys(cx, "enter right enter escape");
        assert_eq!(
            *url_events.borrow(),
            [
                "open: https://example.com/authorize",
                "submit",
                "decline",
                "cancel",
                "open: https://example.com/authorize",
                "submit",
                "open: https://example.com/authorize",
                "submit",
                "open: https://example.com/authorize",
                "dismiss",
                "escape",
            ]
        );
    }

    #[gpui::test]
    fn multi_question_keyboard_navigation_preserves_answers_across_steps(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "q1",
                        acp::StringPropertySchema::new().enum_values(vec![
                            "opt1".into(),
                            "opt2".into(),
                            "opt3".into(),
                        ]),
                        false,
                    )
                    .string("q1_other", false)
                    .property(
                        "q2",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["alpha".into(), "beta".into()]),
                        false,
                    )
                    .string("q2_other", false),
                window,
                cx,
            )
        });
        let (q1_other, events) =
            view.read_with(cx, |view, _| (view.editor("q1_other"), view.events.clone()));

        view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q1")
                .map(str::to_owned)),
            Some("opt1".to_string())
        );

        // Enter on question 1 advances to question 2 without submitting or changing q1.
        press_keys(cx, "enter");
        assert!(
            !events.borrow().iter().any(|event| event == "submit"),
            "enter on non-final question must advance instead of submitting, got {:?}",
            *events.borrow()
        );
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q1")
                .map(str::to_owned)),
            Some("opt1".to_string())
        );
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q2")
                .map(str::to_owned)),
            Some("alpha".to_string())
        );

        // Select beta on question 2, then press Left to return to question 1.
        press_keys(cx, "down left");
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q1")
                .map(str::to_owned)),
            Some("opt1".to_string())
        );
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q2")
                .map(str::to_owned)),
            Some("beta".to_string())
        );

        // Move into q1_other (clearing q1), type custom text, verify Left/Right move cursor
        // inside the editor rather than switching steps, then press Enter to advance.
        press_keys(cx, "down down down");
        cx.update(|window, cx| assert!(q1_other.focus_handle(cx).is_focused(window)));
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q1")
                .map(str::to_owned)),
            None
        );
        cx.simulate_input("custom");
        press_keys(cx, "left left");
        cx.update(|window, cx| assert!(q1_other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "enter");

        // Back on question 2: beta is still selected. Pressing Left returns to q1_other
        // without re-selecting opt1.
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q2")
                .map(str::to_owned)),
            Some("beta".to_string())
        );
        press_keys(cx, "left");
        cx.update(|window, cx| assert!(q1_other.focus_handle(cx).is_focused(window)));
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q1")
                .map(str::to_owned)),
            None
        );

        // Enter advances to question 2, and Enter on the final question submits.
        press_keys(cx, "enter enter");
        assert_eq!(
            events
                .borrow()
                .iter()
                .filter(|event| event.as_str() == "submit")
                .count(),
            1,
            "expected exactly one submit on the final question, got {:?}",
            *events.borrow()
        );
        assert_eq!(
            q1_other.read_with(cx, |editor, cx| editor.text(cx)),
            "custom"
        );
        assert_eq!(
            view.read_with(cx, |view, _| view
                .form_state
                .single_select_value("q2")
                .map(str::to_owned)),
            Some("beta".to_string())
        );
    }

    #[gpui::test]
    fn multi_question_steps_pair_choice_with_optional_free_text(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (_view, cx) = cx.add_window_view(|window, cx| {
            let single_question = ElicitationFormState::new(
                &acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new().enum_values(vec!["a".into(), "b".into()]),
                        false,
                    )
                    .string("other", false),
                window,
                cx,
            );
            assert!(!single_question.is_multi_step());
            assert_eq!(single_question.step_count(), 1);

            let multi_select_with_other = ElicitationFormState::new(
                &acp::ElicitationSchema::new()
                    .property(
                        "tags",
                        acp::MultiSelectPropertySchema::new(vec!["a".into(), "b".into()]),
                        false,
                    )
                    .string("tags_other", false),
                window,
                cx,
            );
            assert!(!multi_select_with_other.is_multi_step());
            assert_eq!(multi_select_with_other.step_count(), 1);

            let choice_plus_required_text = ElicitationFormState::new(
                &acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new().enum_values(vec!["a".into(), "b".into()]),
                        false,
                    )
                    .string("required_text", true),
                window,
                cx,
            );
            assert!(choice_plus_required_text.is_multi_step());
            assert_eq!(choice_plus_required_text.step_count(), 2);

            let choice_plus_formatted_string = ElicitationFormState::new(
                &acp::ElicitationSchema::new()
                    .property(
                        "choice",
                        acp::StringPropertySchema::new().enum_values(vec!["a".into(), "b".into()]),
                        false,
                    )
                    .property("email", acp::StringPropertySchema::email(), false),
                window,
                cx,
            );
            assert!(choice_plus_formatted_string.is_multi_step());
            assert_eq!(choice_plus_formatted_string.step_count(), 2);

            let mixed_form = ElicitationFormState::new(
                &acp::ElicitationSchema::new()
                    .string("name", true)
                    .property(
                        "env",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["prod".into(), "dev".into()]),
                        true,
                    )
                    .property(
                        "scopes",
                        acp::MultiSelectPropertySchema::new(vec!["read".into(), "write".into()]),
                        false,
                    )
                    .string("scopes_other", false)
                    .property("remember", acp::BooleanPropertySchema::new(), false),
                window,
                cx,
            );
            assert!(mixed_form.is_multi_step());
            assert_eq!(mixed_form.step_count(), 4);
            assert_eq!(mixed_form.step_index_for_field("name"), Some(0));
            assert_eq!(mixed_form.step_index_for_field("env"), Some(1));
            assert_eq!(mixed_form.step_index_for_field("scopes"), Some(2));
            assert_eq!(mixed_form.step_index_for_field("scopes_other"), Some(2));
            assert_eq!(mixed_form.step_index_for_field("remember"), Some(3));

            TestElicitationView::new(acp::ElicitationSchema::new(), window, cx)
        });
        let _ = cx;
    }

    #[gpui::test]
    fn multi_question_back_next_buttons_and_ctrl_enter_behavior(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "q1",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["one".into(), "two".into()]),
                        true,
                    )
                    .property(
                        "q2",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["yes".into(), "no".into()]),
                        true,
                    ),
                window,
                cx,
            )
        });
        let events = view.read_with(cx, |view, _| view.events.clone());

        view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.form_state.current_step()),
            0
        );

        // Left on step 1 clamps to step 1.
        press_keys(cx, "left");
        assert_eq!(
            view.read_with(cx, |view, _| view.form_state.current_step()),
            0
        );

        // Step 1: Down past both options skips disabled Back and lands on Next;
        // Left/Right in action bar skips disabled Back.
        press_keys(cx, "down down");
        let next_focus = view.read_with(cx, |view, _| {
            view.focus_state
                .next_step_button_focus_handle()
                .cloned()
                .expect("next focus handle")
        });
        let decline_focus = view.read_with(cx, |view, _| {
            view.focus_state
                .decline_button_focus_handle()
                .cloned()
                .expect("decline focus handle")
        });
        let cancel_focus = view.read_with(cx, |view, _| {
            view.focus_state
                .cancel_button_focus_handle()
                .cloned()
                .expect("cancel focus handle")
        });
        let back_focus = view.read_with(cx, |view, _| {
            view.focus_state
                .previous_step_button_focus_handle()
                .cloned()
                .expect("back focus handle")
        });
        let submit_focus = view.read_with(cx, |view, _| {
            view.focus_state
                .accept_button_focus_handle()
                .cloned()
                .expect("submit focus handle")
        });
        cx.update(|window, _| assert!(next_focus.is_focused(window)));
        press_keys(cx, "left");
        cx.update(|window, _| assert!(cancel_focus.is_focused(window)));
        press_keys(cx, "right");
        cx.update(|window, _| assert!(next_focus.is_focused(window)));

        // Ctrl+Enter on step 1 advances to step 2 instead of submitting.
        press_keys(cx, "ctrl-enter");
        assert_eq!(
            view.read_with(cx, |view, _| view.form_state.current_step()),
            1
        );
        assert!(
            !events.borrow().iter().any(|event| event == "submit"),
            "ctrl-enter on non-final step must not submit, got {:?}",
            *events.borrow()
        );

        // Right on last step clamps to last step.
        press_keys(cx, "right");
        assert_eq!(
            view.read_with(cx, |view, _| view.form_state.current_step()),
            1
        );

        // Step 2: Down past options reaches Back, then Right reaches Submit, then Left returns to Back.
        press_keys(cx, "down down");
        cx.update(|window, _| assert!(back_focus.is_focused(window)));
        press_keys(cx, "right");
        cx.update(|window, _| assert!(submit_focus.is_focused(window)));
        press_keys(cx, "left enter");
        assert_eq!(
            view.read_with(cx, |view, _| view.form_state.current_step()),
            0
        );

        // Returning to step 1 focuses the previously selected second option ("two"),
        // so one Down lands on Next; activating Next returns to step 2 ("no"), where
        // one Down lands on Back and two Rights reach Decline.
        press_keys(cx, "down");
        cx.update(|window, _| assert!(next_focus.is_focused(window)));
        press_keys(cx, "enter");
        assert_eq!(
            view.read_with(cx, |view, _| view.form_state.current_step()),
            1
        );
        press_keys(cx, "down right right");
        cx.update(|window, _| assert!(decline_focus.is_focused(window)));
        press_keys(cx, "ctrl-enter");
        assert_eq!(
            events
                .borrow()
                .iter()
                .filter(|event| event.as_str() == "submit")
                .count(),
            1
        );
    }

    #[gpui::test]
    fn multi_question_validation_error_jumps_to_first_error_step(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("first", true)
                    .string("second", true),
                window,
                cx,
            )
        });
        let (first, second) =
            view.read_with(cx, |view, _| (view.editor("first"), view.editor("second")));

        view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus_state
                    .focus_initial(Some(&mut view.form_state), window, cx)
            );
            cx.notify();
        });
        cx.update(|window, cx| assert!(first.focus_handle(cx).is_focused(window)));

        // Navigate freely to step 2 while step 1 is still empty.
        press_keys(cx, "enter");
        assert_eq!(
            view.read_with(cx, |view, _| view.form_state.current_step()),
            1
        );
        cx.update(|window, cx| assert!(second.focus_handle(cx).is_focused(window)));
        cx.simulate_input("valid");

        // Validate full form and jump to first error step.
        view.update_in(cx, |view, window, cx| {
            let acp::ElicitationMode::Form(mode) = &view.elicitation.request.mode else {
                panic!("expected form mode");
            };
            let errors = view
                .form_state
                .collect(&mode.requested_schema, cx)
                .expect_err("missing first field should fail validation");
            view.focus_state
                .focus_first_error(&errors, Some(&mut view.form_state), window, cx);
            view.form_state.set_errors(errors);
            cx.notify();
        });

        assert_eq!(
            view.read_with(cx, |view, _| view.form_state.current_step()),
            0
        );
        cx.update(|window, cx| assert!(first.focus_handle(cx).is_focused(window)));
    }

    #[test]
    fn string_validation_rejects_email_format_mismatch() {
        let schema = acp::StringPropertySchema::email();

        validate_string_value("Email".into(), &schema, None, "user@example.com")
            .expect("valid email should be accepted");
        assert_eq!(
            validate_string_value("Email".into(), &schema, None, "not-an-email")
                .expect_err("invalid email should be rejected")
                .to_string(),
            "Email must be an email address"
        );

        let format = acp::StringFormat::Other("future-email".into());
        assert_eq!(string_format_json_name(&format), None);
        assert_eq!(string_format_label(&format), None);
        let schema = acp::StringPropertySchema::new().format(format);
        validate_string_value("Email".into(), &schema, None, "not-an-email")
            .expect("unknown formats should be annotations");

        let pattern = Some("^prod-[0-9]+$");
        validate_string_value("Email".into(), &schema, pattern, "prod-42")
            .expect("known constraints should still apply alongside unknown formats");
        assert_eq!(
            validate_string_value("Email".into(), &schema, pattern, "not-an-email")
                .expect_err("unknown formats should not bypass known constraints")
                .to_string(),
            "Email does not match the requested pattern"
        );
    }

    #[test]
    fn string_validation_only_uses_v1_patterns() {
        use acp_thread::elicitation::{ElicitationRequest, request_from_v1};

        let request = serde_json::json!({
            "mode": "form",
            "sessionId": "session",
            "message": "Choose an environment",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "environment": { "type": "string", "minLength": 3, "pattern": "^prod-[0-9]+$" }
                }
            }
        });
        let legacy = request_from_v1(serde_json::from_value(request.clone()).expect("v1 request"))
            .expect("converted v1 request");
        let current = ElicitationRequest::from(
            serde_json::from_value::<acp::CreateElicitationRequest>(request).expect("v2 request"),
        );
        for (request, accepts_other_environment) in [(legacy, false), (current, true)] {
            let acp::ElicitationMode::Form(mode) = request.request.mode else {
                panic!("expected form");
            };
            let mut submission = ElicitationFormSubmission {
                fields: HashMap::default(),
                v1_string_patterns: Arc::new(request.v1_string_patterns),
            };
            for (value, valid) in [
                ("prod-42", true),
                ("dev-42", accepts_other_environment),
                ("x", false),
            ] {
                submission.fields.insert(
                    "environment".into(),
                    ElicitationFieldValue::Text(value.into()),
                );
                assert_eq!(submission.validate(&mode.requested_schema).is_ok(), valid);
            }
        }
    }

    #[test]
    fn string_validation_supports_bounded_advanced_patterns() {
        let schema = acp::StringPropertySchema::new();
        let pattern = Some(r"^prod-(?=[0-9]+$)([0-9])\1$");

        validate_string_value("Environment".into(), &schema, pattern, "prod-44")
            .expect("lookahead and backreference should be accepted");
        assert_eq!(
            validate_string_value("Environment".into(), &schema, pattern, "prod-45")
                .expect_err("backreference mismatch should be rejected")
                .to_string(),
            "Environment does not match the requested pattern"
        );
    }

    #[test]
    fn string_validation_rejects_patterns_outside_resource_limits() {
        let schema = acp::StringPropertySchema::new();
        let oversized_pattern = "a".repeat(MAX_ELICITATION_PATTERN_BYTES + 1);
        assert_eq!(
            validate_string_value("Value".into(), &schema, Some(&oversized_pattern), "a")
                .expect_err("oversized pattern should be rejected")
                .to_string(),
            "Value has an invalid validation pattern"
        );

        let oversized_value = "a".repeat(MAX_ELICITATION_PATTERN_INPUT_BYTES + 1);
        assert_eq!(
            validate_string_value("Value".into(), &schema, Some(".*"), &oversized_value)
                .expect_err("oversized pattern input should be rejected")
                .to_string(),
            "Value is too long to validate safely"
        );
    }

    #[test]
    fn number_validation_rejects_non_finite_values() {
        let schema = acp::NumberPropertySchema::new();

        assert_eq!(
            validate_number_value("Amount".into(), &schema, "42.5")
                .expect("finite number should be accepted"),
            42.5
        );

        for value in ["NaN", "inf", "-inf", "1e309"] {
            assert_eq!(
                validate_number_value("Amount".into(), &schema, value)
                    .expect_err("non-finite number should be rejected")
                    .to_string(),
                "Amount must be a finite number"
            );
        }
    }

    #[test]
    fn should_render_pending_and_accepted_url_elicitations() {
        let pending = Elicitation {
            id: ElicitationEntryId("pending".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationFormMode::new(
                    preview_request_scope(0),
                    acp::ElicitationSchema::new(),
                ),
                "Review this request.",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: pending_status(),
        };
        assert!(should_render_elicitation(&pending));

        let accepted_url = Elicitation {
            id: ElicitationEntryId("accepted-url".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationUrlMode::new(
                    preview_request_scope(1),
                    acp::ElicitationId::new("accepted-url"),
                    "https://auth.example.com/device",
                ),
                "Authorize Zed in your browser.",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: ElicitationStatus::Accepted,
        };
        assert!(should_render_elicitation(&accepted_url));

        let accepted_form = Elicitation {
            id: ElicitationEntryId("accepted-form".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationFormMode::new(
                    preview_request_scope(2),
                    acp::ElicitationSchema::new(),
                ),
                "Review this request.",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: ElicitationStatus::Accepted,
        };
        assert!(!should_render_elicitation(&accepted_form));

        let pending_unknown = Elicitation {
            id: ElicitationEntryId("pending-unknown".into()),
            request: acp::CreateElicitationRequest::new(
                acp::OtherElicitationMode::new("future", preview_request_scope(3), IndexMap::new()),
                "Use a future input mode.",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: pending_status(),
        };
        assert!(!should_render_elicitation(&pending_unknown));
    }

    #[test]
    fn url_host_presentation_highlights_destination_and_suspicious_idn() {
        assert_eq!(
            url_host_presentation("https://auth.example.com/device"),
            Some(UrlHostPresentation {
                host: "auth.example.com".to_string(),
                suspicious_decoded_host: None,
            })
        );
        assert_eq!(
            url_host_presentation("https://xn--pple-43d.com/device"),
            Some(UrlHostPresentation {
                host: "xn--pple-43d.com".to_string(),
                suspicious_decoded_host: Some("\u{0430}pple.com".to_string()),
            })
        );
    }

    #[test]
    fn display_url_segments_never_elide_url_characters() {
        let url = format!(
            "https://auth.example.com/oauth/authorize?state={}",
            "a".repeat(MAX_URL_DISPLAY_SEGMENT_CHARS * 2)
        );

        let display_url_segments = display_url_segments(&url)
            .into_iter()
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>();
        assert!(display_url_segments.len() > 1);
        assert!(
            !display_url_segments
                .iter()
                .any(|segment| segment.contains('…'))
        );
        assert!(
            display_url_segments
                .iter()
                .all(|segment| segment.chars().count() <= MAX_URL_DISPLAY_SEGMENT_CHARS)
        );
        assert_eq!(display_url_segments.concat(), url);
    }

    #[test]
    fn display_url_segments_use_larger_url_boundaries() {
        let url = "https://auth.example.com/oauth/authorize?client_id=zed-desktop&scope=repository";

        let display_url_segments = display_url_segments(url)
            .into_iter()
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>();
        assert_eq!(display_url_segments.concat(), url);
        assert_eq!(display_url_segments[0], "https://auth.example.com/");
        assert!(
            display_url_segments
                .iter()
                .any(|segment| segment.ends_with('?'))
        );
        assert!(
            display_url_segments
                .iter()
                .any(|segment| segment.ends_with('&'))
        );
    }

    #[test]
    fn single_select_options_include_titled_descriptions() {
        let schema = acp::StringPropertySchema::new().one_of(vec![
            acp::EnumOption::new("production", "Production").description("Use live resources"),
        ]);

        let options = single_select_options(&schema);

        let [option] = options.as_slice() else {
            panic!("expected one option, got {}", options.len());
        };
        assert_eq!(option.value, "production");
        assert_eq!(option.label.to_string(), "Production");
        assert_eq!(
            option
                .description
                .as_ref()
                .map(|description| description.to_string()),
            Some("Use live resources".to_string())
        );
    }

    #[test]
    fn multi_select_options_include_titled_descriptions() {
        let schema = acp::MultiSelectPropertySchema::titled(vec![
            acp::EnumOption::new("repository", "Repository Access")
                .description("Read and update repositories"),
        ]);

        let options = multi_select_options(&schema);

        let [option] = options.as_slice() else {
            panic!("expected one option, got {}", options.len());
        };
        assert_eq!(option.value, "repository");
        assert_eq!(option.label.to_string(), "Repository Access");
        assert_eq!(
            option
                .description
                .as_ref()
                .map(|description| description.to_string()),
            Some("Read and update repositories".to_string())
        );
    }

    #[gpui::test]
    async fn form_state_preserves_string_whitespace(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        let metadata = |level: &str| {
            serde_json::Map::from_iter([(
                "fixture".into(),
                serde_json::json!({"level": level, "nested": [null, {"enabled": true}]}),
            )])
        };
        let mut scopes = acp::MultiSelectPropertySchema::titled(vec![
            acp::EnumOption::new("repository", "Repository")
                .description("Read repositories")
                .meta(metadata("item-choice")),
        ])
        .default_value(vec!["repository".into()])
        .meta(metadata("array-property"));
        let acp::MultiSelectItems::Titled(items) = &mut scopes.items else {
            panic!("expected titled items");
        };
        items.meta = Some(metadata("items"));
        let schema = acp::ElicitationSchema::new()
            .meta(metadata("schema"))
            .property(
                "token",
                acp::StringPropertySchema::new()
                    .title("Token")
                    .default_value("  secret  ")
                    .format(acp::StringFormat::Other("future-token".into()))
                    .meta(metadata("string-property")),
                true,
            )
            .property(
                "environment",
                acp::StringPropertySchema::new()
                    .one_of(vec![
                        acp::EnumOption::new("production", "Production")
                            .description("Use live resources")
                            .meta(metadata("choice")),
                    ])
                    .meta(metadata("select-property")),
                true,
            )
            .property("scopes", scopes, true);
        let request = acp::CreateElicitationRequest::new(
            acp::ElicitationFormMode::new(preview_request_scope(0), schema),
            "Provide a token and access choices",
        )
        .meta(metadata("request"));
        let expected_content = IndexMap::from([
            (
                "token".into(),
                acp::ElicitationContentValue::from("  secret  "),
            ),
            (
                "environment".into(),
                acp::ElicitationContentValue::from("production"),
            ),
            (
                "scopes".into(),
                acp::ElicitationContentValue::from(vec!["repository".to_string()]),
            ),
        ]);
        let store = cx.update(|cx| cx.new(|_| acp_thread::ElicitationStore::default()));
        let (elicitation_id, response_task) = store.update(cx, |store, cx| {
            store
                .request_elicitation_with_id(request.clone(), cx)
                .expect("form request should be accepted")
        });

        cx.add_window(|window, cx| {
            let schema = store.read_with(cx, |store, _cx| {
                let (_, elicitation) = store.elicitation(&elicitation_id).expect("stored form");
                assert_eq!(elicitation.request, request);
                let acp::ElicitationMode::Form(mode) = &elicitation.request.mode else {
                    panic!("expected form mode");
                };
                mode.requested_schema.clone()
            });
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            assert!(matches!(
                form_state.fields.get("token"),
                Some(ElicitationFieldState::Text(_))
            ));
            let submission = form_state
                .begin_submission(cx)
                .expect("submission should start");
            let content = submission
                .validate(&schema)
                .expect("unknown format annotations should not reject valid existing fields");
            assert_eq!(
                content.keys().collect::<Vec<_>>(),
                ["token", "environment", "scopes"]
            );
            assert!(form_state.validation_matches_current_values(&submission, cx));
            assert_eq!(content, expected_content);
            store.update(cx, |store, cx| {
                store.respond_to_elicitation(
                    &elicitation_id,
                    acp::CreateElicitationResponse::new(acp::ElicitationAction::Accept(
                        acp::ElicitationAcceptAction::new().content(content),
                    )),
                    cx,
                );
                let (_, elicitation) = store.elicitation(&elicitation_id).expect("submitted form");
                assert_eq!(elicitation.request, request);
                assert!(matches!(elicitation.status, ElicitationStatus::Accepted));
            });

            Editor::single_line(window, cx)
        });
        assert_eq!(
            response_task.await,
            acp::CreateElicitationResponse::new(acp::ElicitationAction::Accept(
                acp::ElicitationAcceptAction::new().content(expected_content),
            ))
        );
    }

    #[gpui::test]
    fn form_state_prevents_duplicate_submissions(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().string("name", true);
            let mut form_state = ElicitationFormState::new(&schema, window, cx);

            assert!(form_state.begin_submission(cx).is_some());
            assert!(form_state.begin_submission(cx).is_none());

            form_state.set_errors(HashMap::default());
            assert!(form_state.begin_submission(cx).is_some());

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_discards_validation_for_stale_values(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "name",
                acp::StringPropertySchema::new().default_value("before"),
                true,
            );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            let submission = form_state
                .begin_submission(cx)
                .expect("first submission should start");
            let editor = match form_state.fields.get("name") {
                Some(ElicitationFieldState::Text(editor)) => editor.clone(),
                _ => panic!("expected a text field"),
            };

            editor.update(cx, |editor, cx| editor.set_text("after", window, cx));

            assert!(!form_state.validation_matches_current_values(&submission, cx));
            assert!(form_state.begin_submission(cx).is_some());

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_discards_invalid_optional_single_select_default(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("Environment")
                    .enum_values(vec!["production".to_string(), "staging".to_string()])
                    .default_value("development"),
                false,
            );
            let form_state = ElicitationFormState::new(&schema, window, cx);
            let content = form_state
                .collect(&schema, cx)
                .expect("invalid optional default should be ignored");

            assert_eq!(content.get("environment"), None);

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_skips_unrenderable_optional_properties_and_invalid_defaults(
        cx: &mut TestAppContext,
    ) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema: acp::ElicitationSchema = serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "when": {"type": "_future"},
                    "labels": {"type": "array", "items": {"type": "_future"}},
                    "code": {"type": "string", "minLength": 4, "default": "abc"},
                    "count": {"type": "integer", "minimum": 1, "default": 0},
                    "ratio": {"type": "number", "maximum": 1, "default": 2},
                    "tags": {
                        "type": "array",
                        "items": {"type": "string", "enum": ["a", "b"]},
                        "default": ["a", "c"],
                    },
                },
            }))
            .expect("form schema");
            let form_state = ElicitationFormState::new(&schema, window, cx);
            assert!(!form_state.fields.contains_key("when"));
            assert!(!form_state.fields.contains_key("labels"));
            let content = form_state
                .collect(&schema, cx)
                .expect("invalid defaults should be ignored");

            assert!(content.is_empty(), "{content:?}");

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_replaces_invalid_required_single_select_default(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("Environment")
                    .enum_values(vec!["production".to_string(), "staging".to_string()])
                    .default_value("development"),
                true,
            );
            let form_state = ElicitationFormState::new(&schema, window, cx);
            let content = form_state
                .collect(&schema, cx)
                .expect("required select should use the first valid choice");

            assert_eq!(
                content.get("environment"),
                Some(&acp::ElicitationContentValue::String(
                    "production".to_string()
                ))
            );

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_rejects_invalid_single_select_value(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("Environment")
                    .enum_values(vec!["production".to_string(), "staging".to_string()]),
                false,
            );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            form_state.set_single_select("environment", Some("development".to_string()));

            let errors = form_state
                .collect(&schema, cx)
                .expect_err("invalid selected value should be rejected");
            assert_eq!(
                errors
                    .get("environment")
                    .expect("environment should have an error")
                    .to_string(),
                "Environment must be one of the provided options"
            );

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_reports_all_validation_errors(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new()
                .string("account", true)
                .property(
                    "age",
                    acp::IntegerPropertySchema::new().title("Age").minimum(18),
                    true,
                )
                .property(
                    "environment",
                    acp::StringPropertySchema::new()
                        .title("Environment")
                        .enum_values(vec!["production".to_string(), "staging".to_string()]),
                    false,
                );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            if let Some(ElicitationFieldState::Text(editor)) = form_state.fields.get("age") {
                editor.update(cx, |editor, cx| editor.set_text("abc", window, cx));
            }
            form_state.set_single_select("environment", Some("development".to_string()));

            let errors = form_state
                .collect(&schema, cx)
                .expect_err("all invalid fields should be reported");
            assert_eq!(
                errors
                    .get("account")
                    .expect("account should have an error")
                    .to_string(),
                "account is required"
            );
            assert_eq!(
                errors
                    .get("age")
                    .expect("age should have an error")
                    .to_string(),
                "Age must be an integer"
            );
            assert_eq!(
                errors
                    .get("environment")
                    .expect("environment should have an error")
                    .to_string(),
                "Environment must be one of the provided options"
            );

            Editor::single_line(window, cx)
        });
    }
}

#[derive(RegisterComponent)]
pub struct ElicitationCardPreview;

impl Component for ElicitationCardPreview {
    fn scope() -> ComponentScope {
        ComponentScope::Agent
    }

    fn description() -> &'static str {
        "ACP elicitation request cards as rendered in the agent panel."
    }

    fn preview(window: &mut Window, cx: &mut App) -> AnyElement {
        v_flex()
            .gap_6()
            .children([
                example_group_with_title(
                    "Form Requests",
                    vec![
                        single_example(
                            "Pending Form",
                            render_form_preview(0, pending_status(), &[], window, cx),
                        )
                        .width(px(640.)),
                        single_example(
                            "Validation Errors",
                            render_form_preview(
                                1,
                                pending_status(),
                                &[
                                    ("account_name", "Account name is required"),
                                    ("environment", "Choose an environment"),
                                    ("scopes", "Choose at least one access scope"),
                                ],
                                window,
                                cx,
                            ),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
                example_group_with_title(
                    "URL Requests",
                    vec![
                        single_example(
                            "URL Consent",
                            render_url_preview(3, pending_status(), window, cx),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
                example_group_with_title(
                    "Terminal States",
                    vec![
                        single_example(
                            "Declined",
                            render_form_preview(6, ElicitationStatus::Declined, &[], window, cx),
                        )
                        .width(px(640.)),
                        single_example(
                            "Canceled",
                            render_form_preview(7, ElicitationStatus::Canceled, &[], window, cx),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
            ])
            .into_any_element()
    }
}

fn render_form_preview(
    entry_ix: usize,
    status: ElicitationStatus,
    field_errors: &[(&'static str, &'static str)],
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let request = acp::CreateElicitationRequest::new(
        acp::ElicitationFormMode::new(preview_request_scope(entry_ix), preview_form_schema()),
        "Choose how Zed should connect to this account.",
    );
    let mut form_state = matches!(status, ElicitationStatus::Pending { .. }).then(|| {
        let acp::ElicitationMode::Form(mode) = &request.mode else {
            unreachable!();
        };
        ElicitationFormState::new(&mode.requested_schema, window, cx)
    });
    if let Some(form_state) = &mut form_state {
        for (field_name, error) in field_errors {
            form_state.set_field_error(*field_name, *error);
        }
    }

    render_preview_card(entry_ix, request, status, form_state.as_ref(), window, cx)
}

fn preview_url() -> &'static str {
    "https://auth.example.com/oauth/authorize?client_id=zed-desktop&redirect_uri=zed%3A%2F%2Fagent%2Facp%2Fcallback&scope=profile%20repository%20terminal&state=9b8b0a873a1e4b57b7f9f7b6d2d3d0f4"
}

fn render_url_preview(
    entry_ix: usize,
    status: ElicitationStatus,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let request = acp::CreateElicitationRequest::new(
        acp::ElicitationUrlMode::new(
            preview_request_scope(entry_ix),
            acp::ElicitationId::new(format!("preview-url-{entry_ix}")),
            preview_url(),
        ),
        "Authorize Zed in your browser to finish signing in.",
    );

    render_preview_card(entry_ix, request, status, None, window, cx)
}

fn render_preview_card(
    entry_ix: usize,
    request: acp::CreateElicitationRequest,
    status: ElicitationStatus,
    form_state: Option<&ElicitationFormState>,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let elicitation = Elicitation {
        id: ElicitationEntryId(format!("preview-elicitation-{entry_ix}").into()),
        request,
        v1_string_patterns: BTreeMap::new(),
        status,
    };

    div()
        .w_full()
        .max_w(px(640.))
        .child(
            ElicitationCard::new(
                entry_ix,
                &elicitation,
                "Example Agent".into(),
                form_state,
                None,
                ElicitationCardHandlers::noop(),
            )
            .render(window, cx),
        )
        .into_any_element()
}

fn pending_status() -> ElicitationStatus {
    let (respond_tx, _response_rx) = oneshot::channel();
    ElicitationStatus::Pending { respond_tx }
}

fn preview_request_scope(index: usize) -> acp::ElicitationRequestScope {
    acp::ElicitationRequestScope::new(acp::RequestId::Number(index as i64))
}

fn preview_form_schema() -> acp::ElicitationSchema {
    acp::ElicitationSchema::new()
        .property(
            "account_name",
            acp::StringPropertySchema::new()
                .title("Account Name")
                .description("Used to label this connection in the agent panel.")
                .default_value("Work"),
            true,
        )
        .property(
            "environment",
            acp::StringPropertySchema::new()
                .title("Environment")
                .description("Select the environment this credential should target.")
                .one_of(vec![
                    acp::EnumOption::new("production", "Production")
                        .description("Use the live account and production resources."),
                    acp::EnumOption::new("staging", "Staging")
                        .description("Validate changes against staging data first."),
                    acp::EnumOption::new("development", "Development"),
                ])
                .default_value("staging"),
            true,
        )
        .property(
            "scopes",
            acp::MultiSelectPropertySchema::titled(vec![
                acp::EnumOption::new("profile", "Profile")
                    .description("Read account identity and basic profile details."),
                acp::EnumOption::new("repository", "Repository Access")
                    .description("Read and update repositories connected to this account."),
                acp::EnumOption::new("terminal", "Terminal Commands"),
            ])
            .title("Access")
            .description("Choose what the agent can use for this authorization.")
            .min_items(1)
            .default_value(vec!["profile".to_string(), "repository".to_string()]),
            true,
        )
        .property(
            "remember",
            acp::BooleanPropertySchema::new()
                .title("Remember Authorization")
                .description("Store this authorization for future sessions.")
                .default_value(true),
            false,
        )
}

fn single_select_options(schema: &acp::StringPropertySchema) -> Vec<ElicitationOption> {
    if let Some(options) = &schema.one_of {
        return options
            .iter()
            .map(|option| ElicitationOption {
                value: option.value.clone(),
                label: SharedString::from(option.title.clone()),
                description: option.description.clone().map(SharedString::from),
            })
            .collect();
    }

    schema
        .enum_values
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|value| ElicitationOption {
            value: value.clone(),
            label: SharedString::from(value.clone()),
            description: None,
        })
        .collect()
}

fn single_select_default_value(
    schema: &acp::StringPropertySchema,
    options: &[ElicitationOption],
) -> Option<String> {
    schema
        .default
        .as_ref()
        .filter(|default| {
            options
                .iter()
                .any(|option| option.value.as_str() == default.as_str())
        })
        .cloned()
}

/// A default with an unknown value or the wrong number of selections doesn't match its schema
/// and is ignored.
fn multi_select_default_value(schema: &acp::MultiSelectPropertySchema) -> Option<Vec<String>> {
    let default = schema.default.as_ref()?;
    let options = multi_select_options(schema);
    let all_offered = default
        .iter()
        .all(|value| options.iter().any(|option| &option.value == value));
    let count = default.len() as u64;
    let count_allowed = schema.min_items.is_none_or(|min_items| count >= min_items)
        && schema.max_items.is_none_or(|max_items| count <= max_items);
    (all_offered && count_allowed).then(|| default.clone())
}

fn multi_select_options(schema: &acp::MultiSelectPropertySchema) -> Vec<ElicitationOption> {
    match &schema.items {
        acp::MultiSelectItems::String(items) => items
            .values
            .iter()
            .map(|value| ElicitationOption {
                value: value.clone(),
                label: SharedString::from(value.clone()),
                description: None,
            })
            .collect(),
        acp::MultiSelectItems::Titled(items) => items
            .options
            .iter()
            .map(|option| ElicitationOption {
                value: option.value.clone(),
                label: SharedString::from(option.title.clone()),
                description: option.description.clone().map(SharedString::from),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn validate_number_value(
    title: SharedString,
    schema: &acp::NumberPropertySchema,
    value: &str,
) -> Result<f64, SharedString> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| SharedString::from(format!("{title} must be a number")))?;
    if !parsed.is_finite() {
        return Err(format!("{title} must be a finite number").into());
    }
    if let Some(minimum) = schema.minimum
        && parsed < minimum
    {
        return Err(format!("{title} must be at least {minimum}").into());
    }
    if let Some(maximum) = schema.maximum
        && parsed > maximum
    {
        return Err(format!("{title} must be at most {maximum}").into());
    }

    Ok(parsed)
}

fn validate_integer_value(
    title: SharedString,
    schema: &acp::IntegerPropertySchema,
    value: &str,
) -> Result<i64, SharedString> {
    let parsed = value
        .parse::<i64>()
        .map_err(|_| SharedString::from(format!("{title} must be an integer")))?;
    if let Some(minimum) = schema.minimum
        && parsed < minimum
    {
        return Err(format!("{title} must be at least {minimum}").into());
    }
    if let Some(maximum) = schema.maximum
        && parsed > maximum
    {
        return Err(format!("{title} must be at most {maximum}").into());
    }

    Ok(parsed)
}

fn validate_string_value(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    v1_pattern: Option<&str>,
    value: &str,
) -> Result<(), SharedString> {
    let length = value.chars().count();
    if schema
        .min_length
        .is_some_and(|min_length| length < min_length as usize)
    {
        return Err(format!("{title} is too short").into());
    }
    if schema
        .max_length
        .is_some_and(|max_length| length > max_length as usize)
    {
        return Err(format!("{title} is too long").into());
    }

    validate_string_pattern_and_format(title, schema, v1_pattern, value)
}

fn validate_single_select_value(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    value: &str,
) -> Result<(), SharedString> {
    let options = single_select_options(schema);
    if options.iter().any(|option| option.value.as_str() == value) {
        Ok(())
    } else {
        Err(format!("{title} must be one of the provided options").into())
    }
}

const MAX_ELICITATION_PATTERN_BYTES: usize = 16 * 1024;
const MAX_ELICITATION_PATTERN_INPUT_BYTES: usize = 1024 * 1024;
const ELICITATION_PATTERN_BACKTRACK_LIMIT: usize = 10_000;
const ELICITATION_PATTERN_COMPILED_SIZE_LIMIT: usize = 1024 * 1024;
const ELICITATION_PATTERN_DFA_SIZE_LIMIT: usize = 1024 * 1024;

fn validate_string_pattern_and_format(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    v1_pattern: Option<&str>,
    value: &str,
) -> Result<(), SharedString> {
    let format = schema.format.as_ref().and_then(string_format_json_name);
    if v1_pattern.is_none() && format.is_none() {
        return Ok(());
    }
    if v1_pattern.is_some_and(|pattern| pattern.len() > MAX_ELICITATION_PATTERN_BYTES) {
        return Err(format!("{title} has an invalid validation pattern").into());
    }
    if v1_pattern.is_some() && value.len() > MAX_ELICITATION_PATTERN_INPUT_BYTES {
        return Err(format!("{title} is too long to validate safely").into());
    }

    let mut validation_schema = serde_json::Map::new();
    validation_schema.insert(
        "type".to_string(),
        serde_json::Value::String("string".into()),
    );
    if let Some(pattern) = v1_pattern {
        validation_schema.insert(
            "pattern".to_string(),
            serde_json::Value::String(pattern.into()),
        );
    }
    if let Some(format) = format {
        validation_schema.insert(
            "format".to_string(),
            serde_json::Value::String(format.into()),
        );
    }

    let validation_schema = serde_json::Value::Object(validation_schema);
    let validator = jsonschema::options()
        .should_validate_formats(true)
        .with_pattern_options(
            jsonschema::PatternOptions::fancy_regex()
                .backtrack_limit(ELICITATION_PATTERN_BACKTRACK_LIMIT)
                .size_limit(ELICITATION_PATTERN_COMPILED_SIZE_LIMIT)
                .dfa_size_limit(ELICITATION_PATTERN_DFA_SIZE_LIMIT),
        )
        .build(&validation_schema)
        .map_err(|_| {
            if v1_pattern.is_some() {
                format!("{title} has an invalid validation pattern")
            } else {
                format!("{title} has an invalid validation format")
            }
        })?;
    let value = serde_json::Value::String(value.to_string());
    if let Err(error) = validator.validate(&value) {
        if matches!(
            error.kind(),
            jsonschema::error::ValidationErrorKind::BacktrackLimitExceeded { .. }
        ) {
            return Err(format!("{title} has a validation pattern that is too complex").into());
        }
    } else {
        return Ok(());
    }

    match (
        v1_pattern.is_some(),
        schema.format.as_ref().and_then(string_format_label),
    ) {
        (true, Some(_)) => Err(format!("{title} does not match the requested constraints").into()),
        (true, None) => Err(format!("{title} does not match the requested pattern").into()),
        (false, Some(format)) => Err(format!("{title} must be {format}").into()),
        (false, None) => Ok(()),
    }
}

fn string_format_json_name(format: &acp::StringFormat) -> Option<&'static str> {
    match format {
        acp::StringFormat::Email => Some("email"),
        acp::StringFormat::Uri => Some("uri"),
        acp::StringFormat::Date => Some("date"),
        acp::StringFormat::DateTime => Some("date-time"),
        _ => None,
    }
}

fn string_format_label(format: &acp::StringFormat) -> Option<&'static str> {
    match format {
        acp::StringFormat::Email => Some("an email address"),
        acp::StringFormat::Uri => Some("a URI"),
        acp::StringFormat::Date => Some("a date"),
        acp::StringFormat::DateTime => Some("a date and time"),
        _ => None,
    }
}

fn property_title(name: &str, property: &acp::ElicitationPropertySchema) -> SharedString {
    let title = match property {
        acp::ElicitationPropertySchema::String(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Number(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Integer(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Boolean(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Array(schema) => schema.title.as_deref(),
        _ => None,
    };
    SharedString::from(title.unwrap_or(name).to_string())
}

fn property_description(property: &acp::ElicitationPropertySchema) -> Option<SharedString> {
    match property {
        acp::ElicitationPropertySchema::String(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Number(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Integer(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Boolean(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Array(schema) => schema.description.clone(),
        _ => None,
    }
    .map(SharedString::from)
}

type RespondHandler = Rc<dyn Fn(ElicitationEntryId, &mut Window, &mut App)>;
type OpenUrlHandler = Rc<dyn Fn(ElicitationEntryId, String, &mut Window, &mut App)>;
type BooleanHandler = Rc<dyn Fn(ElicitationEntryId, String, bool, &mut App)>;
type SelectHandler = Rc<dyn Fn(ElicitationEntryId, String, Option<String>, &mut App)>;
type MultiSelectHandler = Rc<dyn Fn(ElicitationEntryId, String, String, bool, &mut App)>;
type StepChangeHandler =
    Rc<dyn Fn(ElicitationEntryId, ElicitationStepDirection, &mut Window, &mut App)>;

#[derive(Clone)]
pub(crate) struct ElicitationCardHandlers {
    on_submit: RespondHandler,
    on_decline: RespondHandler,
    on_cancel: RespondHandler,
    on_dismiss_url: RespondHandler,
    on_escape: RespondHandler,
    on_open_url: OpenUrlHandler,
    on_boolean_change: BooleanHandler,
    on_single_select_change: SelectHandler,
    on_multi_select_change: MultiSelectHandler,
    on_step_change: StepChangeHandler,
}

impl ElicitationCardHandlers {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        on_submit: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_decline: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_cancel: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_dismiss_url: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_escape: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_open_url: impl Fn(ElicitationEntryId, String, &mut Window, &mut App) + 'static,
        on_boolean_change: impl Fn(ElicitationEntryId, String, bool, &mut App) + 'static,
        on_single_select_change: impl Fn(ElicitationEntryId, String, Option<String>, &mut App) + 'static,
        on_multi_select_change: impl Fn(ElicitationEntryId, String, String, bool, &mut App) + 'static,
        on_step_change: impl Fn(ElicitationEntryId, ElicitationStepDirection, &mut Window, &mut App)
        + 'static,
    ) -> Self {
        Self {
            on_submit: Rc::new(on_submit),
            on_decline: Rc::new(on_decline),
            on_cancel: Rc::new(on_cancel),
            on_dismiss_url: Rc::new(on_dismiss_url),
            on_escape: Rc::new(on_escape),
            on_open_url: Rc::new(on_open_url),
            on_boolean_change: Rc::new(on_boolean_change),
            on_single_select_change: Rc::new(on_single_select_change),
            on_multi_select_change: Rc::new(on_multi_select_change),
            on_step_change: Rc::new(on_step_change),
        }
    }

    pub(crate) fn noop() -> Self {
        Self::new(
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _, _| {},
            |_, _, _, _| {},
        )
    }
}

pub(crate) fn should_render_elicitation(elicitation: &Elicitation) -> bool {
    matches!(
        (&elicitation.status, &elicitation.request.mode),
        (
            ElicitationStatus::Pending { .. },
            acp::ElicitationMode::Form(_) | acp::ElicitationMode::Url(_)
        ) | (ElicitationStatus::Accepted, acp::ElicitationMode::Url(_))
    )
}

const MIN_URL_DISPLAY_SEGMENT_CHARS: usize = 16;
const MAX_URL_DISPLAY_SEGMENT_CHARS: usize = 64;

#[derive(Debug, PartialEq, Eq)]
struct UrlHostPresentation {
    host: String,
    suspicious_decoded_host: Option<String>,
}

fn url_host_presentation(url: &str) -> Option<UrlHostPresentation> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?.to_string();
    let (decoded_host, suspicious_characters) = crate::unicode_confusables::scan_host(&host);

    Some(UrlHostPresentation {
        host,
        suspicious_decoded_host: (!suspicious_characters.is_empty()).then_some(decoded_host),
    })
}

fn display_url_segments(url: &str) -> Vec<SharedString> {
    let mut segments = Vec::new();
    let mut segment = String::new();
    let mut segment_chars = 0;
    let mut characters = url.chars().peekable();

    while let Some(character) = characters.next() {
        segment.push(character);
        segment_chars += 1;

        let should_split_at_boundary = segment_chars >= MIN_URL_DISPLAY_SEGMENT_CHARS
            && is_url_display_segment_boundary(character);
        let should_split_at_length = segment_chars >= MAX_URL_DISPLAY_SEGMENT_CHARS;

        if characters.peek().is_some() && (should_split_at_boundary || should_split_at_length) {
            segments.push(std::mem::take(&mut segment).into());
            segment_chars = 0;
        }
    }

    if !segment.is_empty() {
        segments.push(segment.into());
    }

    segments
}

fn is_url_display_segment_boundary(character: char) -> bool {
    matches!(character, '/' | '?' | '&' | '#')
}

pub(crate) struct ElicitationCard<'a> {
    entry_ix: usize,
    elicitation: &'a Elicitation,
    requester_name: SharedString,
    form_state: Option<&'a ElicitationFormState>,
    focus_state: Option<&'a ElicitationFocusState>,
    focus_shortcut_context: Option<&'a FocusHandle>,
    handlers: ElicitationCardHandlers,
}

impl<'a> ElicitationCard<'a> {
    pub(crate) fn new(
        entry_ix: usize,
        elicitation: &'a Elicitation,
        requester_name: SharedString,
        form_state: Option<&'a ElicitationFormState>,
        focus_state: Option<&'a ElicitationFocusState>,
        handlers: ElicitationCardHandlers,
    ) -> Self {
        Self {
            entry_ix,
            elicitation,
            requester_name,
            form_state,
            focus_state,
            focus_shortcut_context: None,
            handlers,
        }
    }

    pub(crate) fn focus_shortcut_context(mut self, focus_handle: &'a FocusHandle) -> Self {
        self.focus_shortcut_context = Some(focus_handle);
        self
    }

    fn step_focus_and_sync_selection(
        focus_state: &ElicitationFocusState,
        forward: bool,
        current_step: usize,
        is_last_step: bool,
        is_submitting: bool,
        elicitation_id: &ElicitationEntryId,
        optional_single_selects: &HashSet<String>,
        on_single_select_change: &SelectHandler,
        window: &mut Window,
        cx: &mut App,
    ) {
        match focus_state.focus_step(
            forward,
            false,
            current_step,
            is_last_step,
            is_submitting,
            window,
            cx,
        ) {
            Some(ElicitationControlTarget::SingleSelectOption {
                field_name, value, ..
            }) => {
                on_single_select_change(
                    elicitation_id.clone(),
                    field_name.clone(),
                    Some(value.clone()),
                    cx,
                );
            }
            Some(ElicitationControlTarget::Text { field_name, .. }) => {
                if let Some(select_field) = focus_state.preceding_single_select_field(field_name)
                    && optional_single_selects.contains(select_field)
                {
                    on_single_select_change(
                        elicitation_id.clone(),
                        select_field.to_string(),
                        None,
                        cx,
                    );
                }
            }
            _ => {}
        }
    }

    pub(crate) fn render(self, window: &Window, cx: &App) -> Div {
        let is_pending = matches!(&self.elicitation.status, ElicitationStatus::Pending { .. });
        let is_accepted_url = matches!(
            (&self.elicitation.status, &self.elicitation.request.mode),
            (ElicitationStatus::Accepted, acp::ElicitationMode::Url(_))
        );
        let is_interactive = is_pending || is_accepted_url;
        let card_is_focused = is_interactive
            && self
                .focus_state
                .is_some_and(|focus_state| focus_state.contains_focused(window, cx));
        let border_color = if card_is_focused {
            cx.theme().colors().border_focused
        } else {
            cx.theme().colors().border.opacity(0.8)
        };
        let header_background = cx
            .theme()
            .colors()
            .element_background
            .blend(cx.theme().colors().editor_foreground.opacity(0.025));
        let tool_name_font_size = rems_from_px(13_f32);
        let (status_label, status_icon, status_color) = match &self.elicitation.status {
            ElicitationStatus::Pending { .. } => ("Waiting for input", IconName::Info, Color::Info),
            ElicitationStatus::Accepted if is_accepted_url => {
                ("Waiting for completion", IconName::Info, Color::Info)
            }
            ElicitationStatus::Accepted => ("Submitted", IconName::Check, Color::Success),
            ElicitationStatus::Declined => ("Declined", IconName::Close, Color::Muted),
            ElicitationStatus::Canceled => ("Canceled", IconName::Circle, Color::Muted),
            ElicitationStatus::Completed => ("Completed", IconName::Check, Color::Success),
        };
        let focus_key_binding = (is_interactive && !card_is_focused).then(|| {
            let key_binding = if let Some(focus_context) = self.focus_shortcut_context {
                KeyBinding::for_action_in(&crate::FocusElicitation, focus_context, cx)
            } else {
                KeyBinding::for_action(&crate::FocusElicitation, cx)
            };
            key_binding.size(rems_from_px(12_f32))
        });

        let body = v_flex()
            .gap_2()
            .p_3()
            .child(Label::new(self.elicitation.request.message.clone()).size(LabelSize::Small));
        let body = match &self.elicitation.request.mode {
            acp::ElicitationMode::Form(mode) if is_pending => {
                body.child(self.render_form(mode, window, cx))
            }
            acp::ElicitationMode::Url(mode) if is_interactive => {
                body.child(self.render_url_elicitation(mode))
            }
            _ => body,
        };

        let is_submitting = self.form_state.is_some_and(|state| state.is_submitting);
        let is_multi_step =
            is_pending && self.form_state.is_some_and(|state| state.is_multi_step());
        let current_step = self.form_state.map_or(0, |state| state.current_step());
        let step_count = self.form_state.map_or(0, |state| state.step_count());
        let is_first_step = self.form_state.map_or(true, |state| state.is_first_step());
        let is_last_step = self.form_state.map_or(true, |state| state.is_last_step());
        let open_url = match &self.elicitation.request.mode {
            acp::ElicitationMode::Url(mode) => Some(mode.url.clone()),
            _ => None,
        };
        let focus_state = self.focus_state.cloned();
        let elicitation_id = self.elicitation.id.clone();

        let selected_values: HashMap<String, String> = self
            .form_state
            .map(|state| {
                state
                    .fields
                    .iter()
                    .filter_map(|(name, field)| match field {
                        ElicitationFieldState::SingleSelect {
                            value: Some(value), ..
                        } => Some((name.clone(), value.clone())),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let optional_single_selects: HashSet<String> = self
            .form_state
            .map(|state| {
                state
                    .fields
                    .iter()
                    .filter_map(|(name, field)| match field {
                        ElicitationFieldState::SingleSelect {
                            is_required: false, ..
                        } => Some(name.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        v_flex()
            .key_context("Elicitation")
            .when_some(self.focus_state, |this, state| {
                this.track_focus(&state.card_focus_handle)
            })
            .tab_group()
            .on_action({
                let focus_state = focus_state.clone();
                let on_single_select_change = self.handlers.on_single_select_change.clone();
                let elicitation_id = elicitation_id.clone();
                let optional_single_selects = optional_single_selects.clone();
                move |_: &menu::SelectNext, window, cx| {
                    if let Some(focus_state) = &focus_state {
                        Self::step_focus_and_sync_selection(
                            focus_state,
                            true,
                            current_step,
                            is_last_step,
                            is_submitting,
                            &elicitation_id,
                            &optional_single_selects,
                            &on_single_select_change,
                            window,
                            cx,
                        );
                    } else {
                        window.focus_next(cx);
                    }
                }
            })
            .on_action({
                let focus_state = focus_state.clone();
                let on_single_select_change = self.handlers.on_single_select_change.clone();
                let elicitation_id = elicitation_id.clone();
                move |_: &menu::SelectPrevious, window, cx| {
                    if let Some(focus_state) = &focus_state {
                        Self::step_focus_and_sync_selection(
                            focus_state,
                            false,
                            current_step,
                            is_last_step,
                            is_submitting,
                            &elicitation_id,
                            &optional_single_selects,
                            &on_single_select_change,
                            window,
                            cx,
                        );
                    } else {
                        window.focus_prev(cx);
                    }
                }
            })
            .on_action({
                let focus_state = focus_state.clone();
                let on_step_change = self.handlers.on_step_change.clone();
                let elicitation_id = elicitation_id.clone();
                move |_: &menu::SelectParent, window, cx| {
                    if is_multi_step
                        && !is_submitting
                        && !matches!(
                            focus_state
                                .as_ref()
                                .and_then(|state| state.focused_control(window)),
                            Some(ElicitationControlTarget::Text { .. })
                        )
                    {
                        on_step_change(
                            elicitation_id.clone(),
                            ElicitationStepDirection::Previous,
                            window,
                            cx,
                        );
                    }
                }
            })
            .on_action({
                let focus_state = focus_state.clone();
                let on_step_change = self.handlers.on_step_change.clone();
                let elicitation_id = elicitation_id.clone();
                move |_: &menu::SelectChild, window, cx| {
                    if is_multi_step
                        && !is_submitting
                        && !matches!(
                            focus_state
                                .as_ref()
                                .and_then(|state| state.focused_control(window)),
                            Some(ElicitationControlTarget::Text { .. })
                        )
                    {
                        on_step_change(
                            elicitation_id.clone(),
                            ElicitationStepDirection::Next,
                            window,
                            cx,
                        );
                    }
                }
            })
            .on_action({
                let handlers = self.handlers.clone();
                let elicitation_id = elicitation_id.clone();
                let open_url = open_url.clone();
                move |_: &menu::Confirm, window, cx| {
                    let Some(focus_state) = &focus_state else {
                        return;
                    };
                    match focus_state.focused_control(window) {
                        Some(ElicitationControlTarget::SingleSelectOption {
                            field_name,
                            value,
                            ..
                        }) => {
                            if !is_submitting {
                                if selected_values.get(field_name) != Some(value) {
                                    (handlers.on_single_select_change)(
                                        elicitation_id.clone(),
                                        field_name.clone(),
                                        Some(value.clone()),
                                        cx,
                                    );
                                }
                                if is_multi_step && !is_last_step {
                                    (handlers.on_step_change)(
                                        elicitation_id.clone(),
                                        ElicitationStepDirection::Next,
                                        window,
                                        cx,
                                    );
                                } else {
                                    (handlers.on_submit)(elicitation_id.clone(), window, cx);
                                }
                            }
                        }
                        Some(
                            ElicitationControlTarget::MultiSelectOption { .. }
                            | ElicitationControlTarget::Boolean { .. }
                            | ElicitationControlTarget::Text { .. },
                        ) => {
                            if !is_submitting {
                                if is_multi_step && !is_last_step {
                                    (handlers.on_step_change)(
                                        elicitation_id.clone(),
                                        ElicitationStepDirection::Next,
                                        window,
                                        cx,
                                    );
                                } else {
                                    (handlers.on_submit)(elicitation_id.clone(), window, cx);
                                }
                            }
                        }
                        Some(ElicitationControlTarget::PreviousStepButton { .. }) => {
                            if !is_submitting && !is_first_step {
                                (handlers.on_step_change)(
                                    elicitation_id.clone(),
                                    ElicitationStepDirection::Previous,
                                    window,
                                    cx,
                                );
                            }
                        }
                        Some(ElicitationControlTarget::NextStepButton { .. }) => {
                            if !is_submitting && !is_last_step {
                                (handlers.on_step_change)(
                                    elicitation_id.clone(),
                                    ElicitationStepDirection::Next,
                                    window,
                                    cx,
                                );
                            }
                        }
                        Some(ElicitationControlTarget::AcceptButton { .. }) => {
                            if !is_submitting {
                                if let Some(url) = &open_url {
                                    (handlers.on_open_url)(
                                        elicitation_id.clone(),
                                        url.clone(),
                                        window,
                                        cx,
                                    );
                                    if !is_accepted_url {
                                        (handlers.on_submit)(elicitation_id.clone(), window, cx);
                                    }
                                } else {
                                    (handlers.on_submit)(elicitation_id.clone(), window, cx);
                                }
                            }
                        }
                        Some(ElicitationControlTarget::DeclineButton { .. }) => {
                            (handlers.on_decline)(elicitation_id.clone(), window, cx);
                        }
                        Some(ElicitationControlTarget::CancelButton { .. }) => {
                            (handlers.on_cancel)(elicitation_id.clone(), window, cx);
                        }
                        Some(ElicitationControlTarget::DismissUrlButton { .. }) => {
                            (handlers.on_dismiss_url)(elicitation_id.clone(), window, cx);
                        }
                        None => {}
                    }
                }
            })
            .on_action({
                let handlers = self.handlers.clone();
                let elicitation_id = elicitation_id.clone();
                move |_: &menu::SecondaryConfirm, window, cx| {
                    if is_submitting {
                        return;
                    }
                    if is_multi_step && !is_last_step {
                        (handlers.on_step_change)(
                            elicitation_id.clone(),
                            ElicitationStepDirection::Next,
                            window,
                            cx,
                        );
                    } else if let Some(url) = &open_url {
                        (handlers.on_open_url)(elicitation_id.clone(), url.clone(), window, cx);
                        if !is_accepted_url {
                            (handlers.on_submit)(elicitation_id.clone(), window, cx);
                        }
                    } else {
                        (handlers.on_submit)(elicitation_id.clone(), window, cx);
                    }
                }
            })
            .on_action({
                let on_escape = self.handlers.on_escape.clone();
                move |_: &menu::Cancel, window, cx| {
                    on_escape(elicitation_id.clone(), window, cx);
                }
            })
            .mx_5()
            .my_1p5()
            .rounded_md()
            .border_1()
            .border_color(border_color)
            .overflow_hidden()
            .child(
                h_flex()
                    .h_8()
                    .p_1()
                    .w_full()
                    .justify_between()
                    .bg(header_background)
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .px_1()
                            .child(
                                Icon::new(status_icon)
                                    .size(IconSize::Small)
                                    .color(status_color),
                            )
                            .child(
                                Label::new(format!("Input Requested by {}", self.requester_name))
                                    .size(LabelSize::Custom(tool_name_font_size))
                                    .truncate(),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1p5()
                            .px_1()
                            .when_some(focus_key_binding, |this, key_binding| {
                                this.child(key_binding)
                            })
                            .when(is_multi_step, |this| {
                                this.child(
                                    Label::new(format!("{} / {} ·", current_step + 1, step_count))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                            .child(
                                Label::new(status_label)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    ),
            )
            .child(body)
            .when(is_interactive, |this| {
                this.child(self.render_actions(card_is_focused, cx))
            })
    }

    fn render_form(
        &self,
        mode: &acp::ElicitationFormMode,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let Some(state) = self.form_state else {
            return Empty.into_any_element();
        };

        let rendered_fields: Vec<AnyElement> = if state.is_multi_step() {
            state
                .current_step_fields()
                .iter()
                .filter_map(|field_name| {
                    let property = mode.requested_schema.properties.get(field_name)?;
                    let field = state.fields.get(field_name)?;
                    Some(self.render_field(
                        field_name,
                        property,
                        field,
                        state.field_errors.get(field_name),
                        window,
                        cx,
                    ))
                })
                .collect()
        } else {
            mode.requested_schema
                .properties
                .iter()
                .filter_map(|(field_name, property)| {
                    let field = state.fields.get(field_name)?;
                    Some(self.render_field(
                        field_name,
                        property,
                        field,
                        state.field_errors.get(field_name),
                        window,
                        cx,
                    ))
                })
                .collect()
        };

        v_flex()
            .gap_2()
            .when_some(mode.requested_schema.title.clone(), |this, title| {
                this.child(Label::new(title).size(LabelSize::Small))
            })
            .when_some(
                mode.requested_schema.description.clone(),
                |this, description| {
                    this.child(
                        Label::new(description)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                },
            )
            .children(rendered_fields)
            .into_any_element()
    }

    fn render_field(
        &self,
        field_name: &str,
        property: &acp::ElicitationPropertySchema,
        field: &ElicitationFieldState,
        error: Option<&SharedString>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let label = property_title(field_name, property);
        let description = property_description(property);
        let border_color = cx.theme().colors().border.opacity(0.8);
        let focused_border_color = cx.theme().colors().border_focused;
        let field_border_color = if error.is_some() {
            Color::Error.color(cx)
        } else {
            border_color
        };
        let editor_background = cx.theme().colors().editor_background;
        let label_color = if error.is_some() {
            Color::Error
        } else {
            Color::Default
        };

        if let ElicitationFieldState::Boolean(value) = field {
            let checkbox_state = if *value {
                ToggleState::Selected
            } else {
                ToggleState::Unselected
            };
            let next_value = !*value;
            let on_boolean_change = self.handlers.on_boolean_change.clone();
            let elicitation_id = self.elicitation.id.clone();
            let focus_handle = self
                .focus_state
                .and_then(|state| state.boolean_focus_handle(field_name))
                .cloned();
            let is_focused = focus_handle
                .as_ref()
                .is_some_and(|handle| handle.is_focused(window));
            let field_name = field_name.to_string();
            let row_id = format!("elicitation-bool-row-{}-{field_name}", self.entry_ix);
            let checkbox_id = format!("elicitation-bool-{}-{field_name}", self.entry_ix);

            return v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .id(row_id)
                        .tab_index(0)
                        .when_some(focus_handle, |this, focus_handle| {
                            this.track_focus(&focus_handle)
                        })
                        .w_full()
                        .items_start()
                        .gap_1()
                        .px_1()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(if is_focused {
                            focused_border_color
                        } else {
                            gpui::transparent_black()
                        })
                        .when(is_focused, |this| {
                            this.bg(cx.theme().colors().element_hover)
                        })
                        .cursor_pointer()
                        .focus_visible(|this| {
                            this.bg(cx.theme().colors().element_hover)
                                .border_color(focused_border_color)
                        })
                        .on_click(move |_, _window, cx| {
                            on_boolean_change(
                                elicitation_id.clone(),
                                field_name.clone(),
                                next_value,
                                cx,
                            );
                        })
                        .child(div().child(Checkbox::new(checkbox_id, checkbox_state)))
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(Label::new(label).size(LabelSize::Small).color(label_color))
                                .when_some(description, |this, description| {
                                    this.child(
                                        Label::new(description)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                }),
                        ),
                )
                .when_some(error.cloned(), |this, error| {
                    this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                })
                .into_any_element();
        }

        let group_label = label.clone();
        let label = if error.is_some() {
            Label::new(label).size(LabelSize::Small).color(Color::Error)
        } else {
            Label::new(label).size(LabelSize::Small)
        };

        v_flex()
            .gap_1()
            .child(label)
            .when_some(description, |this, description| {
                this.child(
                    Label::new(description)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(match field {
                ElicitationFieldState::Text(editor) => {
                    let editor_focus_handle = editor.focus_handle(cx);
                    let is_focused = editor_focus_handle.is_focused(window);
                    let is_submitting = self.form_state.is_some_and(|state| state.is_submitting);
                    let current_step = self.form_state.map_or(0, |state| state.current_step());
                    let is_last_step = self.form_state.map_or(true, |state| state.is_last_step());
                    let optional_single_selects: HashSet<String> = self
                        .form_state
                        .map(|state| {
                            state
                                .fields
                                .iter()
                                .filter_map(|(name, field)| match field {
                                    ElicitationFieldState::SingleSelect {
                                        is_required: false,
                                        ..
                                    } => Some(name.clone()),
                                    _ => None,
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let preceding_optional_select = self
                        .focus_state
                        .and_then(|state| state.preceding_single_select_field(field_name))
                        .filter(|select_field| optional_single_selects.contains(*select_field))
                        .map(str::to_owned);
                    let on_single_select_change = self.handlers.on_single_select_change.clone();
                    let elicitation_id = self.elicitation.id.clone();
                    let focus_state_for_up = self.focus_state.cloned();
                    let focus_state_for_down = self.focus_state.cloned();
                    let is_single_line = !matches!(
                        property,
                        acp::ElicitationPropertySchema::String(schema) if schema.format.is_none()
                    );
                    let editor_for_up = editor.clone();
                    let editor_for_down = editor.clone();
                    let on_single_select_for_up = on_single_select_change.clone();
                    let on_single_select_for_down = on_single_select_change.clone();
                    let elicitation_id_for_up = elicitation_id.clone();
                    let elicitation_id_for_down = elicitation_id.clone();
                    let optional_single_selects_for_up = optional_single_selects.clone();

                    div()
                        .track_focus(&editor_focus_handle.tab_stop(true))
                        .when(is_single_line, |this| {
                            this.capture_key_down(|event, window, cx| {
                                if event.keystroke.key == "enter"
                                    && event.keystroke.modifiers.shift
                                    && !event.keystroke.modifiers.control
                                    && !event.keystroke.modifiers.platform
                                    && !event.keystroke.modifiers.alt
                                {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                }
                            })
                        })
                        .capture_action(move |_: &zed_actions::editor::MoveUp, window, cx| {
                            let at_first_row = editor_for_up.update(cx, |editor, cx| {
                                let snapshot = editor.snapshot(window, cx);
                                editor
                                    .selections
                                    .newest_display(&snapshot.display_snapshot)
                                    .head()
                                    .row()
                                    .0
                                    == 0
                            });
                            if at_first_row && let Some(focus_state) = &focus_state_for_up {
                                cx.stop_propagation();
                                Self::step_focus_and_sync_selection(
                                    focus_state,
                                    false,
                                    current_step,
                                    is_last_step,
                                    is_submitting,
                                    &elicitation_id_for_up,
                                    &optional_single_selects_for_up,
                                    &on_single_select_for_up,
                                    window,
                                    cx,
                                );
                            }
                        })
                        .capture_action(move |_: &zed_actions::editor::MoveDown, window, cx| {
                            let at_last_row = editor_for_down.update(cx, |editor, cx| {
                                let snapshot = editor.snapshot(window, cx);
                                let row = editor
                                    .selections
                                    .newest_display(&snapshot.display_snapshot)
                                    .head()
                                    .row()
                                    .0;
                                row == snapshot.display_snapshot.max_point().row().0
                            });
                            if at_last_row && let Some(focus_state) = &focus_state_for_down {
                                cx.stop_propagation();
                                Self::step_focus_and_sync_selection(
                                    focus_state,
                                    true,
                                    current_step,
                                    is_last_step,
                                    is_submitting,
                                    &elicitation_id_for_down,
                                    &optional_single_selects,
                                    &on_single_select_for_down,
                                    window,
                                    cx,
                                );
                            }
                        })
                        .when_some(preceding_optional_select, |this, select_field| {
                            this.on_mouse_down(gpui::MouseButton::Left, move |_, _window, cx| {
                                on_single_select_change(
                                    elicitation_id.clone(),
                                    select_field.clone(),
                                    None,
                                    cx,
                                );
                            })
                        })
                        .rounded_sm()
                        .border_1()
                        .border_color(if is_focused {
                            focused_border_color
                        } else {
                            field_border_color
                        })
                        .focus_visible(|this| this.border_color(focused_border_color))
                        .bg(editor_background)
                        .px_1()
                        .py_0p5()
                        .text_xs()
                        .child(editor.clone().into_any_element())
                        .into_any_element()
                }
                ElicitationFieldState::Boolean(_) => Empty.into_any_element(),
                ElicitationFieldState::SingleSelect { value, .. } => {
                    let options = match property {
                        acp::ElicitationPropertySchema::String(schema) => {
                            single_select_options(schema)
                        }
                        _ => Vec::new(),
                    };
                    self.render_single_select(
                        field_name,
                        group_label,
                        value.as_ref(),
                        options,
                        error.is_some(),
                    )
                }
                ElicitationFieldState::MultiSelect(selected) => {
                    let options = match property {
                        acp::ElicitationPropertySchema::Array(schema) => {
                            multi_select_options(schema)
                        }
                        _ => Vec::new(),
                    };
                    v_flex()
                        .id(format!("elicitation-multi-{}-{field_name}", self.entry_ix))
                        .role(Role::Group)
                        .aria_label(group_label)
                        .gap_1()
                        .children(options.into_iter().map(|option| {
                            let is_selected = selected.contains(&option.value);
                            let on_multi_select_change =
                                self.handlers.on_multi_select_change.clone();
                            let elicitation_id = self.elicitation.id.clone();
                            let focus_handle = self
                                .focus_state
                                .and_then(|state| {
                                    state.multi_select_focus_handle(field_name, &option.value)
                                })
                                .cloned();
                            let field_name = field_name.to_string();
                            let card_id = format!(
                                "elicitation-multi-option-{}-{field_name}-{}",
                                self.entry_ix, option.value
                            );
                            let value = option.value;
                            ChoiceCard::checkbox(card_id, option.label, is_selected)
                                .when_some(option.description, |this, description| {
                                    this.description(description)
                                })
                                .when_some(focus_handle, |this, focus_handle| {
                                    this.track_focus(&focus_handle)
                                })
                                .invalid(error.is_some())
                                .on_click(move |_, _window, cx| {
                                    on_multi_select_change(
                                        elicitation_id.clone(),
                                        field_name.clone(),
                                        value.clone(),
                                        !is_selected,
                                        cx,
                                    );
                                })
                        }))
                        .into_any_element()
                }
            })
            .when_some(error.cloned(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .into_any_element()
    }

    fn render_single_select(
        &self,
        field_name: &str,
        group_label: SharedString,
        selected_value: Option<&String>,
        options: Vec<ElicitationOption>,
        has_error: bool,
    ) -> AnyElement {
        let entry_ix = self.entry_ix;
        let elicitation_id = self.elicitation.id.clone();
        let field_name = field_name.to_string();
        let on_single_select_change = self.handlers.on_single_select_change.clone();

        v_flex()
            .id(format!("elicitation-select-{entry_ix}-{field_name}"))
            .role(Role::RadioGroup)
            .aria_label(group_label)
            .gap_1()
            .children(options.into_iter().map(|option| {
                let card_id = format!(
                    "elicitation-select-option-{entry_ix}-{field_name}-{}",
                    option.value
                );
                let is_selected =
                    selected_value.is_some_and(|selected_value| selected_value == &option.value);
                let focus_handle = self
                    .focus_state
                    .and_then(|state| state.single_select_focus_handle(&field_name, &option.value))
                    .cloned();
                let option_value = option.value;
                let elicitation_id = elicitation_id.clone();
                let field_name = field_name.clone();
                let on_single_select_change = on_single_select_change.clone();

                ChoiceCard::radio(card_id, option.label, is_selected)
                    .when_some(option.description, |this, description| {
                        this.description(description)
                    })
                    .when_some(focus_handle, |this, focus_handle| {
                        this.track_focus(&focus_handle)
                    })
                    .invalid(has_error)
                    .on_click(move |_, _window, cx| {
                        on_single_select_change(
                            elicitation_id.clone(),
                            field_name.clone(),
                            Some(option_value.clone()),
                            cx,
                        );
                    })
            }))
            .into_any_element()
    }

    fn render_url_elicitation(&self, mode: &acp::ElicitationUrlMode) -> AnyElement {
        v_flex()
            .gap_2()
            .when_some(url_host_presentation(&mode.url), |this, presentation| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Label::new("Destination")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(Label::new(presentation.host).size(LabelSize::Small)),
                        )
                        .when_some(
                            presentation.suspicious_decoded_host,
                            |this, decoded_host| {
                                this.child(
                                    h_flex()
                                        .items_start()
                                        .gap_1()
                                        .child(
                                            Icon::new(IconName::Warning)
                                                .size(IconSize::XSmall)
                                                .color(Color::Warning),
                                        )
                                        .child(
                                            Label::new(format!(
                                                "This internationalized address displays as {decoded_host}. Verify it carefully."
                                            ))
                                            .size(LabelSize::Small)
                                            .color(Color::Warning),
                                        ),
                                )
                            },
                        ),
                )
            })
            .child(Self::render_url_summary(&mode.url))
            .into_any_element()
    }

    fn render_url_summary(url: &str) -> AnyElement {
        h_flex()
            .gap_1()
            .w_full()
            .min_w_0()
            .items_start()
            .child(
                div().h(rems_from_px(16_f32)).flex().items_center().child(
                    Icon::new(IconName::Link)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                ),
            )
            .child(h_flex().min_w_0().flex_1().flex_wrap().children(
                display_url_segments(url).into_iter().map(|segment| {
                    Label::new(segment)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                }),
            ))
            .into_any_element()
    }

    fn render_actions(&self, card_is_focused: bool, cx: &App) -> AnyElement {
        let open_url = match &self.elicitation.request.mode {
            acp::ElicitationMode::Url(mode) => Some(mode.url.clone()),
            _ => None,
        };
        let is_accepted_url =
            open_url.is_some() && matches!(self.elicitation.status, ElicitationStatus::Accepted);
        let is_submitting = self.form_state.is_some_and(|state| state.is_submitting);
        let is_multi_step =
            open_url.is_none() && self.form_state.is_some_and(|state| state.is_multi_step());
        let current_step = self.form_state.map_or(0, |state| state.current_step());
        let is_first_step = self.form_state.map_or(true, |state| state.is_first_step());
        let is_last_step = self.form_state.map_or(true, |state| state.is_last_step());
        let (accept_label, accept_icon, accept_icon_color) = if is_accepted_url {
            ("Open Again", IconName::ArrowUpRight, Color::Muted)
        } else if open_url.is_some() {
            ("Open", IconName::ArrowUpRight, Color::Muted)
        } else {
            ("Submit", IconName::Check, Color::Success)
        };
        let border_color = cx.theme().colors().border.opacity(0.8);
        let on_submit = self.handlers.on_submit.clone();
        let on_open_url = self.handlers.on_open_url.clone();
        let on_decline = self.handlers.on_decline.clone();
        let on_cancel = self.handlers.on_cancel.clone();
        let on_dismiss_url = self.handlers.on_dismiss_url.clone();
        let on_step_back = self.handlers.on_step_change.clone();
        let on_step_next = self.handlers.on_step_change.clone();
        let back_id = self.elicitation.id.clone();
        let next_id = self.elicitation.id.clone();
        let submit_id = self.elicitation.id.clone();
        let decline_id = self.elicitation.id.clone();
        let cancel_id = self.elicitation.id.clone();
        let dismiss_id = self.elicitation.id.clone();

        let previous_step_focus = self
            .focus_state
            .and_then(|state| state.previous_step_button_focus_handle())
            .cloned();
        let next_step_focus = self
            .focus_state
            .and_then(|state| state.next_step_button_focus_handle())
            .cloned();
        let accept_focus = self
            .focus_state
            .and_then(|state| state.accept_button_focus_handle())
            .cloned();
        let decline_focus = self
            .focus_state
            .and_then(|state| state.decline_button_focus_handle())
            .cloned();
        let cancel_focus = self
            .focus_state
            .and_then(|state| state.cancel_button_focus_handle())
            .cloned();
        let dismiss_url_focus = self
            .focus_state
            .and_then(|state| state.dismiss_url_button_focus_handle())
            .cloned();

        let focus_state_for_left = self.focus_state.cloned();
        let focus_state_for_right = self.focus_state.cloned();
        let has_toggle_fields = self
            .form_state
            .is_some_and(|state| state.has_toggle_fields_in_current_step());
        let footer_hints = if open_url.is_some() {
            "←→ switch · Enter activate · Esc exit"
        } else if is_multi_step {
            match (has_toggle_fields, is_last_step) {
                (true, false) => "↑↓ navigate · ←→ question · Space toggle · Enter next · Esc exit",
                (false, false) => "↑↓ navigate · ←→ question · Enter next · Esc exit",
                (true, true) => {
                    "↑↓ navigate · ←→ question · Space toggle · Enter submit · Esc exit"
                }
                (false, true) => "↑↓ navigate · ←→ question · Enter submit · Esc exit",
            }
        } else if has_toggle_fields {
            "↑↓ navigate · Space toggle · Enter submit · Esc exit"
        } else {
            "↑↓ navigate · Enter submit · Esc exit"
        };

        h_flex()
            .w_full()
            .p_1()
            .gap_2()
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(border_color)
            .child(
                h_flex()
                    .min_w_0()
                    .flex_1()
                    .px_1()
                    .when(card_is_focused, |this| {
                        this.child(
                            Label::new(footer_hints)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        )
                    }),
            )
            .child(
                h_flex()
                    .key_context("ElicitationActions")
                    .flex_none()
                    .gap_1()
                    .on_action(move |_: &menu::SelectParent, window, cx| {
                        if let Some(focus_state) = &focus_state_for_left {
                            focus_state.focus_step(
                                false,
                                true,
                                current_step,
                                is_last_step,
                                is_submitting,
                                window,
                                cx,
                            );
                        }
                    })
                    .on_action(move |_: &menu::SelectChild, window, cx| {
                        if let Some(focus_state) = &focus_state_for_right {
                            focus_state.focus_step(
                                true,
                                true,
                                current_step,
                                is_last_step,
                                is_submitting,
                                window,
                                cx,
                            );
                        }
                    })
                    .when(is_multi_step, |this| {
                        this.child(
                            Button::new(("elicitation-back", self.entry_ix), "Back")
                                .tab_index(0_isize)
                                .when_some(previous_step_focus, |this, handle| {
                                    this.track_focus(&handle)
                                })
                                .style(ButtonStyle::Outlined)
                                .start_icon(
                                    Icon::new(IconName::ArrowLeft)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .label_size(LabelSize::Small)
                                .disabled(is_first_step || is_submitting)
                                .on_click(move |_, window, cx| {
                                    on_step_back(
                                        back_id.clone(),
                                        ElicitationStepDirection::Previous,
                                        window,
                                        cx,
                                    );
                                }),
                        )
                    })
                    .when(is_multi_step && !is_last_step, |this| {
                        this.child(
                            Button::new(("elicitation-next", self.entry_ix), "Next")
                                .tab_index(0_isize)
                                .when_some(next_step_focus, |this, handle| {
                                    this.track_focus(&handle)
                                })
                                .style(ButtonStyle::Outlined)
                                .end_icon(
                                    Icon::new(IconName::ArrowRight)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .label_size(LabelSize::Small)
                                .disabled(is_submitting)
                                .on_click(move |_, window, cx| {
                                    on_step_next(
                                        next_id.clone(),
                                        ElicitationStepDirection::Next,
                                        window,
                                        cx,
                                    );
                                }),
                        )
                    })
                    .when(!is_multi_step || is_last_step, |this| {
                        this.child(
                            Button::new(("elicitation-accept", self.entry_ix), accept_label)
                                .tab_index(0_isize)
                                .when_some(accept_focus, |this, handle| this.track_focus(&handle))
                                .style(ButtonStyle::Outlined)
                                .start_icon(
                                    Icon::new(accept_icon)
                                        .size(IconSize::XSmall)
                                        .color(accept_icon_color),
                                )
                                .label_size(LabelSize::Small)
                                .disabled(is_submitting)
                                .on_click(move |_, window, cx| {
                                    if let Some(url) = &open_url {
                                        on_open_url(submit_id.clone(), url.clone(), window, cx);
                                        if !is_accepted_url {
                                            on_submit(submit_id.clone(), window, cx);
                                        }
                                    } else {
                                        on_submit(submit_id.clone(), window, cx);
                                    }
                                }),
                        )
                    })
                    .when(!is_accepted_url, |this| {
                        this.child(
                            Button::new(("elicitation-decline", self.entry_ix), "Decline")
                                .tab_index(0_isize)
                                .when_some(decline_focus, |this, handle| this.track_focus(&handle))
                                .style(ButtonStyle::Outlined)
                                .start_icon(
                                    Icon::new(IconName::Close)
                                        .size(IconSize::XSmall)
                                        .color(Color::Error),
                                )
                                .label_size(LabelSize::Small)
                                .on_click(move |_, window, cx| {
                                    on_decline(decline_id.clone(), window, cx);
                                }),
                        )
                        .child(
                            Button::new(("elicitation-cancel", self.entry_ix), "Cancel")
                                .tab_index(0_isize)
                                .when_some(cancel_focus, |this, handle| this.track_focus(&handle))
                                .style(ButtonStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .on_click(move |_, window, cx| {
                                    on_cancel(cancel_id.clone(), window, cx);
                                }),
                        )
                    })
                    .when(is_accepted_url, |this| {
                        this.child(
                            Button::new(("elicitation-dismiss-url", self.entry_ix), "Cancel")
                                .tab_index(0_isize)
                                .when_some(dismiss_url_focus, |this, handle| {
                                    this.track_focus(&handle)
                                })
                                .style(ButtonStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .on_click(move |_, window, cx| {
                                    on_dismiss_url(dismiss_id.clone(), window, cx);
                                }),
                        )
                    }),
            )
            .into_any_element()
    }
}
