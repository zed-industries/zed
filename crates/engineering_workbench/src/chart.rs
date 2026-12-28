//! Charts of what an engine calculated.

use std::{cell::Cell, rc::Rc};

use gpui::{
    Bounds, Hsla, MouseMoveEvent, PathBuilder, Pixels, Point, TextAlign, TextRun, Window, canvas,
    fill, point, size,
};
use serde::Deserialize;
use ui::prelude::*;

const TEXT_SIZE: Pixels = px(10.);
/// The room for the numbers beside and below a chart.
const LEFT_ROOM: Pixels = px(46.);
const BOTTOM_ROOM: Pixels = px(16.);
const TOP_ROOM: Pixels = px(6.);
const RIGHT_ROOM: Pixels = px(12.);

#[derive(Clone, Debug, Deserialize)]
pub struct Axis {
    pub name: SharedString,
    pub unit: SharedString,
    /// The value at the left or at the bottom. It can be the higher one.
    pub lowest: f64,
    pub highest: f64,
    pub is_logarithmic: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Main,
    Second,
    Muted,
    Limit,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChartLine {
    pub name: SharedString,
    pub tone: Tone,
    pub points: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChartMark {
    pub name: SharedString,
    pub at: [f64; 2],
}

#[derive(Clone, Debug, Deserialize)]
pub struct Chart {
    pub title: SharedString,
    pub across: Axis,
    pub up: Axis,
    pub lines: Vec<ChartLine>,
    pub marks: Vec<ChartMark>,
}

/// The chart that a person points at, and how far from its left side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChartCursor {
    pub chart: usize,
    pub share: f32,
}

impl Tone {
    fn color(self, cx: &App) -> Hsla {
        let colors = cx.theme().colors();
        let status = cx.theme().status();
        match self {
            Self::Main => status.info,
            Self::Second => status.warning,
            Self::Muted => colors.text_muted,
            Self::Limit => status.error,
        }
    }
}

impl Axis {
    /// Where a value is, from zero at the start to one at the end.
    fn share(&self, value: f64) -> f64 {
        let place = |value: f64| {
            if self.is_logarithmic {
                value.max(f64::MIN_POSITIVE).log10()
            } else {
                value
            }
        };
        let (start, end) = (place(self.lowest), place(self.highest));
        (place(value) - start) / (end - start)
    }

    fn value(&self, share: f64) -> f64 {
        if self.is_logarithmic {
            self.lowest * (self.highest / self.lowest).powf(share)
        } else {
            self.lowest + (self.highest - self.lowest) * share
        }
    }

    /// Round values to write beside the axis, at most about as many as wanted.
    fn ticks(&self, wanted: usize) -> Vec<f64> {
        let (low, high) = (self.lowest.min(self.highest), self.lowest.max(self.highest));
        let wanted = wanted.max(1) as f64;
        if !low.is_finite() || !high.is_finite() || low >= high {
            return Vec::new();
        }
        if self.is_logarithmic && low > 0. {
            let (first, last) = (low.log10().ceil() as i32, high.log10().floor() as i32);
            let step = (f64::from(last - first + 1) / wanted).ceil().max(1.) as usize;
            let powers = (first..=last).step_by(step);
            return powers.map(|power| 10_f64.powi(power)).collect();
        }
        let rough = (high - low) / wanted;
        let size = 10_f64.powf(rough.log10().floor());
        let step = [1., 2., 5., 10.]
            .into_iter()
            .map(|factor| factor * size)
            .find(|step| *step >= rough * 0.999)
            .unwrap_or(rough);
        let first = (low / step).ceil() as i64;
        let last = (high / step).floor() as i64;
        (first..=last).map(|index| index as f64 * step).collect()
    }
}

fn number(value: f64) -> String {
    if value == 0. {
        return "0".into();
    }
    let size = value.abs().log10().floor() as i32;
    if !(-3..6).contains(&size) {
        return format!("{value:.1e}");
    }
    let digits = (2 - size).max(0) as usize;
    let text = format!("{value:.digits$}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        text
    }
}

fn with_unit(value: f64, unit: &str) -> String {
    match unit {
        "" => number(value),
        "°" | "%" => format!("{}{unit}", number(value)),
        _ => format!("{} {unit}", number(value)),
    }
}

impl ChartLine {
    /// The value at a place. A line can cross it more than once, such as the
    /// polar of a wing, and then the first crossing counts.
    fn at(&self, across: f64) -> Option<f64> {
        self.points.windows(2).find_map(|pair| {
            let [[from, one], [to, other]] = [pair[0], pair[1]];
            let is_between = from.min(to) <= across && across <= from.max(to);
            let share = if from == to {
                0.
            } else {
                (across - from) / (to - from)
            };
            is_between.then_some(one + (other - one) * share)
        })
    }
}

impl Chart {
    /// What is under the cursor.
    fn reading(&self, share: f32) -> String {
        let across = self.across.value(f64::from(share));
        let values = self.lines.iter().filter_map(|line| {
            let value = with_unit(line.at(across)?, &self.up.unit);
            Some(format!("{} {value}", line.name))
        });
        std::iter::once(with_unit(across, &self.across.unit))
            .chain(values)
            .collect::<Vec<_>>()
            .join(" · ")
    }

