//! Charts of what an engine calculated.

use std::{cell::Cell, rc::Rc};

use gpui::{
    BorderStyle, Bounds, CursorStyle, Empty, HitboxBehavior, Hsla, MouseButton, MouseDownEvent,
    MouseMoveEvent, PathBuilder, Pixels, Point, Size, TextAlign, TextRun, Window, canvas, fill,
    point, quad, size,
};
use serde::Deserialize;
use ui::prelude::*;

const TEXT_SIZE: Pixels = px(10.);
/// The room for the numbers beside and below a chart.
const LEFT_ROOM: Pixels = px(46.);
const BOTTOM_ROOM: Pixels = px(16.);
const TOP_ROOM: Pixels = px(6.);
const RIGHT_ROOM: Pixels = px(12.);
/// How close to a handle the mouse takes hold of it.
const REACH: Pixels = px(10.);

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
    Third,
    Fourth,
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
    pub shape: Shape,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    Dot,
    Cross,
    Circle,
    Square,
}

/// Something in a chart that a person can drag.
#[derive(Clone, Debug, Deserialize)]
pub struct ChartHandle {
    pub id: SharedString,
    pub shape: Shape,
    pub at: [f64; 2],
}

#[derive(Clone, Debug, Deserialize)]
pub struct Chart {
    pub id: SharedString,
    pub title: SharedString,
    pub across: Axis,
    pub up: Axis,
    pub lines: Vec<ChartLine>,
    pub marks: Vec<ChartMark>,
    pub handles: Vec<ChartHandle>,
    /// Whether both axes are places, so that a point has no single value.
    pub is_map: bool,
    /// Whether both axes have the same scale, so that circles are round.
    pub is_even: bool,
}

/// The chart that a person points at, how far from its left side, and the
/// values there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChartCursor {
    pub chart: usize,
    pub share: f32,
    pub at: [f64; 2],
}

/// A handle that a person holds. The axes stay as they were until it is let
/// go, because a chart that scales itself would move away under the mouse.
#[derive(Clone, Debug)]
pub struct ChartHold {
    pub chart: SharedString,
    pub handle: SharedString,
    axes: [Axis; 2],
}

#[derive(Debug)]
pub enum ChartEvent {
    /// Where the mouse is, or that it left.
    Point(Option<ChartCursor>),
    Hold(ChartHold),
    /// Where the held handle should go.
    Drag([f64; 2]),
    Release,
}

struct ChartDrag(SharedString);

