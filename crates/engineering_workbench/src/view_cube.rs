use gpui::{
    Bounds, Context, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathBuilder,
    Pixels, Point, TextAlign, canvas, point,
};
use ui::prelude::*;

use crate::{
    camera::{Camera, Vector, add, dot, scaled},
    chart::paint_text,
};

/// The room for the cube, in which it can turn freely.
const ROOM: Pixels = px(96.);
/// Half a side of the cube, in points.
const HALF_SIDE: f32 = 26.;
/// Where the part of a side begins that stands for its edge, from the middle.
const EDGE_START: f32 = 0.6;
/// A side that is seen flatter than this has no room for its name.
const LEAST_NAMED: f32 = 0.35;
const DRAG_THRESHOLD: f32 = 3.;

/// The sides, by the axis they cross and the end of it.
const SIDES: [(&str, usize, f32); 6] = [
    ("Right", 0, 1.),
    ("Left", 0, -1.),
    ("Back", 1, 1.),
    ("Front", 1, -1.),
    ("Top", 2, 1.),
    ("Bottom", 2, -1.),
];

/// A cube in the corner of a 3D canvas that shows from where the part is seen.
/// A click on a side, an edge or a corner looks from there, and a drag turns
/// the part.
#[derive(Default)]
pub struct ViewCube {
    hold: Option<Hold>,
    /// The side, edge or corner under the mouse.
    hovered: Option<Vector>,
    /// The middle of the cube in the window.
    middle: Point<Pixels>,
}

struct Hold {
    start: Point<Pixels>,
    last: Point<Pixels>,
    has_moved: bool,
}

/// The direction from the middle of the cube to the side, edge or corner that
/// shows at a place, which is measured from the middle of the room.
fn direction_at(camera: &Camera, place: Point<Pixels>) -> Option<Vector> {
    let [x, y] = [place.x, -place.y].map(|side| side.as_f32() / HALF_SIDE);
    let back = camera.back();
    let origin = add(scaled(camera.right, x), scaled(camera.up, y));
    SIDES.iter().find_map(|&(_, axis, end)| {
        if back[axis] * end < 1e-3 {
            return None;
        }
        let at = add(origin, scaled(back, (end - origin[axis]) / back[axis]));
        let is_inside = (0..3).all(|other| other == axis || at[other].abs() <= 1.);
        is_inside.then(|| {
            std::array::from_fn(|other| {
                if other == axis {
                    end
                } else if at[other].abs() > EDGE_START {
                    at[other].signum()
                } else {
                    0.
                }
            })
        })
    })
}

/// The part of a side that stands for a direction, as its corners.
fn cell(axis: usize, end: f32, direction: Vector) -> Option<[Vector; 4]> {
    if direction[axis] != end {
        return None;
    }
    let range = |along: usize| match direction[along] {
        0. => [-EDGE_START, EDGE_START],
        side => [side * EDGE_START, side],
    };
    Some(corners(axis, end, range))
}

fn corners(axis: usize, end: f32, range: impl Fn(usize) -> [f32; 2]) -> [Vector; 4] {
    let (first, second) = ((axis + 1) % 3, (axis + 2) % 3);
    let (across, along) = (range(first), range(second));
    [(0, 0), (1, 0), (1, 1), (0, 1)].map(|(one, other)| {
        let mut corner = [0.; 3];
        corner[axis] = end;
        corner[first] = across[one];
        corner[second] = along[other];
        corner
    })
}

impl ViewCube {
    fn paint(&self, camera: &Camera, window: &mut Window, cx: &mut App) {
        let middle = self.middle;
        let on_screen = |corner: Vector| {
            middle
                + point(
                    px(dot(corner, camera.right) * HALF_SIDE),
                    px(-dot(corner, camera.up) * HALF_SIDE),
                )
        };
        let colors = cx.theme().colors().clone();
        for &(name, axis, end) in &SIDES {
            let facing = camera.back()[axis] * end;
            if facing < 1e-3 {
                continue;
            }
            let outline = corners(axis, end, |_| [-1., 1.]).map(on_screen);
            paint_shape(outline, None, colors.elevated_surface_background, window);
            let shade = colors.text.opacity(0.14 * (1. - facing));
            paint_shape(outline, None, shade, window);
            let hovered = self
                .hovered
                .and_then(|direction| cell(axis, end, direction));
            if let Some(hovered) = hovered {
                let color = colors.text_accent.opacity(0.4);
                paint_shape(hovered.map(on_screen), None, color, window);
            }
            paint_shape(outline, Some(px(1.)), colors.text_muted, window);
            if facing > LEAST_NAMED {
                let mut center = [0.; 3];
                center[axis] = end;
                let at = on_screen(center) - point(px(0.), px(7.));
                paint_text(name.into(), at, TextAlign::Center, colors.text, window, cx);
            }
        }
    }

