use std::{cell::Cell, rc::Rc};

use gpui::{Bounds, ElementId, Empty, MouseButton, MouseDownEvent, Pixels, Window, canvas};
use ui::prelude::*;

const HEIGHT: Pixels = px(16.);
const KNOB: Pixels = px(12.);
const TRACK: Pixels = px(4.);

/// Where a person put a slider.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SliderMove {
    /// Between 0 and 1.
    pub position: f32,
    /// Whether the person just took hold of it.
    pub is_first: bool,
}

struct SliderDrag(ElementId);

/// A value that is set by dragging a knob.
pub fn slider(
    id: impl Into<ElementId>,
    position: f32,
    on_move: impl Fn(SliderMove, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let id = id.into();
    let on_move = Rc::new(on_move);
    let bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
    let position = position.clamp(0., 1.);
    let colors = cx.theme().colors();
    div()
        .id(id.clone())
        .relative()
        .w_full()
        .h(HEIGHT)
        .cursor_pointer()
        .child(
            div()
                .absolute()
                .top((HEIGHT - TRACK) / 2.)
                .left_0()
                .w_full()
                .h(TRACK)
                .rounded_full()
                .bg(colors.element_background)
                .child(
                    div()
                        .h_full()
                        .w(relative(position))
                        .rounded_full()
                        .bg(colors.text_accent),
                ),
        )
        .child(
            // The knob stays inside the track at both ends.
            div().absolute().inset_0().mr(KNOB).child(
                div()
                    .absolute()
                    .top((HEIGHT - KNOB) / 2.)
                    .left(relative(position))
                    .size(KNOB)
                    .rounded_full()
                    .bg(colors.text),
            ),
        )
        .child(
            canvas(
                {
                    let bounds = bounds.clone();
                    move |shown, _, _| bounds.set(shown)
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full(),
        )
        .on_mouse_down(MouseButton::Left, {
            let on_move = on_move.clone();
            move |event: &MouseDownEvent, window, cx| {
                let position = position_in(bounds.get(), event.position.x);
                let is_first = true;
                on_move(SliderMove { position, is_first }, window, cx);
            }
        })
        .on_drag(SliderDrag(id.clone()), |_, _, _, cx| cx.new(|_| Empty))
        .on_drag_move::<SliderDrag>(move |event, window, cx| {
            if event.drag(cx).0 == id {
                let position = position_in(event.bounds, event.event.position.x);
                let is_first = false;
                on_move(SliderMove { position, is_first }, window, cx);
            }
        })
}

fn position_in(bounds: Bounds<Pixels>, x: Pixels) -> f32 {
    let length = bounds.size.width - KNOB;
    if length <= px(0.) {
        return 0.;
    }
    ((x - bounds.left() - KNOB / 2.) / length).clamp(0., 1.)
}

#[cfg(test)]
mod tests {
    use gpui::{point, size};

    use super::*;

    #[test]
    fn test_the_knob_is_under_the_mouse() {
        let bounds = Bounds::new(point(px(10.), px(0.)), size(px(112.), HEIGHT));
        for (x, position) in [(0., 0.), (16., 0.), (66., 0.5), (116., 1.), (400., 1.)] {
            assert_eq!(position_in(bounds, px(x)), position, "{x}");
        }
        assert_eq!(position_in(Bounds::default(), px(5.)), 0.);
    }
}
