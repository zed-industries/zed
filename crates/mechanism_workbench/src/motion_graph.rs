//! The curve of a motor with limits, or the lift of a cam: a person drags its
//! points, and sees the speed or the lift and the acceleration that come out.

use std::{cell::Cell, rc::Rc};

use engineering_workbench::LiveCanvas as _;
use gpui::{
    Bounds, Empty, MouseButton, MouseDownEvent, PathBuilder, Pixels, Point, Window, canvas, fill,
    point, size,
};
use serde::Deserialize;
use serde_json::json;
use ui::{ContextMenu, PopoverMenu, prelude::*};

use crate::MechanismCanvas;

const HEIGHT: Pixels = px(110.);
/// Room around the curve, so that points at the border can be grabbed.
const MARGIN: Pixels = px(6.);
const POINT_RADIUS: Pixels = px(4.);
const REACH: f32 = 9.;
/// The simulator refuses points that are closer than this.
const LEAST_APART: f32 = 0.02;
const LEAST_PEAK: f32 = 0.1;
const MOST_POINTS: usize = 16;
const PRESETS: [(&str, &str); 4] = [
    ("Constant Speed", "brisk"),
    ("Smooth", "smooth"),
    ("Gentle Start", "gentle_start"),
    ("Gentle Stop", "gentle_stop"),
];

const LIFT_PRESETS: [(&str, &str); 5] = [
    ("Rise, Rest, and Fall", "angles"),
    ("Even Rise and Fall", "even"),
    ("Two Lifts", "twice"),
    ("Slow Rise, Quick Fall", "slow_rise"),
    ("Quick Rise, Slow Fall", "slow_fall"),
];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum CurveKind {
    Motion,
    Lift,
}

/// The time and the speed, as shares of the whole.
type CurvePoint = [f32; 2];

#[derive(Clone, Debug, Deserialize)]
pub struct ShownMotion {
    kind: CurveKind,
    pub points: Vec<CurvePoint>,
    speeds: Vec<f32>,
    accelerations: Vec<f32>,
    /// Where on the curve the motor or the cam is.
    now: Option<f32>,
    facts: Vec<SharedString>,
}

/// The points while a person changes them, before the simulator has them.
#[derive(Debug, Default)]
pub struct CurveEdit {
    item: usize,
    points: Vec<CurvePoint>,
    held: Option<usize>,
    is_first: bool,
    is_waiting: bool,
    is_sending: bool,
}

struct CurveDrag;

fn rounded(share: f32) -> f32 {
    (share * 100.).round() / 100.
}

/// Moves a point as far as its neighbours allow. The ends stay where they are.
fn move_point(points: &mut [CurvePoint], index: usize, [time, speed]: CurvePoint) {
    if index == 0 || index + 1 >= points.len() {
        return;
    }
    let (earliest, latest) = (
        points[index - 1][0] + LEAST_APART,
        points[index + 1][0] - LEAST_APART,
    );
    let is_only_peak = points
        .iter()
        .enumerate()
        .all(|(other, [_, speed])| other == index || *speed < LEAST_PEAK);
    let slowest = if is_only_peak { LEAST_PEAK } else { 0. };
    points[index] = [
        rounded(time).max(earliest).min(latest),
        rounded(speed).clamp(slowest, 1.),
    ];
}

/// Adds a point if there is room, and tells where it is in the list.
fn add_point(points: &mut Vec<CurvePoint>, [time, speed]: CurvePoint) -> Option<usize> {
    let index = points.partition_point(|[at, _]| *at < time);
    let time = rounded(time);
    let is_free = points
        .iter()
        .all(|[at, _]| (at - time).abs() >= LEAST_APART - 1e-4);
    if !is_free || index == 0 || index >= points.len() || points.len() >= MOST_POINTS {
        return None;
    }
    points.insert(index, [time, rounded(speed).clamp(0., 1.)]);
    Some(index)
}