impl Tone {
    fn color(self, cx: &App) -> Hsla {
        let colors = cx.theme().colors();
        let status = cx.theme().status();
        match self {
            Self::Main => status.info,
            Self::Second => status.warning,
            Self::Third => status.success,
            Self::Fourth => colors.terminal_ansi_magenta,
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
    /// The axes of a drawing with this size.
    fn axes(&self, plot: Size<Pixels>) -> [Axis; 2] {
        let mut axes = [self.across.clone(), self.up.clone()];
        let lengths = [plot.width, plot.height].map(|length| f64::from(f32::from(length)));
        if self.is_even && lengths.iter().all(|length| *length > 0.) {
            let scale = |index: usize| (axes[index].highest - axes[index].lowest) / lengths[index];
            let scale = scale(0).max(scale(1));
            for (axis, length) in axes.iter_mut().zip(lengths) {
                let middle = (axis.lowest + axis.highest) / 2.;
                axis.lowest = middle - scale * length / 2.;
                axis.highest = middle + scale * length / 2.;
            }
        }
        axes
    }

    /// Where a point is in a drawing of this chart.
    pub fn place(&self, bounds: Bounds<Pixels>, [across, up]: [f64; 2]) -> Point<Pixels> {
        let plot = plot_bounds(bounds);
        let axes = self.axes(plot.size);
        point(
            plot.left() + plot.size.width * axes[0].share(across) as f32,
            plot.bottom() - plot.size.height * axes[1].share(up) as f32,
        )
    }

    /// What is under the cursor.
    fn reading(&self, [across, up]: [f64; 2]) -> String {
        if self.is_map {
            return format!(
                "{} {} · {} {}",
                self.across.name,
                with_unit(across, &self.across.unit),
                self.up.name,
                with_unit(up, &self.up.unit)
            );
        }
        let lines = self.lines.iter().filter(|line| !line.name.is_empty());
        let values = lines.filter_map(|line| {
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
        axes: &[Axis; 2],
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
        let [axis_across, axis_up] = axes;
        let on_screen = |[across, up]: [f64; 2]| {
            point(
                plot.left() + plot.size.width * axis_across.share(across) as f32,
                plot.bottom() - plot.size.height * axis_up.share(up) as f32,
            )
        };
        let columns = (f32::from(plot.size.width) / 60.) as usize;
        for tick in axis_across.ticks(columns) {
            let x = on_screen([tick, axis_up.lowest]).x;
            let line = Bounds::new(point(x, plot.top()), size(px(1.), plot.size.height));
            window.paint_quad(fill(line, if tick == 0. { zero } else { grid }));
            let at = point(x, plot.bottom() + px(2.));
            paint_text(number(tick), at, TextAlign::Center, muted, window, cx);
        }
        let rows = (f32::from(plot.size.height) / 28.) as usize;
        for tick in axis_up.ticks(rows) {
            let y = on_screen([axis_across.lowest, tick]).y;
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
                paint_shape(mark.shape, at, px(7.), Tone::Main.color(cx), window);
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
            for handle in &self.handles {
                let at = on_screen(handle.at);
                paint_shape(handle.shape, at, px(10.), Tone::Second.color(cx), window);
            }
        });
        if let Some(share) = cursor {
            let x = plot.left() + plot.size.width * share;
            let line = Bounds::new(point(x, plot.top()), size(px(1.), plot.size.height));
            window.paint_quad(fill(line, muted));
        }
    }
}

/// The handle under the mouse, if there is one.
fn handle_at<'a>(
    handles: &'a [ChartHandle],
    axes: &[Axis; 2],
    plot: Bounds<Pixels>,
    mouse: Point<Pixels>,
) -> Option<&'a ChartHandle> {
    let distance = |handle: &ChartHandle| {
        let [across, up] = handle.at;
        let x = plot.left() + plot.size.width * axes[0].share(across) as f32;
        let y = plot.bottom() - plot.size.height * axes[1].share(up) as f32;
        f32::from(mouse.x - x).hypot(f32::from(mouse.y - y))
    };
    let near = handles.iter().map(|handle| (distance(handle), handle));
    near.filter(|(distance, _)| *distance <= f32::from(REACH))
        .min_by(|(one, _), (other, _)| one.total_cmp(other))
        .map(|(_, handle)| handle)
}

fn paint_shape(shape: Shape, at: Point<Pixels>, length: Pixels, color: Hsla, window: &mut Window) {
    if !f32::from(at.x).is_finite() || !f32::from(at.y).is_finite() {
        return;
    }
    let bounds = Bounds::centered_at(at, size(length, length));
    let outline = |radius: Pixels| {
        let clear = gpui::transparent_black();
        quad(bounds, radius, clear, px(1.5), color, BorderStyle::Solid)
    };
    match shape {
        Shape::Dot => window.paint_quad(fill(bounds, color).corner_radii(length / 2.)),
        Shape::Circle => window.paint_quad(outline(length / 2.)),
        Shape::Square => window.paint_quad(outline(px(0.))),
        Shape::Cross => {
            let mut path = PathBuilder::stroke(px(1.5));
            path.move_to(bounds.origin);
            path.line_to(bounds.bottom_right());
            path.move_to(bounds.top_right());
            path.line_to(bounds.bottom_left());
            match path.build() {
                Ok(path) => window.paint_path(path, color),
                Err(error) => log::debug!("a cross cannot be drawn: {error}"),
            }
        }
    }
}

fn plot_bounds(bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds::from_corners(
        bounds.origin + point(LEFT_ROOM, TOP_ROOM),
        bounds.bottom_right() - point(RIGHT_ROOM, BOTTOM_ROOM),
    )
}

pub(crate) fn paint_text(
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

/// The values at a place, or at the edge next to it.
fn values_at(axes: &[Axis; 2], plot: Bounds<Pixels>, place: Point<Pixels>) -> [f64; 2] {
    let across = (place.x - plot.left()) / plot.size.width;
    let up = (plot.bottom() - place.y) / plot.size.height;
    [
        axes[0].value(f64::from(across.clamp(0., 1.))),
        axes[1].value(f64::from(up.clamp(0., 1.))),
    ]
}

/// Draws a chart that fills its parent, and tells what the mouse does in it.
pub fn render_chart(
    index: usize,
    chart: Rc<Chart>,
    cursor: Option<ChartCursor>,
    hold: Option<&ChartHold>,
    on_event: impl Fn(ChartEvent, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let cursor = cursor.filter(|cursor| cursor.chart == index);
    let hold = hold.filter(|hold| hold.chart == chart.id).cloned();
    let small = |text: SharedString| Label::new(text).size(LabelSize::XSmall);
    let mut details = h_flex().flex_1().min_w_0().gap_2().overflow_hidden();
    let named = chart.lines.iter().filter(|line| !line.name.is_empty());
    match cursor {
        Some(cursor) => {
            details = details.child(small(chart.reading(cursor.at).into()).truncate());
        }
        None if named.clone().count() > 1 => {
            for line in named {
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
    let axes_for = {
        let (chart, hold) = (chart.clone(), hold.clone());
        move |plot: Size<Pixels>| match &hold {
            Some(hold) => hold.axes.clone(),
            None => chart.axes(plot),
        }
    };
    let is_held = hold.is_some();
    let drawing = canvas(
        {
            let bounds = bounds.clone();
            move |shown, window, _| {
                bounds.set(plot_bounds(shown));
                window.insert_hitbox(shown, HitboxBehavior::Normal)
            }
        },
        {
            let (chart, axes_for) = (chart.clone(), axes_for.clone());
            move |bounds, hitbox, window, cx| {
                let plot = plot_bounds(bounds);
                let axes = axes_for(plot.size);
                let line = cursor.filter(|_| !chart.is_map && !is_held);
                chart.paint(bounds, &axes, line.map(|line| line.share), window, cx);
                let mouse = window.mouse_position();
                if is_held {
                    window.set_cursor_style(CursorStyle::ClosedHand, &hitbox);
                } else if handle_at(&chart.handles, &axes, plot, mouse).is_some() {
                    window.set_cursor_style(CursorStyle::OpenHand, &hitbox);
                }
            }
        },
    );
    let on_event = Rc::new(on_event);
    let selector = format!("chart-{}", chart.id);
    let mut area = div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(|| selector)
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .child(drawing.size_full())
        .on_mouse_move({
            let (on_event, bounds) = (on_event.clone(), bounds.clone());
            let axes_for = axes_for.clone();
            move |event: &MouseMoveEvent, _, cx| {
                let plot = bounds.get();
                let share = (event.position.x - plot.left()) / plot.size.width;
                let is_inside = (0. ..=1.).contains(&share);
                let cursor = is_inside.then(|| ChartCursor {
                    chart: index,
                    share,
                    at: values_at(&axes_for(plot.size), plot, event.position),
                });
                on_event(ChartEvent::Point(cursor), cx);
            }
        })
        .on_hover({
            let on_event = on_event.clone();
            move |is_hovered, _, cx| {
                if !is_hovered {
                    on_event(ChartEvent::Point(None), cx);
                }
            }
        });
    if !chart.handles.is_empty() || is_held {
        let id = chart.id.clone();
        let release = {
            let on_event = on_event.clone();
            move |_: &gpui::MouseUpEvent, _: &mut Window, cx: &mut App| {
                if is_held {
                    on_event(ChartEvent::Release, cx);
                }
            }
        };
        area = area
            .on_mouse_down(MouseButton::Left, {
                let (on_event, bounds, chart) = (on_event.clone(), bounds, chart);
                let axes_for = axes_for.clone();
                move |event: &MouseDownEvent, _, cx| {
                    let plot = bounds.get();
                    let axes = axes_for(plot.size);
                    if let Some(handle) = handle_at(&chart.handles, &axes, plot, event.position) {
                        let hold = ChartHold {
                            chart: chart.id.clone(),
                            handle: handle.id.clone(),
                            axes,
                        };
                        on_event(ChartEvent::Hold(hold), cx);
                    }
                }
            })
            .on_drag(ChartDrag(id.clone()), |_, _, _, cx| cx.new(|_| Empty))
            .on_drag_move::<ChartDrag>(move |event, _, cx| {
                if is_held && event.drag(cx).0 == id {
                    let plot = plot_bounds(event.bounds);
                    let to = values_at(&axes_for(plot.size), plot, event.event.position);
                    on_event(ChartEvent::Drag(to), cx);
                }
            })
            .on_mouse_up(MouseButton::Left, release.clone())
            .on_mouse_up_out(MouseButton::Left, release);
    }
    v_flex()
        .size_full()
        .child(header)
        .child(area)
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
    fn test_the_nearest_handle_is_taken() {
        let handle = |id: &'static str, at| ChartHandle {
            id: id.into(),
            shape: Shape::Circle,
            at,
        };
        let axes = [axis(0., 10., false), axis(0., 10., false)];
        let handles = [handle("one", [5., 5.]), handle("two", [5.5, 5.])];
        let plot = Bounds::new(point(px(20.), px(0.)), size(px(100.), px(100.)));
        let held = |x: f32| {
            let handle = handle_at(&handles, &axes, plot, point(px(x), px(50.)));
            handle.map(|handle| handle.id.as_ref())
        };
        assert_eq!(held(71.), Some("one"));
        assert_eq!(held(74.), Some("two"));
        assert_eq!(held(90.), None);
        let to = values_at(&axes, plot, point(px(500.), px(75.)));
        assert_eq!(to, [10., 2.5]);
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
            id: "response".into(),
            title: "Response".into(),
            across: axis(0., 4., false),
            up,
            lines: vec![
                line("Output", &[[0., 0.], [4., 8.]]),
                line("Late", &[[3., 1.], [4., 1.]]),
                line("", &[[0., 0.], [4., 0.]]),
            ],
            marks: Vec::new(),
            handles: Vec::new(),
            is_map: false,
            is_even: false,
        };
        assert_eq!(chart.reading([1., 0.]), "1 s · Output 2 V");
        assert_eq!(chart.reading([4., 0.]), "4 s · Output 8 V · Late 1 V");
        let map = Chart {
            is_map: true,
            is_even: true,
            ..chart
        };
        assert_eq!(map.reading([1., 0.5]), "Time 1 s · Time 0.5 V");
        // The shorter side decides, and the middle stays.
        let [across, up] = map.axes(size(px(100.), px(100.)));
        assert_eq!([across.lowest, across.highest], [-3., 7.]);
        assert_eq!([up.lowest, up.highest], [0., 10.]);
        assert_eq!(number(0.012345), "0.0123");
        assert_eq!(number(-1234.5), "-1234");
    }
}
