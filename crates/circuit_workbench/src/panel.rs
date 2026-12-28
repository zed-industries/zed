//! The panel beside a circuit: the simulation, its sliders, and the values of
//! the selected part.

use engineering_workbench::{FieldEditor, SliderMove, editable_value, slider};
use serde_json::json;
use ui::{Checkbox, ContextMenu, PopoverMenu, ToggleState, Tooltip, prelude::*};

use crate::{
    CircuitCanvas,
    frame::{Part, PartValue, ValueKind},
};

/// The highest positions of the speeds in CircuitJS1.
const SPEED_RANGE: f32 = 260.;
const CURRENT_RANGE: f32 = 100.;

impl CircuitCanvas {
    pub(crate) fn render_simulation(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(frame) = self.frame.clone() else {
            return div().into_any_element();
        };
        let options = frame.options;
        let mut panel = v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(Label::new("Time"))
                    .child(Label::new(frame.time.clone())),
            )
            .child(self.option_slider("speed_bar", "Speed", options.speed_bar / SPEED_RANGE, cx))
            .child(self.option_slider(
                "current_bar",
                "Current Speed",
                options.current_bar / CURRENT_RANGE,
                cx,
            ))
            .child(self.option_switch("dots", "Moving Current", options.dots, cx))
            .child(self.option_switch("volts_check", "Voltage Colors", options.volts_check, cx))
            .child(self.option_switch("show_values", "Values", options.show_values, cx));
        if frame.loose_ends > 0 {
            let text = match frame.loose_ends {
                1 => "1 loose end".to_owned(),
                count => format!("{count} loose ends"),
            };
            panel = panel.child(
                Label::new(text)
                    .size(LabelSize::Small)
                    .color(Color::Warning),
            );
        }
        if !frame.sliders.is_empty() {
            panel = panel
                .child(ui::Divider::horizontal())
                .child(Label::new("Sliders"));
        }
        for (index, shown) in frame.sliders.iter().enumerate() {
            let remove = IconButton::new(("remove-slider", index), IconName::Close)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text("Remove Slider"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change("remove_slider", json!({ "index": index }), cx)
                }));
            let this = cx.weak_entity();
            let on_move = move |SliderMove { position, is_first }: SliderMove,
                                _: &mut Window,
                                cx: &mut App| {
                let slid = this.update(cx, |this, cx| this.slide(index, position, is_first, cx));
                if let Err(error) = slid {
                    log::debug!("the circuit closed while a slider moved: {error}");
                }
            };
            panel = panel.child(
                v_flex()
                    .w_full()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(small(shown.title.clone()).truncate()),
                            )
                            .child(small(shown.text.clone()))
                            .child(remove),
                    )
                    .child(
                        div()
                            .debug_selector(|| format!("slider-{index}"))
                            .w_full()
                            .child(slider(("slider", index), shown.position, on_move, cx)),
                    ),
            );
        }
        panel = panel.child(ui::Divider::horizontal());
        let panel = match (&frame.part, frame.selected.len()) {
            (Some(part), _) => panel.child(self.render_part(part, cx)),
            (None, 0) if !frame.hovered.is_empty() => {
                panel.child(readings(frame.hovered.iter().cloned()))
            }
            (None, 0) => panel.child(
                small("Point at a part to measure it, or click it to change it.")
                    .color(Color::Muted),
            ),
            (None, count) => panel.child(Label::new(format!("{count} parts selected"))),
        };
        panel.into_any_element()
    }

    fn option_slider(
        &self,
        option: &'static str,
        label: &'static str,
        position: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let range = if option == "speed_bar" {
            SPEED_RANGE
        } else {
            CURRENT_RANGE
        };
        let this = cx.weak_entity();
        let on_move = move |moved: SliderMove, _: &mut Window, cx: &mut App| {
            // The slowest speed that still moves is 1.
            let value = (moved.position * range).round().max(1.);
            let set = this.update(cx, |this, cx| {
                this.send("set_option", json!({ "name": option, "value": value }), cx)
            });
            if let Err(error) = set {
                log::debug!("the circuit closed while {option} was set: {error}");
            }
        };
        v_flex()
            .w_full()
            .child(small(label))
            .child(slider(option, position, on_move, cx))
    }

    fn option_switch(
        &self,
        option: &'static str,
        label: &'static str,
        value: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_on = value != 0.;
        Checkbox::new(option, ToggleState::from(is_on))
            .label(label)
            .label_size(LabelSize::Small)
            .on_click(cx.listener(move |this, _: &ToggleState, _, cx| {
                let value = if is_on { 0 } else { 1 };
                this.send("set_option", json!({ "name": option, "value": value }), cx)
            }))
    }

    fn render_part(&self, part: &Part, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut rows = v_flex()
            .w_full()
            .gap_1()
            .child(Label::new(part.name.clone()));
        for value in &part.values {
            rows = rows.child(self.render_value(part.index, value, cx));
        }
        rows.child(readings(part.readings.iter().cloned()))
    }

    fn render_value(
        &self,
        part: usize,
        value: &PartValue,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let row = value.row;
        let editing = self
            .editing
            .as_ref()
            .filter(|(edited, editor)| *edited == part && editor.index == row);
        let shown = match (&value.kind, editing) {
            (ValueKind::Text { .. }, Some((_, editor))) => {
                editor.render(cx, Self::commit_value, Self::cancel_value)
            }
            (ValueKind::Text { text }, None) => {
                let text = text.clone();
                editable_value(("part-value", row), small(text.clone()), cx)
                    .debug_selector(|| format!("part-value-{row}"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.edit_value(part, row, &text, window, cx)
                    }))
                    .into_any_element()
            }
            (ValueKind::Switch { is_on }, _) => {
                let is_on = *is_on;
                Checkbox::new(("part-switch", row), ToggleState::from(is_on))
                    .on_click(cx.listener(move |this, _: &ToggleState, _, cx| {
                        this.set_value(part, row, if is_on { "0" } else { "1" }, cx)
                    }))
                    .into_any_element()
            }
            (ValueKind::Choice { choices, chosen }, _) => {
                self.render_choice(part, row, choices.clone(), *chosen, cx)
            }
        };
        let add_slider = value.can_slide.then(|| {
            IconButton::new(("add-slider", row), IconName::Slider)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text("Add Slider"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change("add_slider", json!({ "part": part, "row": row }), cx)
                }))
        });
        h_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .w_1_2()
                    .min_w_0()
                    .child(small(value.name.clone()).truncate()),
            )
            .child(div().flex_1().min_w_0().child(shown))
            .children(add_slider)
    }

    fn render_choice(
        &self,
        part: usize,
        row: usize,
        choices: Vec<SharedString>,
        chosen: i32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = usize::try_from(chosen)
            .ok()
            .and_then(|chosen| choices.get(chosen).cloned())
            .unwrap_or_default();
        let this = cx.weak_entity();
        PopoverMenu::new(("part-choice", row))
            .trigger(
                Button::new(("part-choice-button", row), title)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let (this, choices) = (this.clone(), choices.clone());
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let choices = choices.into_iter().enumerate();
                    choices.fold(menu, |menu, (index, choice)| {
                        let this = this.clone();
                        menu.entry(choice, None, move |_, cx| {
                            let set = this.update(cx, |this, cx| {
                                this.set_value(part, row, &index.to_string(), cx)
                            });
                            if let Err(error) = set {
                                log::debug!("the circuit closed before the choice: {error}");
                            }
                        })
                    })
                }))
            })
            .into_any_element()
    }

    fn set_value(&mut self, part: usize, row: usize, text: &str, cx: &mut Context<Self>) {
        let arguments = json!({ "part": part, "row": row, "text": text });
        self.change("set_value", arguments, cx);
    }

    fn edit_value(
        &mut self,
        part: usize,
        row: usize,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_value(cx);
        let editor = FieldEditor::open(row, text.to_owned(), window, cx, Self::commit_value);
        self.editing = Some((part, editor));
        cx.notify();
    }

    fn commit_value(&mut self, cx: &mut Context<Self>) {
        let Some((part, editor)) = self.editing.take() else {
            return;
        };
        let text = editor.text(cx);
        let is_changed = self.frame.as_ref().is_some_and(|frame| {
            let shown = frame.part.as_ref().filter(|shown| shown.index == part);
            let value =
                shown.and_then(|shown| shown.values.iter().find(|value| value.row == editor.index));
            value.is_some_and(
                |value| matches!(&value.kind, ValueKind::Text { text: old } if *old != text),
            )
        });
        if is_changed {
            self.set_value(part, editor.index, &text, cx);
        }
        cx.notify();
    }

    fn cancel_value(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        cx.notify();
    }
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}

fn readings(lines: impl Iterator<Item = SharedString>) -> impl IntoElement {
    v_flex()
        .w_full()
        .children(lines.map(|line| small(line).color(Color::Muted)))
}