fn remove_point(points: &mut Vec<CurvePoint>, index: usize) -> bool {
    let has_other_peak = points
        .iter()
        .enumerate()
        .any(|(other, [_, speed])| other != index && *speed >= LEAST_PEAK);
    let can_remove = index > 0 && index + 1 < points.len() && has_other_peak;
    if can_remove {
        points.remove(index);
    }
    can_remove
}

fn inner(bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    bounds.inset(MARGIN)
}

fn on_graph(bounds: Bounds<Pixels>, [time, speed]: CurvePoint) -> Point<Pixels> {
    let area = inner(bounds);
    point(
        area.left() + area.size.width * time,
        area.bottom() - area.size.height * speed,
    )
}

fn from_graph(bounds: Bounds<Pixels>, at: Point<Pixels>) -> CurvePoint {
    let area = inner(bounds);
    if area.size.width <= px(0.) || area.size.height <= px(0.) {
        return [0., 0.];
    }
    [
        ((at.x - area.left()) / area.size.width).clamp(0., 1.),
        ((area.bottom() - at.y) / area.size.height).clamp(0., 1.),
    ]
}

fn point_near(points: &[CurvePoint], bounds: Bounds<Pixels>, at: Point<Pixels>) -> Option<usize> {
    let distance = |shown: &CurvePoint| {
        let away = on_graph(bounds, *shown) - at;
        f32::from(away.x).hypot(f32::from(away.y))
    };
    points
        .iter()
        .enumerate()
        .map(|(index, shown)| (index, distance(shown)))
        .filter(|(_, distance)| *distance <= REACH)
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(index, _)| index)
}

