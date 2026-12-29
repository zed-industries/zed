//! The panel beside a mechanism: the simulation, its sliders, and the values
//! of the selected item.

use engineering_workbench::{LiveCanvas as _, SliderMove, slider};
use serde_json::json;
use ui::{Checkbox, ContextMenu, PopoverMenu, ToggleState, prelude::*};

use crate::{
    MechanismCanvas,
    frame::{Frame, SelectedPart},
};

/// The speed goes from a hundredth to ten times real time, with real time at
/// two thirds of the slider.
const SLOWEST: f32 = 0.01;
const FASTEST: f32 = 10.;

fn speed_at(position: f32) -> f32 {
    let speed = SLOWEST * (FASTEST / SLOWEST).powf(position.clamp(0., 1.));
    // Real time is easy to find again.
    if (speed - 1.).abs() < 0.1 { 1. } else { speed }
}

fn position_of(speed: f32) -> f32 {
    ((speed / SLOWEST).ln() / (FASTEST / SLOWEST).ln()).clamp(0., 1.)
}

impl MechanismCanvas {
    pub(crate) fn render_simulation(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(frame) = self.live().frame.clone() else {
            return div().into_any_element();
        };
        let has_gravity = frame.has_gravity;
        let gravity = Checkbox::new("gravity", ToggleState::from(has_gravity))
            .label("Gravity")
            .label_size(LabelSize::Small)
            .on_click(cx.listener(move |this, _: &ToggleState, _, cx| {
                this.change("set_gravity", json!({ "is_on": !has_gravity }), cx)
            }));
        let lengths = Checkbox::new("lengths", ToggleState::from(self.shows_lengths))
            .label("Show Lengths")
            .label_size(LabelSize::Small)
            .on_click(cx.listener(|this, _: &ToggleState, _, cx| {
                this.shows_lengths = !this.shows_lengths;
                cx.notify();
            }));
        let angles = Checkbox::new("angles", ToggleState::from(self.shows_angles))
            .label("Show Angles")
            .label_size(LabelSize::Small)
            .on_click(cx.listener(|this, _: &ToggleState, _, cx| {
                this.shows_angles = !this.shows_angles;
                cx.notify();
            }));
        let panel = v_flex()
            .w_full()
            .gap_2()
            .child(row("Time", frame.time.clone()))
            .child(self.render_speed(frame.speed, cx))
            .child(gravity)
            .child(lengths)
            .child(angles)
            .children(
                frame
                    .advice
                    .clone()
                    .map(|advice| small(advice).color(Color::Warning)),
            )
            .children(
                frame
                    .overload
                    .clone()
                    .map(|overload| small(overload).color(Color::Warning)),
            )
            .children(self.render_sliders(cx))
            .child(ui::Divider::horizontal());
        let panel = match (&frame.part, frame.selected.len()) {
            (Some(selected), _) => panel
                .child(self.render_part(&selected.part, cx))
                .children(
                    selected
                        .motion
                        .as_ref()
                        .map(|motion| self.render_motion(selected.part.index, motion, cx)),
                )
                .children(self.render_plot_menu(selected, cx)),
            (None, 0) => panel.child(small(hint_for(&frame)).color(Color::Muted)),
            (None, count) => panel.child(Label::new(format!("{count} items selected"))),
        };
        panel.into_any_element()
    }

    fn render_speed(&self, speed: f32, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.weak_entity();
        let on_move = move |moved: SliderMove, _: &mut Window, cx: &mut App| {
            let speed = speed_at(moved.position);
            let set = this.update(cx, |this, cx| {
                this.send("set_speed", json!({ "speed": speed }), cx)
            });
            if let Err(error) = set {
                log::debug!("the mechanism closed while its speed was set: {error}");
            }
        };
        v_flex()
            .w_full()
            .child(row("Speed", format!("{} ×", rounded(speed)).into()))
            .child(slider("speed", position_of(speed), on_move, cx))
    }

    fn render_plot_menu(
        &self,
        selected: &SelectedPart,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let item = selected.part.index;
        let quantities = selected.quantities.clone();
        let this = cx.weak_entity();
        (!quantities.is_empty()).then(|| {
            PopoverMenu::new("plot")
                .trigger(
                    Button::new("plot-button", "Plot")
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Outlined)
                        .start_icon(Icon::new(IconName::Oscilloscope).size(IconSize::XSmall))
                        .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                )
                .menu(move |window, cx| {
                    let (this, quantities) = (this.clone(), quantities.clone());
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        quantities.into_iter().fold(menu, |menu, quantity| {
                            let this = this.clone();
                            menu.entry(quantity.name.clone(), None, move |_, cx| {
                                let added = this
                                    .update(cx, |this, cx| this.add_scope(item, &quantity.id, cx));
                                if let Err(error) = added {
                                    log::debug!("the mechanism closed before the plot: {error}");
                                }
                            })
                        })
                    }))
                })
        })
    }
}

fn hint_for(frame: &Frame) -> &'static str {
    if frame.joints.is_empty() {
        "Values of what you select are shown here."
    } else {
        "Click a joint, a link, a spring, a gear, or a cam to measure and change it."
    }
}

fn rounded(speed: f32) -> String {
    if speed < 0.095 {
        format!("{speed:.2}")
    } else {
        let text = format!("{speed:.1}");
        text.strip_suffix(".0").unwrap_or(&text).to_owned()
    }
}

fn row(name: &'static str, text: SharedString) -> impl IntoElement {
    h_flex()
        .w_full()
        .justify_between()
        .child(small(name))
        .child(small(text))
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_speed_slider_finds_real_time() {
        assert_eq!(speed_at(position_of(1.)), 1.);
        assert_eq!(speed_at(position_of(1.) + 0.005), 1.);
        assert!((speed_at(0.) - SLOWEST).abs() < 1e-6);
        assert!((speed_at(1.) - FASTEST).abs() < 1e-3);
        assert_eq!(rounded(1.), "1");
        assert_eq!(rounded(0.0123), "0.01");
        assert_eq!(rounded(2.54), "2.5");
    }
}
