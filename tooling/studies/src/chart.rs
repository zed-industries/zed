//! Charts, which Zee draws in its own style.

use serde::Serialize;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Axis {
    pub name: String,
    pub unit: String,
    pub lowest: f64,
    pub highest: f64,
    pub is_logarithmic: bool,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Main,
    Second,
    Third,
    Fourth,
    /// Something to compare with, such as the wanted value.
    Muted,
    Limit,
}

#[derive(Clone, Debug, Serialize)]
pub struct Line {
    pub name: String,
    pub tone: Tone,
    pub points: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Mark {
    pub name: String,
    pub at: [f64; 2],
    pub shape: Shape,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    #[default]
    Dot,
    Cross,
    Circle,
    Square,
}

/// Something in a chart that a person can drag.
#[derive(Clone, Debug, Serialize)]
pub struct Handle {
    pub id: String,
    pub shape: Shape,
    pub at: [f64; 2],
}

impl Handle {
    pub fn new(id: impl Into<String>, shape: Shape, at: [f64; 2]) -> Self {
        Self {
            id: id.into(),
            shape,
            at,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Chart {
    pub id: &'static str,
    pub title: String,
    pub across: Axis,
    pub up: Axis,
    pub lines: Vec<Line>,
    pub marks: Vec<Mark>,
    pub handles: Vec<Handle>,
    /// Whether both axes are places, so that a point has no single value.
    pub is_map: bool,
    /// Whether both axes have the same scale, so that circles are round.
    pub is_even: bool,
}

/// More points than this cannot be told apart on a screen.
const MOST_POINTS: usize = 400;

impl Line {
    /// A line that can turn back, whose points keep their order.
    pub fn curve(name: &str, tone: Tone, mut points: Vec<[f64; 2]>) -> Self {
        points.retain(|point| point.iter().all(|value| value.is_finite()));
        Self {
            name: name.into(),
            tone,
            points,
        }
    }

    /// Keeps the extremes, so that a short peak is not lost.
    pub fn new(name: &str, tone: Tone, points: Vec<[f64; 2]>) -> Self {
        let share = points.len().div_ceil(MOST_POINTS / 2).max(1);
        let points = if points.len() <= MOST_POINTS {
            points
        } else {
            let chosen = points.chunks(share).flat_map(|chunk| {
                let by_height = |a: &&[f64; 2], b: &&[f64; 2]| a[1].total_cmp(&b[1]);
                let lowest = chunk.iter().min_by(by_height).copied();
                let highest = chunk.iter().max_by(by_height).copied();
                let mut pair = [lowest, highest];
                pair.sort_by(|a, b| {
                    let place = |point: &Option<[f64; 2]>| point.map_or(0., |point| point[0]);
                    place(a).total_cmp(&place(b))
                });
                pair
            });
            let mut chosen: Vec<_> = chosen.flatten().collect();
            chosen.dedup();
            chosen.extend(points.last());
            chosen
        };
        Self {
            name: name.into(),
            tone,
            points,
        }
    }
}

impl Chart {
    pub fn new(
        id: &'static str,
        title: &str,
        across: (&str, &str),
        up: (&str, &str),
        lines: Vec<Line>,
    ) -> Self {
        let axis = |(name, unit): (&str, &str), place: usize| {
            let values = lines.iter().flat_map(|line| line.points.iter());
            let values = values
                .map(|point| point[place])
                .filter(|value| value.is_finite());
            let (lowest, highest) = values
                .fold((f64::INFINITY, -f64::INFINITY), |(a, b), value| {
                    (a.min(value), b.max(value))
                });
            let (lowest, highest) = if lowest > highest {
                (0., 1.)
            } else if highest - lowest < 1e-9 * highest.abs().max(1e-9) {
                let room = lowest.abs().max(1.) * 0.5;
                (lowest - room, highest + room)
            } else if place == 1 {
                let room = (highest - lowest) * 0.06;
                (lowest - room, highest + room)
            } else {
                (lowest, highest)
            };
            Axis {
                name: name.into(),
                unit: unit.into(),
                lowest,
                highest,
                is_logarithmic: false,
            }
        };
        let (across, up) = (axis(across, 0), axis(up, 1));
        Self {
            id,
            title: title.into(),
            across,
            up,
            lines,
            marks: Vec::new(),
            handles: Vec::new(),
            is_map: false,
            is_even: false,
        }
    }

    pub fn logarithmic(mut self) -> Self {
        self.across.is_logarithmic = true;
        self
    }

    /// Shows only this part of the values.
    pub fn between(mut self, lowest: f64, highest: f64) -> Self {
        self.up.lowest = self.up.lowest.max(lowest);
        self.up.highest = self.up.highest.min(highest);
        if self.up.lowest >= self.up.highest {
            (self.up.lowest, self.up.highest) = (lowest, highest);
        }
        self
    }

    pub fn upside_down(mut self) -> Self {
        std::mem::swap(&mut self.up.lowest, &mut self.up.highest);
        self
    }

    pub fn mark(self, name: impl Into<String>, at: [f64; 2]) -> Self {
        self.shape(name, Shape::Dot, at)
    }

    pub fn shape(mut self, name: impl Into<String>, shape: Shape, at: [f64; 2]) -> Self {
        self.marks.push(Mark {
            name: name.into(),
            at,
            shape,
        });
        self
    }

    pub fn handle(mut self, handle: Handle) -> Self {
        self.handles.push(handle);
        self
    }
}
