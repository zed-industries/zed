//! The oscilloscopes below the canvas of a simulator.

use std::sync::Arc;

use gpui::{Bounds, Hsla, MouseMoveEvent, PathBuilder, Pixels, Window, canvas, fill, point, size};
use serde::Deserialize;
use serde_json::json;
use ui::{Tooltip, prelude::*};

use crate::{LiveCanvas, LiveFrame as _};

/// The height that the traces of a scope have.
pub const SCOPE_HEIGHT: Pixels = px(110.);
/// Grid lines closer than this only blur the traces.
const SMALLEST_GRID_CELL: f64 = 8.;

#[derive(Debug, Deserialize)]
pub struct Scope {
    pub title: SharedString,
    pub seconds_per_column: f64,
    /// The time between two lines of the grid.
    pub grid_step: f64,
    pub plots: Vec<Plot>,
}

#[derive(Debug, Deserialize)]
pub struct Plot {
    pub unit: SharedString,
    /// A value is at `middle - factor * (value + offset)` pixels from the top.
    pub middle: f32,
    pub factor: f32,
    pub offset: f32,
    /// The lowest and the highest value of each column, or nothing before the
    /// recording began.
    pub columns: Vec<[Option<f32>; 2]>,
    pub highest: SharedString,
    pub lowest: SharedString,
    pub frequency: Option<SharedString>,
}

/// The point of a scope that a person looks at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScopeCursor {
    scope: usize,
    /// How far it is from the right side, where the present is.
    from_right: Pixels,
}