impl MechanismCanvas {
    pub(crate) fn render_motion(
        &self,
        item: usize,
        motion: &ShownMotion,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let edit = self
            .curve_edit
            .as_ref()
            .filter(|edit| edit.item == item)
            .map(|edit| (edit.points.clone(), edit.held));
        let shown = motion.clone();
        let (points, held) = edit.unwrap_or_else(|| (motion.points.clone(), None));
        let bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
        let graph = canvas(
            {
                let bounds = bounds.clone();
                move |shown, _, _| bounds.set(shown)
            },
            move |bounds, _, window, cx| paint(&shown, &points, held, bounds, window, cx),
        );
        let start_points = motion.points.clone();
        let graph = div()
            .id("motion-graph")
            .debug_selector(|| "motion-graph".into())
            .w_full()
            .h(HEIGHT)
            .rounded_sm()
            .border_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().editor_background)
            .cursor_pointer()
            .child(graph.size_full())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let is_double = event.click_count == 2;
                    let (at, points) = (event.position, start_points.clone());
                    this.press_curve(item, points, bounds.get(), at, is_double, cx);
                }),
            )
            .on_drag(CurveDrag, |_, _, _, cx| cx.new(|_| Empty))
            .on_drag_move::<CurveDrag>(cx.listener(
                |this, event: &gpui::DragMoveEvent<CurveDrag>, _, cx| {
                    let to = from_graph(event.bounds, event.event.position);
                    this.drag_curve(to, cx);
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.let_go_of_curve(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.let_go_of_curve(cx)),
            );
        let (title, line, target, choices) = match motion.kind {
            CurveKind::Motion => ("Motion", "Speed", "joint", &PRESETS[..]),
            CurveKind::Lift => ("Lift over One Turn", "Lift", "cam", &LIFT_PRESETS[..]),
        };
        let this = cx.weak_entity();
        let presets = PopoverMenu::new("motion-presets")
            .trigger(
                Button::new("motion-presets-button", "Shape")
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let this = this.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    choices.iter().fold(menu, |menu, (name, preset)| {
                        let this = this.clone();
                        menu.entry(*name, None, move |_, cx| {
                            let arguments = json!({ target: item, "preset": preset });
                            let chosen = this
                                .update(cx, |this, cx| this.change("choose_curve", arguments, cx));
                            if let Err(error) = chosen {
                                log::debug!("the mechanism closed before the curve: {error}");
                            }
                        })
                    })
                }))
            });
        let small = |text: SharedString| Label::new(text).size(LabelSize::XSmall);
        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(Label::new(title).size(LabelSize::Small))
                    .child(presets),
            )
            .child(graph)
            .child(
                h_flex()
                    .gap_2()
                    .child(small(line.into()).color(Color::Accent))
                    .child(small("Acceleration".into()).color(Color::Warning)),
            )
            .children(motion.facts.iter().cloned().map(small))
            .child(
                small("Drag a point, click to add one, or double-click to remove it.".into())
                    .color(Color::Muted),
            )
            .into_any_element()
    }

    fn press_curve(
        &mut self,
        item: usize,
        points: Vec<CurvePoint>,
        bounds: Bounds<Pixels>,
        at: Point<Pixels>,
        is_double: bool,
        cx: &mut Context<Self>,
    ) {
        // An edit that is still on its way is newer than what is shown.
        let mut edit = self
            .curve_edit
            .take()
            .filter(|edit| edit.item == item)
            .unwrap_or_else(|| CurveEdit {
                item,
                points,
                ..Default::default()
            });
        let near = point_near(&edit.points, bounds, at);
        let is_changed = match near {
            Some(index) if is_double => remove_point(&mut edit.points, index),
            Some(index) => {
                edit.held = Some(index);
                false
            }
            None => {
                edit.held = add_point(&mut edit.points, from_graph(bounds, at));
                edit.held.is_some()
            }
        };
        if is_double {
            edit.held = None;
        }
        edit.is_first = true;
        edit.is_waiting |= is_changed;
        self.curve_edit = Some(edit);
        self.send_curve(cx);
        cx.notify();
    }

    fn drag_curve(&mut self, to: CurvePoint, cx: &mut Context<Self>) {
        let Some(edit) = self.curve_edit.as_mut() else {
            return;
        };
        let Some(held) = edit.held else {
            return;
        };
        let before = edit.points.get(held).copied();
        move_point(&mut edit.points, held, to);
        if edit.points.get(held).copied() == before {
            return;
        }
        edit.is_waiting = true;
        self.send_curve(cx);
        cx.notify();
    }

    fn let_go_of_curve(&mut self, cx: &mut Context<Self>) {
        if let Some(edit) = self.curve_edit.as_mut() {
            edit.held = None;
            self.send_curve(cx);
            cx.notify();
        }
    }

    /// Sends the newest curve, one at a time, and forgets it when the
    /// simulator has it.
    fn send_curve(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.curve_edit.as_mut() else {
            return;
        };
        if edit.is_sending {
            return;
        }
        if !edit.is_waiting {
            if edit.held.is_none() {
                self.curve_edit = None;
            }
            return;
        }
        edit.is_waiting = false;
        edit.is_sending = true;
        let arguments = json!({
            "item": edit.item,
            "points": edit.points,
            "is_first": std::mem::take(&mut edit.is_first),
        });
        let design = self.live().design.clone();
        let sent = design.update(cx, |design, cx| design.change("set_curve", arguments, cx));
        cx.spawn(async move |this, cx| {
            sent.await;
            let next = this.update(cx, |this, cx| {
                if let Some(edit) = this.curve_edit.as_mut() {
                    edit.is_sending = false;
                }
                this.send_curve(cx);
                this.refresh_frame(cx);
            });
            if let Err(error) = next {
                log::debug!("the mechanism closed while its curve changed: {error}");
            }
        })
        .detach();
    }
}

