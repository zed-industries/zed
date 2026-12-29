use gpui::{Pixels, Point, Size};
use serde::Deserialize;

const SMALLEST_SCALE: f32 = 1e-3;
const LARGEST_SCALE: f32 = 1e4;
/// How much of the canvas a part takes when it is fitted.
const FITTED_PART: f32 = 0.7;
/// How far the part turns when the mouse moves by one point, in radians.
const TURN_PER_POINT: f32 = 0.008;

pub type Vector = [f32; 3];

pub fn dot(left: Vector, right: Vector) -> f32 {
    left[0] * right[0] + left[1] * right[1] + left[2] * right[2]
}

pub fn cross(left: Vector, right: Vector) -> Vector {
    [
        left[1] * right[2] - left[2] * right[1],
        left[2] * right[0] - left[0] * right[2],
        left[0] * right[1] - left[1] * right[0],
    ]
}

pub fn add(left: Vector, right: Vector) -> Vector {
    std::array::from_fn(|axis| left[axis] + right[axis])
}

pub fn subtract(left: Vector, right: Vector) -> Vector {
    std::array::from_fn(|axis| left[axis] - right[axis])
}

pub fn scaled(vector: Vector, factor: f32) -> Vector {
    vector.map(|side| side * factor)
}

pub fn normalized(vector: Vector) -> Vector {
    let length = dot(vector, vector).sqrt();
    if length > 0. {
        scaled(vector, 1. / length)
    } else {
        vector
    }
}

/// Matches `PartVertex` in `depth_canvas.metal`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vertex {
    pub position: Vector,
    pub normal: Vector,
}

/// A straight line. Matches `Segment` in `depth_canvas.metal`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Segment {
    pub start: Vector,
    pub end: Vector,
}

/// Turns, sizes and moves shapes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub columns: [Vector; 3],
    pub origin: Vector,
}

impl Placement {
    pub const NONE: Self = Self {
        columns: [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
        origin: [0.; 3],
    };

    pub fn direction(&self, vector: Vector) -> Vector {
        std::array::from_fn(|axis| {
            (0..3)
                .map(|column| self.columns[column][axis] * vector[column])
                .sum()
        })
    }

    pub fn point(&self, point: Vector) -> Vector {
        add(self.origin, self.direction(point))
    }

    pub fn within(&self, outer: &Self) -> Self {
        Self {
            columns: self.columns.map(|column| outer.direction(column)),
            origin: outer.point(self.origin),
        }
    }

    /// The way back, for a placement that turns and moves but does not size.
    pub fn inverse(&self) -> Self {
        let columns = std::array::from_fn(|row| self.columns.map(|column| column[row]));
        let turned = Self {
            columns,
            origin: [0.; 3],
        };
        Self {
            origin: scaled(turned.direction(self.origin), -1.),
            ..turned
        }
    }

    /// Between two placements that are near each other.
    pub fn toward(&self, other: &Self, share: f32) -> Self {
        let between = |from: Vector, to: Vector| add(from, scaled(subtract(to, from), share));
        let column = |index: usize| between(self.columns[index], other.columns[index]);
        let first = normalized(column(0));
        let third = normalized(cross(first, column(1)));
        Self {
            columns: [first, cross(third, first), third],
            origin: between(self.origin, other.origin),
        }
    }
}

/// Where a sketch lies in space.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct Plane {
    pub origin: Vector,
    pub x_dir: Vector,
    pub y_dir: Vector,
}

impl Plane {
    pub const GROUND: Self = Self {
        origin: [0.; 3],
        x_dir: [1., 0., 0.],
        y_dir: [0., 1., 0.],
    };

    pub fn normal(&self) -> Vector {
        cross(self.x_dir, self.y_dir)
    }

    pub fn point_at(&self, [x, y]: [f32; 2]) -> Vector {
        add(
            self.origin,
            add(scaled(self.x_dir, x), scaled(self.y_dir, y)),
        )
    }

    pub fn position_of(&self, point: Vector) -> [f32; 2] {
        let offset = subtract(point, self.origin);
        [dot(offset, self.x_dir), dot(offset, self.y_dir)]
    }