impl Scope {
    /// The time and the values under a cursor.
    fn reading(&self, columns_ago: usize) -> String {
        let ago = engineering(self.seconds_per_column * columns_ago as f64, "s");
        let values = self.plots.iter().filter_map(|plot| {
            let value = plot.value(columns_ago)?;
            Some(engineering(f64::from(value), &plot.unit))
        });
        std::iter::once(format!("{ago} ago"))
            .chain(values)
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

impl Plot {
    fn value(&self, columns_ago: usize) -> Option<f32> {
        let index = self.columns.len().checked_sub(columns_ago + 1)?;
        match self.columns.get(index)? {
            [Some(low), Some(high)] => Some((low + high) / 2.),
            _ => None,
        }
    }

    fn statistics(&self) -> String {
        let mut text = format!("{} to {}", self.lowest, self.highest);
        if let Some(frequency) = &self.frequency {
            text = format!("{text}, {frequency}");
        }
        text
    }
}

/// A value with three digits and a prefix for its size.
fn engineering(value: f64, unit: &str) -> String {
    const PREFIXES: [(f64, &str); 9] = [
        (1e9, "G"),
        (1e6, "M"),
        (1e3, "k"),
        (1., ""),
        (1e-3, "m"),
        (1e-6, "µ"),
        (1e-9, "n"),
        (1e-12, "p"),
        (1e-15, "f"),
    ];
    // Rounding can reach the next prefix: 999.96 mV is 1.00 V.
    let found = PREFIXES
        .into_iter()
        .find(|(size, _)| value.abs() >= size * 0.9995);
    let Some((size, prefix)) = found else {
        return format!("0 {unit}");
    };
    let scaled = value / size;
    let digits = match scaled.abs() {
        scaled if scaled >= 99.95 => 0,
        scaled if scaled >= 9.995 => 1,
        _ => 2,
    };
    format!("{scaled:.digits$} {prefix}{unit}")
}

fn plot_color(unit: &str, cx: &App) -> Hsla {
    let status = cx.theme().status();
    match unit {
        "V" => status.success,
        "A" => status.warning,
        _ => status.info,
    }
}

/// Draws the scopes beside each other, or nothing if there are none.
pub fn render_scopes<C: LiveCanvas>(canvas: &C, cx: &mut Context<C>) -> Option<AnyElement> {
    let frame = canvas.live().frame.clone();
    let frame = frame.filter(|frame| !frame.scopes().is_empty())?;
    let border = cx.theme().colors().border;
    let scopes: Vec<_> = (0..frame.scopes().len())
        .map(|index| render_scope(canvas, &frame, index, cx))
        .collect();
    Some(
        h_flex()
            .flex_none()
            .w_full()
            .border_t_1()
            .border_color(border)
            .bg(cx.theme().colors().panel_background)
            .children(scopes)
            .into_any_element(),
    )
}

fn render_scope<C: LiveCanvas>(
    canvas_view: &C,
    frame: &Arc<C::Frame>,
    index: usize,
    cx: &mut Context<C>,
) -> impl IntoElement + use<C> {
    let scope = &frame.scopes()[index];
    let cursor = canvas_view
        .live()
        .scope_cursor
        .filter(|cursor| cursor.scope == index)
        .map(|cursor| cursor.from_right);
    let mut details = h_flex().flex_1().min_w_0().gap_2().overflow_hidden();
    match cursor {
        Some(from_right) => {
            let columns_ago = f32::from(from_right).max(0.) as usize;
            details = details.child(Label::new(scope.reading(columns_ago)).size(LabelSize::XSmall));
        }
        None => {
            for plot in &scope.plots {
                let color = Color::Custom(plot_color(&plot.unit, cx));
                details = details.child(
                    Label::new(plot.statistics())
                        .size(LabelSize::XSmall)
                        .color(color),
                );
            }
        }
    }
    let scale = |is_longer: bool| {
        cx.listener(move |this: &mut C, _: &gpui::ClickEvent, _, cx| {
            let arguments = json!({ "index": index, "is_longer": is_longer });
            this.change("scale_scope", arguments, cx);
        })
    };
    let header = h_flex()
        .w_full()
        .h_6()
        .px_1()
        .gap_1()
        .child(Label::new(scope.title.clone()).size(LabelSize::XSmall))
        .child(details)
        .child(
            IconButton::new(("scope-shorter", index), IconName::Plus)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text("Show Less Time"))
                .on_click(scale(false)),
        )
        .child(
            IconButton::new(("scope-longer", index), IconName::Dash)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text("Show More Time"))
                .on_click(scale(true)),
        )
        .child(
            IconButton::new(("scope-close", index), IconName::Close)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text("Remove Scope"))
                .on_click(cx.listener(move |this: &mut C, _, _, cx| {
                    this.live_mut().scope_cursor = None;
                    this.change("remove_scope", json!({ "index": index }), cx);
                })),
        );
    let bounds = std::rc::Rc::new(std::cell::Cell::new(Bounds::<Pixels>::default()));
    let traces = canvas(
        {
            let bounds = bounds.clone();
            move |shown, _, _| bounds.set(shown)
        },
        {
            let frame = frame.clone();
            move |bounds, _, window, cx| {
                if let Some(scope) = frame.scopes().get(index) {
                    scope.paint(bounds, cursor, window, cx);
                }
            }
        },
    );
    v_flex()
        .flex_1()
        .min_w_0()
        .when(index > 0, |scope| {
            scope.border_l_1().border_color(cx.theme().colors().border)
        })
        .child(header)
        .child(
            div()
                .id(("scope", index))
                .w_full()
                .h(SCOPE_HEIGHT)
                .overflow_hidden()
                .child(traces.size_full())
                .on_mouse_move(
                    cx.listener(move |this: &mut C, event: &MouseMoveEvent, _, cx| {
                        let from_right = bounds.get().right() - event.position.x;
                        this.live_mut().scope_cursor = Some(ScopeCursor {
                            scope: index,
                            from_right,
                        });
                        cx.notify();
                    }),
                )
                .on_hover(cx.listener(|this: &mut C, is_hovered: &bool, _, cx| {
                    if !is_hovered {
                        this.live_mut().scope_cursor = None;
                        cx.notify();
                    }
                })),
        )
}