    fn handle_move(&mut self, event: &MouseMoveEvent, camera: &mut Camera) -> bool {
        let Some(hold) = &mut self.hold else {
            return false;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            // The button was released outside the window.
            self.hold = None;
            return true;
        }
        let moved = event.position - hold.start;
        if !hold.has_moved && moved.x.as_f32().hypot(moved.y.as_f32()) < DRAG_THRESHOLD {
            return false;
        }
        hold.has_moved = true;
        camera.orbit(event.position - hold.last);
        hold.last = event.position;
        self.hovered = None;
        true
    }
}

fn paint_shape(
    corners: [Point<Pixels>; 4],
    line_width: Option<Pixels>,
    color: Hsla,
    window: &mut Window,
) {
    let mut path = line_width.map_or_else(PathBuilder::fill, PathBuilder::stroke);
    path.move_to(corners[0]);
    for corner in &corners[1..] {
        path.line_to(*corner);
    }
    path.close();
    match path.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::debug!("a side of the view cube cannot be drawn: {error}"),
    }
}

/// Draws the cube of a view, which has it next to its camera.
pub fn render_view_cube<T: 'static>(
    parts: fn(&mut T) -> (&mut ViewCube, &mut Option<Camera>),
    cx: &mut Context<T>,
) -> AnyElement {
    let this = cx.entity();
    let drawing = canvas(
        |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window, cx| {
            this.update(cx, |this, cx| {
                let (cube, camera) = parts(this);
                if let Some(camera) = camera {
                    cube.middle = bounds.center();
                    cube.paint(camera, window, cx);
                }
            });
            // A drag goes on outside the cube.
            window.on_mouse_event({
                let this = this.clone();
                move |event: &MouseMoveEvent, phase, _, cx| {
                    if !phase.capture() {
                        return;
                    }
                    this.update(cx, |this, cx| {
                        let (cube, camera) = parts(this);
                        let Some(camera) = camera else {
                            return;
                        };
                        if cube.handle_move(event, camera) {
                            cx.notify();
                        }
                    });
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if !phase.capture() || event.button != MouseButton::Left {
                    return;
                }
                this.update(cx, |this, cx| {
                    let (cube, camera) = parts(this);
                    let Some(hold) = cube.hold.take() else {
                        return;
                    };
                    if let Some(camera) = camera
                        && !hold.has_moved
                        && let Some(from) = direction_at(camera, hold.start - cube.middle)
                    {
                        camera.look_from(from);
                    }
                    cx.notify();
                });
            });
        },
    );
    div()
        .id("view-cube")
        .debug_selector(|| "view-cube".into())
        .size(ROOM)
        .occlude()
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                parts(this).0.hold = Some(Hold {
                    start: event.position,
                    last: event.position,
                    has_moved: false,
                });
                cx.stop_propagation();
            }),
        )
        .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
            let (cube, camera) = parts(this);
            let Some(camera) = camera.as_ref().filter(|_| cube.hold.is_none()) else {
                return;
            };
            let hovered = direction_at(camera, event.position - cube.middle);
            if cube.hovered != hovered {
                cube.hovered = hovered;
                cx.notify();
            }
        }))
        .on_hover(cx.listener(move |this, is_hovered: &bool, _, cx| {
            if !is_hovered {
                parts(this).0.hovered = None;
                cx.notify();
            }
        }))
        .child(drawing.size_full())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_cube_tells_where_a_click_looks_from() {
        let mut camera = Camera::new();
        camera.look_from([0., -1., 0.]);
        assert_eq!((camera.right, camera.up), ([1., 0., 0.], [0., 0., 1.]));
        let at = |x: f32, y: f32| point(px(x * HALF_SIDE), px(-y * HALF_SIDE));
        assert_eq!(direction_at(&camera, at(0., 0.)), Some([0., -1., 0.]));
        assert_eq!(direction_at(&camera, at(0.8, 0.)), Some([1., -1., 0.]));
        assert_eq!(direction_at(&camera, at(-0.8, 0.8)), Some([-1., -1., 1.]));
        assert_eq!(direction_at(&camera, at(1.2, 0.)), None);

        for (side, up) in [([0., 0., 1.], [0., 1., 0.]), ([0., 0., -1.], [0., -1., 0.])] {
            camera.look_from(side);
            assert_eq!((camera.back(), camera.up), (side, up));
            assert_eq!(direction_at(&camera, at(0., 0.)), Some(side));
        }
        // The near corner of the cube is in the middle.
        camera.look_from([1., -1., 1.]);
        assert_eq!(direction_at(&camera, at(0., 0.)), Some([1., -1., 1.]));
        assert!(camera.up[2] > 0.);
    }
}