fn paint(
    motion: &ShownMotion,
    points: &[CurvePoint],
    held: Option<usize>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let colors = cx.theme().colors();
    let (grid, speed_color, point_color) = (colors.border_variant, colors.text_accent, colors.text);
    let acceleration_color = cx.theme().status().warning;
    let area = inner(bounds);
    for quarter in 0..=4 {
        let share = quarter as f32 / 4.;
        let across = on_graph(bounds, [0., share]);
        let up = on_graph(bounds, [share, 1.]);
        window.paint_quad(fill(
            Bounds::new(across, size(area.size.width, px(1.))),
            grid,
        ));
        window.paint_quad(fill(Bounds::new(up, size(px(1.), area.size.height)), grid));
    }
    // The acceleration goes up and down from the middle.
    let accelerations: Vec<_> = motion
        .accelerations
        .iter()
        .map(|it| 0.5 + it / 2.)
        .collect();
    paint_line(
        &accelerations,
        bounds,
        acceleration_color.opacity(0.6),
        window,
    );
    paint_line(&motion.speeds, bounds, speed_color, window);
    if let Some(now) = motion.now {
        let at = on_graph(bounds, [now, 1.]);
        let line = Bounds::new(at, size(px(1.), area.size.height));
        window.paint_quad(fill(line, point_color.opacity(0.6)));
    }
    for (index, shown) in points.iter().enumerate() {
        let is_end = index == 0 || index + 1 == points.len();
        let radius = match held {
            Some(held) if held == index => POINT_RADIUS + px(2.),
            _ if is_end => POINT_RADIUS - px(1.),
            _ => POINT_RADIUS,
        };
        let at = on_graph(bounds, *shown) - point(radius, radius);
        let dot = Bounds::new(at, size(radius * 2., radius * 2.));
        let color = if is_end { speed_color } else { point_color };
        window.paint_quad(fill(dot, color).corner_radii(radius));
    }
}

fn paint_line(shares: &[f32], bounds: Bounds<Pixels>, color: gpui::Hsla, window: &mut Window) {
    let last = shares.len().saturating_sub(1).max(1) as f32;
    let mut path = PathBuilder::stroke(px(1.5));
    for (index, share) in shares.iter().enumerate() {
        let at = on_graph(bounds, [index as f32 / last, *share]);
        if index == 0 {
            path.move_to(at);
        } else {
            path.line_to(at);
        }
    }
    match path.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::debug!("a curve cannot be drawn: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_points_stay_between_their_neighbours() {
        let mut points = vec![[0., 0.], [0.3, 1.], [1., 0.]];
        move_point(&mut points, 1, [1.4, 2.]);
        assert_eq!(points[1], [0.98, 1.]);
        move_point(&mut points, 1, [0.5, 0.]);
        assert_eq!(points[1], [0.5, LEAST_PEAK], "the motor has to move");
        move_point(&mut points, 0, [0.5, 0.5]);
        move_point(&mut points, 2, [0.5, 0.5]);
        assert_eq!([points[0], points[2]], [[0., 0.], [1., 0.]]);

        assert_eq!(add_point(&mut points, [0.7, 0.8]), Some(2));
        assert_eq!(add_point(&mut points, [0.71, 0.8]), None);
        assert_eq!(add_point(&mut points, [0., 0.8]), None);
        assert!(!remove_point(&mut points, 0));
        assert!(remove_point(&mut points, 1));
        assert!(!remove_point(&mut points, 1), "it is the last peak");
        assert_eq!(points, [[0., 0.], [0.7, 0.8], [1., 0.]]);
    }

    #[test]
    fn test_a_place_on_the_graph_is_a_point_of_the_curve() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(212.), HEIGHT));
        for shown in [[0., 0.], [0.25, 0.5], [1., 1.]] {
            let [time, speed] = from_graph(bounds, on_graph(bounds, shown));
            assert!((time - shown[0]).abs() < 1e-3 && (speed - shown[1]).abs() < 1e-3);
        }
        let points = [[0., 0.], [0.5, 1.], [1., 0.]];
        let near = on_graph(bounds, [0.52, 0.98]);
        assert_eq!(point_near(&points, bounds, near), Some(1));
        assert_eq!(
            point_near(&points, bounds, on_graph(bounds, [0.3, 0.3])),
            None
        );
    }
}