impl Scope {
    fn paint(
        &self,
        bounds: Bounds<Pixels>,
        cursor: Option<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let grid = cx.theme().colors().border_variant;
        let line = |x: Pixels| Bounds::new(point(x, bounds.top()), size(px(1.), SCOPE_HEIGHT));
        let cell = self.grid_step / self.seconds_per_column;
        if cell.is_finite() && cell >= SMALLEST_GRID_CELL {
            let mut from_right = px(cell as f32);
            while from_right < bounds.size.width {
                window.paint_quad(fill(line(bounds.right() - from_right), grid));
                from_right += px(cell as f32);
            }
        }
        for plot in &self.plots {
            let zero = bounds.top() + px(plot.middle - plot.factor * plot.offset);
            if zero > bounds.top() && zero < bounds.bottom() {
                let across =
                    Bounds::new(point(bounds.left(), zero), size(bounds.size.width, px(1.)));
                window.paint_quad(fill(across, grid));
            }
        }
        for plot in &self.plots {
            plot.paint(bounds, plot_color(&plot.unit, cx), window);
        }
        if let Some(from_right) = cursor {
            let color = cx.theme().colors().text_muted;
            window.paint_quad(fill(line(bounds.right() - from_right), color));
        }
    }
}

impl Plot {
    fn paint(&self, bounds: Bounds<Pixels>, color: Hsla, window: &mut Window) {
        let mut path = PathBuilder::stroke(px(1.5));
        let mut is_drawing = false;
        let mut is_empty = true;
        // The newest column is at the right side.
        let left = bounds.right() - px(self.columns.len() as f32);
        for (index, column) in self.columns.iter().enumerate() {
            let [Some(low), Some(high)] = *column else {
                is_drawing = false;
                continue;
            };
            let x = left + px(index as f32);
            if x < bounds.left() {
                continue;
            }
            let y =
                |value: f32| bounds.top() + px(self.middle - self.factor * (value + self.offset));
            if is_drawing {
                path.line_to(point(x, y(low)));
            } else {
                path.move_to(point(x, y(low)));
                is_drawing = true;
            }
            path.line_to(point(x, y(high)));
            is_empty = false;
        }
        if is_empty {
            return;
        }
        match path.build() {
            Ok(path) => window.paint_path(path, color),
            Err(error) => log::debug!("a trace cannot be drawn: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_values_have_three_digits() {
        for (value, text) in [
            (0., "0 V"),
            (9.4309, "9.43 V"),
            (-0.01234, "-12.3 mV"),
            (0.99996, "1.00 V"),
            (4700., "4.70 kV"),
            (150e-6, "150 µV"),
            (1e-20, "0 V"),
        ] {
            assert_eq!(engineering(value, "V"), text);
        }
    }

    #[test]
    fn test_a_cursor_reads_back_from_the_present() {
        let plot = |unit: &str, columns: Vec<[Option<f32>; 2]>| Plot {
            unit: unit.to_owned().into(),
            middle: 50.,
            factor: 1.,
            offset: 0.,
            columns,
            highest: "".into(),
            lowest: "".into(),
            frequency: None,
        };
        let scope = Scope {
            title: "Resistor".into(),
            seconds_per_column: 1e-3,
            grid_step: 0.1,
            plots: vec![
                plot("V", vec![[None; 2], [Some(1.), Some(3.)], [Some(5.); 2]]),
                plot("A", vec![[None; 2], [Some(0.001); 2], [Some(0.002); 2]]),
            ],
        };
        assert_eq!(scope.reading(0), "0 s ago · 5.00 V · 2.00 mA");
        assert_eq!(scope.reading(1), "1.00 ms ago · 2.00 V · 1.00 mA");
        assert_eq!(scope.reading(2), "2.00 ms ago");
        assert_eq!(scope.reading(9), "9.00 ms ago");
    }
}
