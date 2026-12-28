//! The panel beside a circuit: the simulation, its sliders, and the values of
//! the selected part.

use engineering_workbench::{LiveCanvas as _, SliderMove, readings, slider};
use serde_json::json;
use ui::{Checkbox, ToggleState, prelude::*};

use crate::CircuitCanvas;

/// The highest positions of the speeds in CircuitJS1.
const SPEED_RANGE: f32 = 260.;
const CURRENT_RANGE: f32 = 100.;

impl CircuitCanvas {
    pub(crate) fn render_simulation(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(frame) = self.live().frame.clone() else {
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
        panel = panel.children(self.render_sliders(cx));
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
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}