    /// Where a line crosses the plane, unless they are parallel.
    pub fn crossed_by(&self, ray: Ray) -> Option<[f32; 2]> {
        let normal = self.normal();
        let slope = dot(ray.direction, normal);
        if slope.abs() < 1e-4 {
            return None;
        }
        let distance = dot(subtract(self.origin, ray.origin), normal) / slope;
        Some(self.position_of(ray.at(distance)))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Ray {
    pub origin: Vector,
    pub direction: Vector,
}

impl Ray {
    pub fn at(&self, distance: f32) -> Vector {
        add(self.origin, scaled(self.direction, distance))
    }
}

/// A box around everything that is shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Extent {
    pub min: Vector,
    pub max: Vector,
}

impl Extent {
    pub fn around(points: impl IntoIterator<Item = Vector>) -> Option<Self> {
        points.into_iter().fold(None, |extent, point| {
            let extent = extent.unwrap_or(Self {
                min: point,
                max: point,
            });
            Some(Self {
                min: std::array::from_fn(|axis| extent.min[axis].min(point[axis])),
                max: std::array::from_fn(|axis| extent.max[axis].max(point[axis])),
            })
        })
    }

    pub fn corners(&self) -> [Vector; 8] {
        std::array::from_fn(|corner| {
            std::array::from_fn(|axis| {
                if corner >> axis & 1 == 0 {
                    self.min[axis]
                } else {
                    self.max[axis]
                }
            })
        })
    }

    pub fn size(&self) -> Vector {
        std::array::from_fn(|axis| self.max[axis] - self.min[axis])
    }

    pub fn middle(&self) -> Vector {
        scaled(add(self.min, self.max), 0.5)
    }
}

/// Looks at a part from far away, so that parallel edges stay parallel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    /// The point in the middle of the canvas.
    pub target: Vector,
    pub right: Vector,
    pub up: Vector,
    /// Points of the screen per millimetre.
    pub scale: f32,
}

impl Camera {
    /// From the front, the right and above.
    pub fn new() -> Self {
        let back = normalized([1., -1.2, 0.9]);
        let right = normalized(cross([0., 0., 1.], back));
        Self {
            target: [0.; 3],
            right,
            up: cross(back, right),
            scale: 5.,
        }
    }

    pub fn facing(plane: Plane, scale: f32) -> Self {
        Self {
            target: plane.origin,
            right: plane.x_dir,
            up: plane.y_dir,
            scale,
        }
    }

    /// Turns to look at the same point from another direction, with up on top.
    pub fn look_from(&mut self, direction: Vector) {
        let back = normalized(direction);
        let across = cross([0., 0., 1.], back);
        self.right = if dot(across, across) < 1e-6 {
            [1., 0., 0.]
        } else {
            normalized(across)
        };
        self.up = cross(back, self.right);
    }

    /// Points from the part to the person who looks at it.
    pub fn back(&self) -> Vector {
        cross(self.right, self.up)
    }

    pub fn fit(&mut self, extent: Extent, canvas: Size<Pixels>) {
        let corners = extent.corners();
        let across = |direction: Vector| {
            let sides = corners.map(|corner| dot(corner, direction));
            let least = sides.into_iter().fold(f32::INFINITY, f32::min);
            sides.into_iter().fold(f32::NEG_INFINITY, f32::max) - least
        };
        let scale_for = |side: Pixels, length: f32| side.as_f32() * FITTED_PART / length.max(1e-3);
        self.target = extent.middle();
        self.scale = scale_for(canvas.width, across(self.right))
            .min(scale_for(canvas.height, across(self.up)))
            .clamp(SMALLEST_SCALE, LARGEST_SCALE);
    }

    /// Where a point shows on the canvas.
    pub fn shown_at(&self, point: Vector, canvas: Size<Pixels>) -> Point<Pixels> {
        let offset = scaled(subtract(point, self.target), self.scale);
        gpui::point(
            canvas.width / 2. + gpui::px(dot(offset, self.right)),
            canvas.height / 2. - gpui::px(dot(offset, self.up)),
        )
    }

    /// The line of all points that a point of the canvas shows.
    pub fn ray(&self, point: Point<Pixels>, canvas: Size<Pixels>) -> Ray {
        let x = (point.x - canvas.width / 2.).as_f32() / self.scale;
        let y = (canvas.height / 2. - point.y).as_f32() / self.scale;
        Ray {
            origin: add(self.target, add(scaled(self.right, x), scaled(self.up, y))),
            direction: scaled(self.back(), -1.),
        }
    }

