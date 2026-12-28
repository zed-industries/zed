use gpui::{Pixels, Point, Size, point};

use crate::drawing::Extent;

/// How much of the canvas a drawing fills when it is fitted.
const FITTED_SHARE: f32 = 0.95;
const SMALLEST_SCALE: f32 = 0.05;
const LARGEST_SCALE: f32 = 20_000.;

/// The part of a drawing that a canvas shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    /// The point in the middle of the canvas, in millimetres.
    center: [f32; 2],
    /// Pixels per millimetre.
    scale: f32,
}

impl Viewport {
    pub fn fitting(extent: Extent, canvas: Size<Pixels>) -> Self {
        let [width, height] = extent.size();
        let scale = (canvas.width.as_f32() / width).min(canvas.height.as_f32() / height);
        Self {
            center: [
                (extent.min[0] + extent.max[0]) / 2.,
                (extent.min[1] + extent.max[1]) / 2.,
            ],
            scale: if scale.is_finite() {
                (scale * FITTED_SHARE).clamp(SMALLEST_SCALE, LARGEST_SCALE)
            } else {
                1.
            },
        }
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// The point of the drawing at the top left of the canvas.
    pub fn origin(&self, canvas: Size<Pixels>) -> [f32; 2] {
        self.position_at(Point::default(), canvas)
    }

    /// The point of the drawing at a position from the top left of the canvas.
    pub fn position_at(&self, position: Point<Pixels>, canvas: Size<Pixels>) -> [f32; 2] {
        let from_center = position - point(canvas.width / 2., canvas.height / 2.);
        [
            self.center[0] + from_center.x.as_f32() / self.scale,
            self.center[1] + from_center.y.as_f32() / self.scale,
        ]
    }

    /// Moves to a point, and closer to it if the scale is less than this.
    pub fn show(&mut self, point: [f32; 2], least_scale: f32) {
        self.center = point;
        self.scale = self.scale.max(least_scale);
    }

    pub fn pan(&mut self, by: Point<Pixels>) {
        self.center[0] -= by.x.as_f32() / self.scale;
        self.center[1] -= by.y.as_f32() / self.scale;
    }

    /// Zooms while keeping the point under a position in place.
    pub fn zoom(&mut self, factor: f32, around: Point<Pixels>, canvas: Size<Pixels>) {
        let before = self.position_at(around, canvas);
        self.scale = (self.scale * factor).clamp(SMALLEST_SCALE, LARGEST_SCALE);
        let after = self.position_at(around, canvas);
        self.center[0] += before[0] - after[0];
        self.center[1] += before[1] - after[1];
    }
}

pub fn middle(canvas: Size<Pixels>) -> Point<Pixels> {
    point(canvas.width / 2., canvas.height / 2.)
}

#[cfg(test)]
mod tests {
    use gpui::{px, size};

    use super::*;

    fn canvas() -> Size<Pixels> {
        size(px(800.), px(400.))
    }

    fn viewport() -> Viewport {
        Viewport::fitting(
            Extent {
                min: [100., 50.],
                max: [120., 90.],
            },
            canvas(),
        )
    }

    fn assert_close(left: [f32; 2], right: [f32; 2]) {
        assert!(
            (left[0] - right[0]).abs() < 1e-3 && (left[1] - right[1]).abs() < 1e-3,
            "{left:?} is not {right:?}"
        );
    }

    #[test]
    fn test_fits_the_longer_side() {
        let viewport = viewport();
        assert_eq!(viewport.scale(), 9.5);
        assert_close(
            viewport.position_at(middle(canvas()), canvas()),
            [110., 70.],
        );
        let empty = Extent {
            min: [0.; 2],
            max: [0.; 2],
        };
        assert_eq!(Viewport::fitting(empty, canvas()).scale(), 1.);
    }

    #[test]
    fn test_zoom_keeps_the_point_under_the_cursor() {
        let mut viewport = viewport();
        let cursor = point(px(130.), px(350.));
        let before = viewport.position_at(cursor, canvas());
        viewport.zoom(3., cursor, canvas());
        assert_close(viewport.position_at(cursor, canvas()), before);
        viewport.zoom(1e9, cursor, canvas());
        assert_eq!(viewport.scale(), LARGEST_SCALE);
    }

    #[test]
    fn test_pan_moves_the_drawing_with_the_hand() {
        let mut viewport = viewport();
        let held = viewport.position_at(point(px(10.), px(10.)), canvas());
        viewport.pan(point(px(40.), px(-5.)));
        assert_close(viewport.position_at(point(px(50.), px(5.)), canvas()), held);
    }
}