    fn paint(
        &self,
        bounds: Bounds<Pixels>,
        cursor: Option<f32>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let plot = plot_bounds(bounds);
        if plot.size.width <= px(0.) || plot.size.height <= px(0.) {
            return;
        }
        let colors = cx.theme().colors();
        let (grid, zero, muted) = (colors.border_variant, colors.border, colors.text_muted);
        let on_screen = |[across, up]: [f64; 2]| {
            point(
                plot.left() + plot.size.width * self.across.share(across) as f32,
                plot.bottom() - plot.size.height * self.up.share(up) as f32,
            )
        };
        let columns = (f32::from(plot.size.width) / 60.) as usize;
        for tick in self.across.ticks(columns) {
            let x = on_screen([tick, self.up.lowest]).x;
            let line = Bounds::new(point(x, plot.top()), size(px(1.), plot.size.height));
            window.paint_quad(fill(line, if tick == 0. { zero } else { grid }));
            let at = point(x, plot.bottom() + px(2.));
            paint_text(number(tick), at, TextAlign::Center, muted, window, cx);
        }
        let rows = (f32::from(plot.size.height) / 28.) as usize;
        for tick in self.up.ticks(rows) {
            let y = on_screen([self.across.lowest, tick]).y;
            let line = Bounds::new(point(plot.left(), y), size(plot.size.width, px(1.)));
            window.paint_quad(fill(line, if tick == 0. { zero } else { grid }));
            let at = point(plot.left() - px(4.), y - TEXT_SIZE * 0.7);
            paint_text(number(tick), at, TextAlign::Right, muted, window, cx);
        }
        let mask = gpui::ContentMask { bounds: plot };
        window.with_content_mask(Some(mask), |window| {
            // The most important line is drawn last, on top of the others.
            for line in self.lines.iter().rev() {
                let mut path = PathBuilder::stroke(px(1.5));
                if line.tone == Tone::Limit {
                    path = path.dash_array(&[px(4.), px(4.)]);
                }
                let mut is_drawing = false;
                for at in &line.points {
                    let at = on_screen(*at);
                    if !f32::from(at.x).is_finite() || !f32::from(at.y).is_finite() {
                        is_drawing = false;
                    } else if is_drawing {
                        path.line_to(at);
                    } else {
                        path.move_to(at);
                        is_drawing = true;
                    }
                }
                if line.points.len() > 1 {
                    match path.build() {
                        Ok(path) => window.paint_path(path, line.tone.color(cx)),
                        Err(error) => log::debug!("a line cannot be drawn: {error}"),
                    }
                }
            }
            for mark in &self.marks {
                let at = on_screen(mark.at);
                let dot = Bounds::centered_at(at, size(px(7.), px(7.)));
                window.paint_quad(fill(dot, Tone::Main.color(cx)).corner_radii(px(3.5)));
                let is_right = at.x > plot.left() + plot.size.width * 0.75;
                let (offset, align) = if is_right {
                    (px(-7.), TextAlign::Right)
                } else {
                    (px(7.), TextAlign::Left)
                };
                let text = cx.theme().colors().text;
                let at = at + point(offset, -TEXT_SIZE * 1.5);
                paint_text(mark.name.to_string(), at, align, text, window, cx);
            }
        });
        if let Some(share) = cursor {
            let x = plot.left() + plot.size.width * share;
            let line = Bounds::new(point(x, plot.top()), size(px(1.), plot.size.height));
            window.paint_quad(fill(line, muted));
        }
    }
}

fn plot_bounds(bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds::from_corners(
        bounds.origin + point(LEFT_ROOM, TOP_ROOM),
        bounds.bottom_right() - point(RIGHT_ROOM, BOTTOM_ROOM),
    )
}

fn paint_text(
    text: String,
    at: Point<Pixels>,
    align: TextAlign,
    color: Hsla,
    window: &mut Window,
    cx: &mut App,
) {
    if text.is_empty() {
        return;
    }
    let run = TextRun {
        len: text.len(),
        font: window.text_style().font(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let text_system = window.text_system().clone();
    let line = text_system.shape_line(text.into(), TEXT_SIZE, &[run], None);
    let left = match align {
        TextAlign::Left => at.x,
        TextAlign::Center => at.x - line.width() / 2.,
        TextAlign::Right => at.x - line.width(),
    };
    let height = TEXT_SIZE * 1.4;
    if let Err(error) = line.paint(point(left, at.y), height, TextAlign::Left, None, window, cx) {
        log::debug!("a number of a chart cannot be drawn: {error:#}");
    }
}

/// Draws a chart that fills its parent. The function hears where the mouse is
/// in it, or that it left.
pub fn render_chart(
    index: usize,
    chart: Rc<Chart>,
    cursor: Option<ChartCursor>,
    on_point: impl Fn(Option<ChartCursor>, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let cursor = cursor
        .filter(|cursor| cursor.chart == index)
        .map(|cursor| cursor.share);
    let small = |text: SharedString| Label::new(text).size(LabelSize::XSmall);
    let mut details = h_flex().flex_1().min_w_0().gap_2().overflow_hidden();
    match cursor {
        Some(share) => details = details.child(small(chart.reading(share).into()).truncate()),
        None if chart.lines.len() > 1 => {
            for line in &chart.lines {
                let color = Color::Custom(line.tone.color(cx));
                details = details.child(small(line.name.clone()).color(color));
            }
        }
        None => {}
    }
    let axis = |axis: &Axis| match axis.unit.as_ref() {
        "" => axis.name.clone(),
        unit => format!("{} ({unit})", axis.name).into(),
    };
    let names = format!("{} · {}", axis(&chart.up), axis(&chart.across));
    let header = h_flex()
        .w_full()
        .h_6()
        .px_1()
        .gap_2()
        .child(small(chart.title.clone()))
        .child(details)
        .when(cursor.is_none(), |header| {
            header.child(small(names.into()).color(Color::Muted))
        });
    let bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
    let drawing = canvas(
        {
            let bounds = bounds.clone();
            move |shown, _, _| bounds.set(plot_bounds(shown))
        },
        move |bounds, _, window, cx| chart.paint(bounds, cursor, window, cx),
    );
    let on_point = Rc::new(on_point);
    v_flex()
        .size_full()
        .debug_selector(|| format!("chart-{index}"))
        .child(header)
        .child(
            div()
                .id(("chart", index))
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(drawing.size_full())
                .on_mouse_move({
                    let on_point = on_point.clone();
                    move |event: &MouseMoveEvent, _, cx| {
                        let plot = bounds.get();
                        let share = (event.position.x - plot.left()) / plot.size.width;
                        let is_inside = (0. ..=1.).contains(&share);
                        let cursor = is_inside.then_some(ChartCursor {
                            chart: index,
                            share,
                        });
                        on_point(cursor, cx);
                    }
                })
                .on_hover(move |is_hovered, _, cx| {
                    if !is_hovered {
                        on_point(None, cx);
                    }
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn axis(lowest: f64, highest: f64, is_logarithmic: bool) -> Axis {
        Axis {
            name: "Time".into(),
            unit: "s".into(),
            lowest,
            highest,
            is_logarithmic,
        }
    }

    #[test]
    fn test_ticks_are_round_and_inside() {
        assert_eq!(axis(-0.3, 5.2, false).ticks(6), [0., 1., 2., 3., 4., 5.]);
        assert_eq!(axis(1., -2., false).ticks(3), [-2., -1., 0., 1.]);
        assert_eq!(axis(0.02, 300., true).ticks(9), [0.1, 1., 10., 100.]);
        assert_eq!(axis(1., 1., false).ticks(5), Vec::<f64>::new());
        assert_eq!(axis(0., f64::NAN, false).ticks(5), Vec::<f64>::new());
    }

    #[test]
    fn test_places_and_values_belong_together() {
        for axis in [
            axis(0., 8., false),
            axis(1., -5., false),
            axis(0.1, 1e3, true),
        ] {
            for share in [0., 0.3, 1.] {
                assert!((axis.share(axis.value(share)) - share).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn test_the_cursor_reads_all_lines() {
        let line = |name: &'static str, points: &[[f64; 2]]| ChartLine {
            name: name.into(),
            tone: Tone::Main,
            points: points.to_vec(),
        };
        let mut up = axis(0., 10., false);
        up.unit = "V".into();
        let chart = Chart {
            title: "Response".into(),
            across: axis(0., 4., false),
            up,
            lines: vec![
                line("Output", &[[0., 0.], [4., 8.]]),
                line("Late", &[[3., 1.], [4., 1.]]),
            ],
            marks: Vec::new(),
        };
        assert_eq!(chart.reading(0.25), "1 s · Output 2 V");
        assert_eq!(chart.reading(1.), "4 s · Output 8 V · Late 1 V");
        assert_eq!(number(0.012345), "0.0123");
        assert_eq!(number(-1234.5), "-1234");
    }
}
