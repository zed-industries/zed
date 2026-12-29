use engineering_workbench::{FieldEditor, editable_value};
use gpui::{EventEmitter, SharedString};
use serde::Deserialize;
use ui::{ContextMenu, PopoverMenu, prelude::*};

/// How a step adds to the bodies that exist, with the names of the engine.
const OPERATIONS: [(&str, &str); 4] = [
    ("new_body", "New Body"),
    ("join", "Join"),
    ("cut", "Cut"),
    ("intersect", "Intersect"),
];

/// The reply to SolidCraft's `timeline.inspect` command.
#[derive(Clone, Debug, Deserialize)]
pub struct StepDetails {
    #[serde(rename = "type")]
    kind: SharedString,
    #[serde(default)]
    inputs: Vec<StepInput>,
    error: Option<SharedString>,
    warning: Option<SharedString>,
    #[serde(default)]
    definition: Definition,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Definition {
    operation: Option<SharedString>,
}

/// A number of a step, which the engine keeps as a named parameter.
#[derive(Clone, Debug, Deserialize)]
struct StepInput {
    label: SharedString,
    param: SharedString,
    expression: String,
    #[serde(default)]
    unit: SharedString,
}

impl StepInput {
    fn display_value(&self) -> String {
        // An expression can name its own unit.
        if self.expression.parse::<f64>().is_ok() && !self.unit.is_empty() {
            format!("{} {}", self.expression, self.unit)
        } else {
            self.expression.clone()
        }
    }
}

/// Shows the numbers that a step of the history was made with, and changes
/// them. It works for every step whose numbers the engine names.
pub struct StepInspector {
    step: StepDetails,
    editing: Option<FieldEditor>,
}

pub enum StepInspectorEvent {
    SetParameter {
        name: SharedString,
        expression: String,
    },
    SetOperation(&'static str),
    EditSketch,
    FinishedEditing,
}

impl EventEmitter<StepInspectorEvent> for StepInspector {}

impl StepInspector {
    pub fn new(step: StepDetails) -> Self {
        Self {
            step,
            editing: None,
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        let Some(input) = self.step.inputs.get(index) else {
            return;
        };
        let text = input.expression.clone();
        self.editing = Some(FieldEditor::open(index, text, window, cx, Self::commit));
        cx.notify();
    }

    /// Ends the editing. Returns the parameter and its new expression, if a
    /// person changed it.
    pub fn take_edit(&mut self, cx: &App) -> Option<(SharedString, String)> {
        let editing = self.editing.take()?;
        let input = self.step.inputs.get(editing.index)?;
        let expression = editing.text(cx).trim().to_owned();
        let is_changed = !expression.is_empty() && expression != input.expression;
        is_changed.then(|| (input.param.clone(), expression))
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        if self.editing.is_none() {
            return;
        }
        if let Some((name, expression)) = self.take_edit(cx) {
            cx.emit(StepInspectorEvent::SetParameter { name, expression });
        }
        cx.emit(StepInspectorEvent::FinishedEditing);
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            cx.emit(StepInspectorEvent::FinishedEditing);
            cx.notify();
        }
    }

    fn render_operation(&self, operation: &str, cx: &Context<Self>) -> impl IntoElement + use<> {
        let known = OPERATIONS.iter().find(|(name, _)| *name == operation);
        let title = known.map_or_else(|| operation.to_owned(), |(_, title)| title.to_string());
        let this = cx.weak_entity();
        PopoverMenu::new("step-operation")
            .trigger(
                Button::new("step-operation-button", title)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let this = this.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    OPERATIONS.into_iter().fold(menu, |menu, (name, title)| {
                        let this = this.clone();
                        menu.entry(title, None, move |_, cx| {
                            let set = this.update(cx, |_, cx| {
                                cx.emit(StepInspectorEvent::SetOperation(name));
                            });
                            if let Err(error) = set {
                                log::debug!("the step closed: {error}");
                            }
                        })
                    })
                }))
            })
    }
}

pub fn row(label: impl Into<SharedString>, value: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .w_full()
        .gap_2()
        .py_0p5()
        .border_b_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            div()
                .w_1_2()
                .min_w_0()
                .child(Label::new(label).size(LabelSize::Small)),
        )
        .child(div().w_1_2().min_w_0().child(value))
}

impl Render for StepInspector {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rows = v_flex().w_full().gap_0p5();
        let problem = self.step.error.clone().map(|error| (error, Color::Error));
        let warning = self.step.warning.clone();
        let problem = problem.or(warning.map(|warning| (warning, Color::Warning)));
        if let Some((problem, color)) = problem {
            rows = rows.child(Label::new(problem).size(LabelSize::Small).color(color));
        }
        for (index, input) in self.step.inputs.clone().into_iter().enumerate() {
            let editing = self
                .editing
                .as_ref()
                .filter(|editing| editing.index == index);
            let value = match editing {
                Some(editing) => editing.render(cx, Self::commit, Self::cancel),
                None => {
                    let value = Label::new(input.display_value()).size(LabelSize::Small);
                    editable_value(("step-input", index), value, cx)
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.edit(index, window, cx)),
                        )
                        .into_any_element()
                }
            };
            rows = rows.child(row(input.label, value, cx));
        }
        if let Some(operation) = self.step.definition.operation.clone() {
            rows = rows.child(row("Operation", self.render_operation(&operation, cx), cx));
        }
        rows.when(self.step.kind == "sketch", |rows| {
            rows.child(
                Button::new("edit-sketch", "Edit Sketch")
                    .style(ButtonStyle::Filled)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(StepInspectorEvent::EditSketch))),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_values_show_their_unit_once() {
        let shown = |expression: &str, unit: &str| {
            StepInput {
                label: "Distance".into(),
                param: "d1".into(),
                expression: expression.into(),
                unit: unit.to_string().into(),
            }
            .display_value()
        };
        assert_eq!(shown("20", "mm"), "20 mm");
        assert_eq!(shown("2 in", "mm"), "2 in");
        assert_eq!(shown("width / 2", "mm"), "width / 2");
        assert_eq!(shown("4", ""), "4");
    }
}