    pub fn pan(&mut self, delta: Point<Pixels>) {
        let x = -delta.x.as_f32() / self.scale;
        let y = delta.y.as_f32() / self.scale;
        self.target = add(self.target, add(scaled(self.right, x), scaled(self.up, y)));
    }

    pub fn zoom(&mut self, factor: f32, around: Point<Pixels>, canvas: Size<Pixels>) {
        let before = self.ray(around, canvas).origin;
        self.scale = (self.scale * factor).clamp(SMALLEST_SCALE, LARGEST_SCALE);
        let after = self.ray(around, canvas).origin;
        self.target = add(self.target, subtract(before, after));
    }

    /// Turns the part with the hand, around the vertical and the horizontal
    /// axis of the canvas. The part never tips over.
    pub fn orbit(&mut self, delta: Point<Pixels>) {
        let around = -delta.x.as_f32() * TURN_PER_POINT;
        self.right = turned(self.right, [0., 0., 1.], around);
        self.up = turned(self.up, [0., 0., 1.], around);
        let tilted = turned(self.up, self.right, -delta.y.as_f32() * TURN_PER_POINT);
        if tilted[2] >= 0. || tilted[2] > self.up[2] {
            self.up = tilted;
        }
        self.right = normalized(self.right);
        self.up = normalized(subtract(
            self.up,
            scaled(self.right, dot(self.up, self.right)),
        ));
    }
}

fn turned(vector: Vector, axis: Vector, angle: f32) -> Vector {
    let (sine, cosine) = angle.sin_cos();
    add(
        add(scaled(vector, cosine), scaled(cross(axis, vector), sine)),
        scaled(axis, dot(axis, vector) * (1. - cosine)),
    )
}

#[cfg(test)]
mod tests {
    use gpui::{point, px, size};

    use super::*;

    fn canvas() -> Size<Pixels> {
        size(px(800.), px(400.))
    }

    fn assert_close(left: Vector, right: Vector) {
        let offset = subtract(left, right);
        assert!(dot(offset, offset) < 1e-4, "{left:?} is not {right:?}");
    }

    #[test]
    fn test_a_sketch_is_seen_straight_on() {
        let camera = Camera::facing(Plane::GROUND, 4.);
        assert_close(camera.back(), [0., 0., 1.]);
        let ray = camera.ray(point(px(440.), px(180.)), canvas());
        assert_eq!(Plane::GROUND.crossed_by(ray), Some([10., 5.]));
        let front = Plane {
            origin: [0., 3., 0.],
            x_dir: [1., 0., 0.],
            y_dir: [0., 0., -1.],
        };
        assert_eq!(front.crossed_by(ray), None);
        let ray = Camera::facing(front, 4.).ray(point(px(440.), px(180.)), canvas());
        assert_eq!(front.crossed_by(ray), Some([10., 5.]));
        assert_close(front.point_at([10., 5.]), [10., 3., -5.]);
    }

    #[test]
    fn test_zoom_and_pan_keep_the_point_under_the_hand() {
        let mut camera = Camera::new();
        let cursor = point(px(130.), px(350.));
        let before = camera.ray(cursor, canvas()).origin;
        let shown = camera.shown_at(before, canvas()) - cursor;
        assert!(shown.x.as_f32().hypot(shown.y.as_f32()) < 1e-2);
        camera.zoom(3., cursor, canvas());
        assert_close(camera.ray(cursor, canvas()).origin, before);
        camera.pan(point(px(40.), px(-5.)));
        let moved = cursor + point(px(40.), px(-5.));
        assert_close(camera.ray(moved, canvas()).origin, before);
    }

    #[test]
    fn test_orbiting_stays_upright_and_square() {
        let mut camera = Camera::new();
        for step in 0..500 {
            camera.orbit(point(px(7.), px(if step < 250 { 9. } else { -11. })));
            assert!(camera.right[2].abs() < 1e-3);
            assert!(camera.up[2] > -0.1);
            assert!(dot(camera.right, camera.up).abs() < 1e-3);
        }
    }

    #[test]
    fn test_fitting_shows_all_corners() {
        let extent = Extent::around([[0., 0., 0.], [60., 40., 20.]]).unwrap();
        let mut camera = Camera::new();
        camera.fit(extent, canvas());
        for corner in extent.corners() {
            let offset = subtract(corner, camera.target);
            assert!(dot(offset, camera.right).abs() * camera.scale <= 400.);
            assert!(dot(offset, camera.up).abs() * camera.scale <= 200.);
        }
    }
}
