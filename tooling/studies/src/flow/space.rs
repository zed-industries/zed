//! A wind tunnel in three dimensions, with flat layers to look at and a probe.
//!
//! The flow comes in along the first axis, the second one is the span, and the
//! third one points up. Lengths are in cells if nothing else is said. As in the
//! small tunnel, the numbers of a study never come from here.

#[cfg(target_os = "macos")]
mod card;
mod probe;
#[cfg(all(test, target_os = "macos"))]
mod tests;

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Result,
    fields::{Field, Kind, rounded, with_unit},
};
use probe::Probe;

/// The section of the panel with the layers and the probe.
pub const SPACE: usize = 5;

pub const VIEWS: [&str; 4] = ["Speed", "Pressure", "Swirl", "Turbulence"];
/// The view that needs a mean, which only the 3D tunnel has.
const TURBULENCE: usize = 3;

/// In cells for each step. Faster flow would be squeezed.
const SPEED: f64 = 0.08;
/// The probe looks once in so many steps.
const SAMPLE_STEPS: usize = 8;
const LEAST_VISCOSITY: f64 = 0.0007;
const QUICK_CELLS: f64 = 600_000.;
const FINE_CELLS: f64 = 1_800_000.;
const LEAST_SIDE: f64 = 24.;
const LONGEST_SIDE: f64 = 400.;
/// The turbulence that has the last color.
const MOST_TURBULENCE: f32 = 0.2;
/// In cells, how far apart the smoke follows itself.
const SMOKE_GAP: f64 = 5.;

/// What a person sees of the flow, and where they look.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Look {
    /// The section alone, or one of the 3D tunnels.
    pub tunnel: usize,
    /// The 3D tunnel to go back to.
    pub space: usize,
    pub is_fine: bool,
    /// Which way the layer lies: across the flow, upright along it, or flat.
    pub layer: usize,
    /// Along its own direction, in percent of the tunnel.
    pub place: f64,
    /// In degrees.
    pub tilt: f64,
    /// Which way the second layer lies: one of the two that `OTHERS` has for the
    /// first one, or zero if there is none.
    pub crossing: usize,
    pub crossing_place: f64,
    /// In percent of the tunnel.
    pub probe: [f64; 3],
}

impl Default for Look {
    fn default() -> Self {
        Self {
            tunnel: 0,
            space: 1,
            is_fine: false,
            layer: 0,
            place: 60.,
            tilt: 0.,
            crossing: 1,
            crossing_place: 50.,
            probe: [60., 50., 50.],
        }
    }
}

const PERCENT: [f64; 2] = [0., 100.];

const WAYS: [&str; 3] = ["Across the Flow", "Upright Along the Flow", "Flat"];
/// The ways of the second layer for each way of the first one, so that the two
/// always stand on each other.
const OTHERS: [[usize; 2]; 3] = [[1, 2], [0, 2], [1, 0]];

impl Look {
    pub fn is_space(&self) -> bool {
        self.tunnel > 0
    }

    pub fn views(&self) -> &'static [&'static str] {
        if self.is_space() {
            &VIEWS
        } else {
            &VIEWS[..TURBULENCE]
        }
    }

    /// The choice of the tunnel, for the values of the test, and what a person
    /// can change in a 3D tunnel.
    pub fn fields<'a>(
        &'a mut self,
        section: usize,
        names: &[&'static str],
        view: &'a mut usize,
    ) -> Vec<Field<'a>> {
        let is_space = self.is_space();
        let views = self.views().to_vec();
        let shown = *view;
        let view = std::rc::Rc::new(std::cell::RefCell::new(view));
        let of_tunnel = view.clone();
        let Self {
            tunnel,
            space,
            is_fine,
            layer,
            place,
            tilt,
            crossing,
            crossing_place,
            probe: [along, across, up],
        } = self;
        let mut fields = vec![
            Field {
                section,
                row: 10,
                name: "Tunnel",
                kind: Kind::Choice {
                    names: names.to_vec(),
                    chosen: *tunnel,
                    choose: Box::new(move |index| {
                        *tunnel = index;
                        if index > 0 {
                            *space = index;
                        }
                        let mut view = of_tunnel.borrow_mut();
                        if index == 0 && **view == TURBULENCE {
                            **view = 0;
                        }
                    }),
                },
            },
            Field {
                section,
                row: 11,
                name: "Show",
                kind: Kind::Choice {
                    names: views,
                    chosen: shown,
                    choose: Box::new(move |index| **view.borrow_mut() = index),
                },
            },
        ];
        if !is_space {
            return fields;
        }
        let field = |row, name, kind| Field {
            section: SPACE,
            row,
            name,
            kind,
        };
        let number = |value, unit, allowed| Kind::Number {
            value,
            unit,
            allowed,
        };
        let detail = Kind::Choice {
            names: vec!["Quick", "Fine"],
            chosen: usize::from(*is_fine),
            choose: Box::new(|index| *is_fine = index == 1),
        };
        let [one, other] = OTHERS[(*layer).min(2)].map(|way| WAYS[way]);
        let has_crossing = *crossing > 0;
        let other_way = Kind::Choice {
            names: vec!["None", one, other],
            chosen: *crossing,
            choose: Box::new(|index| *crossing = index),
        };
        let way = Kind::Choice {
            names: WAYS.to_vec(),
            chosen: *layer,
            choose: Box::new(|index| *layer = index),
        };
        fields.extend([
            field(0, "Detail", detail),
            field(1, "Layer", way),
            field(2, "Layer Position", number(place, "%", PERCENT)),
            field(3, "Layer Tilt", number(tilt, "°", [-90., 90.])),
            // Sliders in older files know the rows of the probe.
            field(7, "Second Layer", other_way),
        ]);
        if has_crossing {
            let place = number(crossing_place, "%", PERCENT);
            fields.push(field(8, "Second Layer Position", place));
        }
        fields.extend([
            field(4, "Probe Along", number(along, "%", PERCENT)),
            field(5, "Probe Across", number(across, "%", PERCENT)),
            field(6, "Probe Up", number(up, "%", PERCENT)),
        ]);
        fields
    }

    pub fn check(&self, tunnels: usize, view: usize) -> Result<()> {
        let is_known = self.tunnel < tunnels && (1..tunnels).contains(&self.space);
        if !is_known || view >= self.views().len() || self.layer > 2 || self.crossing > 2 {
            return Err("There is no such view of the flow.".into());
        }
        Ok(())
    }

    /// Moves a layer or the probe with the hand, or goes between the section and
    /// the 3D tunnel.
    pub fn act(&mut self, view: &mut usize, method: &str, params: Value) -> Result<()> {
        #[derive(Deserialize)]
        struct Moved {
            layer: usize,
            place: f64,
        }
        #[derive(Deserialize)]
        struct Switched {
            is_on: bool,
        }
        #[derive(Deserialize)]
        struct Placed {
            at: [f64; 3],
        }
        let rounded = |share: f64| (share * 1e3).clamp(0., 1e3).round() / 10.;
        match method {
            "move_layer" => {
                let Moved { layer, place } = crate::read(params)?;
                match layer {
                    0 => self.place = rounded(place),
                    1 if self.crossing > 0 => self.crossing_place = rounded(place),
                    _ => return Err("There is no such layer.".into()),
                }
            }
            "show_space" => {
                let Switched { is_on } = crate::read(params)?;
                self.tunnel = if is_on { self.space } else { 0 };
                if *view >= self.views().len() {
                    *view = 0;
                }
            }
            _ => self.probe = crate::read::<Placed>(params)?.at.map(rounded),
        }
        Ok(())
    }

    fn layers(&self, setup: &Setup) -> Vec<Layer> {
        let first = Layer::new(
            self.layer,
            sides_of(self.layer, self.tilt),
            self.place,
            setup,
        );
        let mut layers = vec![first];
        let others = OTHERS[self.layer.min(2)];
        if let Some(way) = self.crossing.checked_sub(1).and_then(|it| others.get(it)) {
            let sides = sides_across(self.layer, *way, self.tilt);
            layers.push(Layer::new(*way, sides, self.crossing_place, setup));
        }
        layers
    }

    fn cells(&self) -> f64 {
        if self.is_fine {
            FINE_CELLS
        } else {
            QUICK_CELLS
        }
    }
}

type Point = [f32; 3];

/// Rows of points with a skin between them.
pub type Surface = Vec<Vec<Point>>;

/// What stands in the tunnel, and how the fluid comes in.
#[derive(Clone, PartialEq)]
pub struct Setup {
    pub size: [usize; 3],
    /// The side of a cell, in metres.
    pub cell: f64,
    /// Where the design begins.
    pub origin: [f64; 3],
    /// Of the free flow, in m/s.
    pub speed: f64,
    /// In m/s, for one cell in each step.
    pub scale: f64,
    pub density: f64,
    /// Kinematic, in m²/s.
    pub viscosity: f64,
    /// As a share of the free flow.
    pub turbulence: f64,
    /// A length of the part that swirls are compared with.
    pub length: f64,
    pub part: Part,
    /// How many of the two walls along the span are mirrors.
    pub mirrors: i32,
    /// Whether the fluid can come in from the sides.
    pub is_open: bool,
    /// How much of each cell is solid, up to 255.
    pub solid: Vec<u8>,
    pub push: Option<Push>,
    pub surfaces: Vec<Surface>,
    /// Where smoke comes in.
    pub rake: Vec<[f64; 2]>,
    pub note: String,
}

/// What a person calls the part, and from where they measure.
#[derive(Clone, PartialEq)]
pub struct Part {
    pub name: &'static str,
    pub centre: [f64; 3],
    /// The length that places in the flow are given in, such as a chord.
    pub measure: &'static str,
    pub length: f64,
    /// What lies at the two ends of the span.
    pub ends: [&'static str; 2],
}

/// Forces on the fluid that are known already.
#[derive(Clone, PartialEq)]
pub struct Push {
    pub by: PushedBy,
    /// How far they go along the wing or the blade.
    pub reach: f32,
    /// How wide each is spread.
    pub spread: f32,
    /// Along one blade: the force backwards and the one around. Along a wing:
    /// the force backwards and the one up.
    pub stations: Vec<[f32; 2]>,
}

#[derive(Clone, PartialEq)]
pub enum PushedBy {
    Blades {
        count: usize,
        /// One if it turns clockwise seen from behind, else minus one.
        hand: f32,
        /// In each step.
        turning: f64,
    },
    Wing {
        /// How far the wing goes back along the span.
        slope: f64,
    },
}

/// How much of a cell counts as solid, and throws all of the fluid back. The
/// shader has the same limit.
const SOLID: u8 = 114;

/// The grid of a tunnel whose sides are given in metres.
pub struct Grid {
    pub size: [usize; 3],
    pub cell: f64,
}

impl Grid {
    pub fn new(sides: [f64; 3], look: &Look) -> Self {
        let cell = (sides.iter().product::<f64>() / look.cells()).cbrt();
        let size = sides.map(|side| (side / cell).round().clamp(LEAST_SIDE, LONGEST_SIDE));
        Self {
            size: size.map(|side| side as usize),
            cell,
        }
    }

    /// Fills cells for which `is_inside` holds, with parts of a cell where the
    /// skin cuts through it.
    pub fn fill(&self, is_inside: impl Fn([f64; 3]) -> bool) -> Vec<u8> {
        const PARTS: usize = 4;
        let [width, depth, height] = self.size;
        let mut solid = vec![0; width * depth * height];
        let part = |index: usize| (index as f64 + 0.5) / PARTS as f64 - 0.5;
        for (index, cell) in solid.iter_mut().enumerate() {
            let [x, y, z] = [index % width, index / width % depth, index / width / depth]
                .map(|side| side as f64);
            let inside = (0..PARTS * PARTS)
                .filter(|index| is_inside([x + part(index % PARTS), y, z + part(index / PARTS)]));
            *cell = (inside.count() * 255 / (PARTS * PARTS)) as u8;
        }
        solid
    }
}

impl Grid {
    /// The share of a force around a line along the span that acts on fluid. The
    /// rest would be lost inside of the part.
    pub fn free_share(&self, solid: &[u8], at: [f64; 3], spread: f64) -> f64 {
        let [width, depth, height] = self.size;
        let row = (at[1].round().max(0.) as usize).min(depth - 1);
        let (mut all, mut free) = (0., 0.);
        for up in 0..height {
            for along in 0..width {
                let far = (along as f64 - at[0]).powi(2) + (up as f64 - at[2]).powi(2);
                let push = (-far / (spread * spread)).exp();
                all += push;
                if solid[along + width * (row + depth * up)] <= SOLID {
                    free += push;
                }
            }
        }
        free / all
    }
}

impl Setup {
    pub const STATIONS: usize = 64;

    fn free_speed(&self) -> f32 {
        (self.speed / self.scale) as f32
    }

    /// The speed that colors are compared with, in cells for each step.
    fn reference(&self) -> f32 {
        SPEED as f32
    }

    pub fn scale_for(speed: f64) -> f64 {
        speed / SPEED
    }

    /// How many steps the stress in a cell lasts. A real fluid mostly has less
    /// viscosity than the lattice can show.
    fn stress_time(&self) -> f32 {
        let viscosity = self.viscosity / (self.scale * self.cell);
        (3. * viscosity.clamp(LEAST_VISCOSITY, 0.2) + 0.5) as f32
    }

    /// In seconds, for one step.
    fn step(&self) -> f64 {
        self.cell / self.scale
    }

    /// How many steps the fluid takes from one end to the other.
    fn crossing(&self) -> usize {
        (self.size[0] as f64 / SPEED) as usize
    }

    /// How far a layer can go from the part at once: a name, and the way in cells.
    fn offsets(&self) -> Vec<(String, f64)> {
        let Part {
            measure, length, ..
        } = self.part;
        let shares = [("¼", 0.25), ("½", 0.5), ("1", 1.), ("2", 2.)];
        let named = shares.into_iter().map(|(name, share)| {
            let way = share * length;
            let metres = with_unit(way * self.cell * 1e3, "mm");
            (format!("{name} {measure} ({metres})"), way)
        });
        named.collect()
    }

    fn middle(&self) -> [f64; 3] {
        self.size.map(|side| (side - 1) as f64 / 2.)
    }

    /// A place that is given in percent of the tunnel. It stays where the four
    /// cells around it exist.
    fn at(&self, shares: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|axis| {
            let last = (self.size[axis] - 1) as f64;
            (shares[axis] / 100. * last).clamp(0., last - 1e-3)
        })
    }
}

type Sides = ([f64; 3], [f64; 3]);

const ALONG: [f64; 3] = [1., 0., 0.];
const SPAN: [f64; 3] = [0., 1., 0.];
const DOWN: [f64; 3] = [0., 0., -1.];

fn turned(one: [f64; 3], other: [f64; 3], angle: f64) -> [f64; 3] {
    let (sine, cosine) = angle.to_radians().sin_cos();
    std::array::from_fn(|side| one[side] * cosine + other[side] * sine)
}

/// The directions within a layer. Tilting turns it around the span, or an
/// upright one around the vertical.
fn sides_of(way: usize, tilt: f64) -> Sides {
    match way {
        0 => (SPAN, turned(DOWN, ALONG, tilt)),
        1 => (turned(ALONG, SPAN, tilt), DOWN),
        _ => (SPAN, turned(ALONG, DOWN, tilt)),
    }
}

/// The directions within a layer that stands on another one, which is tilted.
fn sides_across(first: usize, way: usize, tilt: f64) -> Sides {
    match (first, way) {
        (1, 0) => (turned(SPAN, ALONG, -tilt), DOWN),
        (0, 2) | (2, 0) => sides_of(way, -tilt),
        _ => sides_of(way, 0.),
    }
}

/// A flat piece of the tunnel.
struct Layer {
    /// The direction in which it moves.
    axis: usize,
    /// The first corner, and one step to the side and one down.
    corner: [f64; 3],
    across: [f64; 3],
    down: [f64; 3],
    width: usize,
    height: usize,
    normal: [f64; 3],
}

impl Layer {
    fn new(axis: usize, (across, down): Sides, place: f64, setup: &Setup) -> Self {
        let axis = axis.min(2);
        let mut middle = setup.middle();
        middle[axis] = (setup.size[axis] - 1) as f64 * place / 100.;
        let reach = |way: [f64; 3]| {
            let sides = (0..3).map(|side| {
                let half = (setup.size[side] - 1) as f64 / 2.;
                way[side].abs() * (half + (middle[side] - setup.middle()[side]).abs())
            });
            sides.sum::<f64>().ceil()
        };
        let (wide, high) = (reach(across), reach(down));
        Self {
            axis,
            corner: std::array::from_fn(|side| {
                middle[side] - across[side] * wide - down[side] * high
            }),
            across,
            down,
            width: 2 * wide as usize + 1,
            height: 2 * high as usize + 1,
            normal: [
                across[1] * down[2] - across[2] * down[1],
                across[2] * down[0] - across[0] * down[2],
                across[0] * down[1] - across[1] * down[0],
            ],
        }
    }

    fn at(&self, column: usize, row: usize) -> [f64; 3] {
        std::array::from_fn(|side| {
            self.corner[side] + self.across[side] * column as f64 + self.down[side] * row as f64
        })
    }
}

/// The value at a place between cells, or nothing outside of the tunnel.
fn between(cells: &[[f32; 4]], size: [usize; 3], at: [f64; 3]) -> Option<[f32; 4]> {
    let is_inside = (0..3).all(|side| at[side] >= 0. && at[side] <= (size[side] - 1) as f64);
    if !is_inside {
        return None;
    }
    let corner: [usize; 3] = std::array::from_fn(|side| (at[side] as usize).min(size[side] - 2));
    let part: [f32; 3] = std::array::from_fn(|side| (at[side] - corner[side] as f64) as f32);
    let mut sum = [0.; 4];
    for index in 0..8 {
        let step = [index & 1, index >> 1 & 1, index >> 2];
        let share: f32 = (0..3)
            .map(|side| {
                if step[side] == 1 {
                    part[side]
                } else {
                    1. - part[side]
                }
            })
            .product();
        let [x, y, z]: [usize; 3] = std::array::from_fn(|side| corner[side] + step[side]);
        let cell = cells.get(x + size[0] * (y + size[1] * z))?;
        for (sum, value) in sum.iter_mut().zip(cell) {
            *sum += value * share;
        }
    }
    Some(sum)
}

/// The tunnel, which goes on as long as a person watches.
#[cfg(target_os = "macos")]
pub struct Space {
    setup: Setup,
    card: card::Card,
    look: Look,
    view: usize,
    probe: Probe,
    smoke: Vec<[f64; 3]>,
    /// Since the last change, and since the last smoke.
    steps: usize,
    smoke_steps: usize,
    /// Counts the setups, so that Zee gets each shape once.
    shape: u64,
    layers: Vec<Value>,
}

#[cfg(target_os = "macos")]
impl Space {
    pub fn new(setup: Setup, look: &Look, view: usize) -> Result<Self> {
        let mut space = Self {
            card: card::Card::new(&setup)?,
            probe: Probe::new(&setup),
            setup,
            look: look.clone(),
            view,
            smoke: Vec::new(),
            steps: 0,
            smoke_steps: 0,
            shape: 1,
            layers: Vec::new(),
        };
        space.layers = space.show_layers();
        Ok(space)
    }

    /// Goes on with another part or another look. Only another size starts from
    /// the beginning.
    pub fn place(self, setup: Setup, look: &Look, view: usize) -> Result<Self> {
        if setup.size != self.setup.size {
            let shape = self.shape + 1;
            drop(self);
            let space = Self::new(setup, look, view)?;
            return Ok(Self { shape, ..space });
        }
        let mut space = self;
        space.see()?;
        space.card.place(&setup)?;
        space.probe = Probe::new(&setup);
        space.setup = setup;
        space.steps = 0;
        space.shape += 1;
        space.look_at(look, view)
    }

    /// Looks at the same flow in another way.
    fn look_at(self, look: &Look, view: usize) -> Result<Self> {
        let mut space = self;
        space.see()?;
        if look.probe != space.look.probe {
            space.probe = Probe::new(&space.setup);
        }
        space.look = look.clone();
        space.view = view;
        space.layers = space.show_layers();
        Ok(space)
    }

    /// Takes in what the graphics card has done.
    fn see(&mut self) -> Result<()> {
        let samples = self.card.samples()?;
        let steps = samples.len() * SAMPLE_STEPS;
        self.steps += steps;
        self.move_smoke(steps);
        if self.is_settled() {
            self.probe.add(&samples);
        }
        Ok(())
    }

    fn is_settled(&self) -> bool {
        self.steps > self.setup.crossing()
    }

    pub fn run(&mut self) -> Result<()> {
        if self.card.is_busy() {
            return Ok(());
        }
        self.see()?;
        self.layers = self.show_layers();
        let crossing = self.setup.crossing();
        let before = self.card.steps - self.steps;
        // The mean forgets the start, and later everything that is long ago.
        let share = |step: usize| {
            let steps = step - before;
            let steps = if steps > crossing {
                steps - crossing
            } else {
                steps
            };
            let looks = (steps / SAMPLE_STEPS).clamp(1, 2 * crossing / SAMPLE_STEPS);
            1. / looks as f32
        };
        let probe = self.setup.at(self.look.probe).map(|side| side as f32);
        self.card.go_on(probe, share)
    }

    #[cfg(test)]
    pub fn run_steps(&mut self, steps: usize) -> Result<()> {
        let end = self.card.steps + steps;
        while self.card.steps < end {
            self.see()?;
            self.run()?;
        }
        self.see()
    }

    fn move_smoke(&mut self, steps: usize) {
        let size = self.setup.size;
        let gap = (SMOKE_GAP / SPEED) as usize;
        let now = self.card.now();
        let speed = |at: [f64; 3]| {
            let [x, y, z, _] = between(now, size, at)?;
            Some([x, y, z].map(f64::from))
        };
        self.smoke.retain_mut(|place| {
            let moved = |from: [f64; 3], speed: [f64; 3], steps: f64| -> [f64; 3] {
                std::array::from_fn(|side| from[side] + speed[side] * steps)
            };
            let Some(here) = speed(*place) else {
                return false;
            };
            let steps = steps as f64;
            let Some(there) = speed(moved(*place, here, steps / 2.)) else {
                return false;
            };
            *place = moved(*place, there, steps);
            // Smoke that has stopped sticks to the part.
            here.iter().map(|side| side * side).sum::<f64>() > 1e-9
                && place[0] < (size[0] - 2) as f64
        });
        self.smoke_steps += steps;
        while self.smoke_steps >= gap {
            self.smoke_steps -= gap;
            let rake = self.setup.rake.iter();
            self.smoke.extend(rake.map(|[y, z]| [1., *y, *z]));
        }
    }

    /// The parts of the speed that change, against the free flow.
    fn turbulence([x, y, z, square]: [f32; 4]) -> f32 {
        ((square - x * x - y * y - z * z).max(0.) / 3.).sqrt()
    }

    /// What the layer shows at a place, between zero and one.
    fn shown(&self, layer: &Layer, at: [f64; 3]) -> Option<f32> {
        let (now, size) = (self.card.now(), self.setup.size);
        let reference = self.setup.reference();
        let value = match self.view {
            0 => {
                let [x, y, z, _] = between(now, size, at)?;
                (x * x + y * y + z * z).sqrt() / reference / 2.
            }
            1 => {
                let [.., density] = between(now, size, at)?;
                let pressure = (density - 1.) / 3. / (0.5 * reference * reference);
                (pressure + 2.) / 3.
            }
            2 => {
                // How much the flow turns within the layer.
                let beside = |way: [f64; 3], toward: [f64; 3]| {
                    let ends = [-1., 1.].map(|far| {
                        let place = std::array::from_fn(|side| at[side] + way[side] * far);
                        between(now, size, place).or_else(|| between(now, size, at))
                    });
                    let [Some(one), Some(other)] = ends else {
                        return None;
                    };
                    let change =
                        (0..3).map(|side| f64::from(other[side] - one[side]) * toward[side] / 2.);
                    Some(change.sum::<f64>())
                };
                between(now, size, at)?;
                let turn = beside(layer.across, layer.down)? - beside(layer.down, layer.across)?;
                let turn = -turn as f32 * self.setup.length as f32 / reference;
                0.5 + turn / 8.
            }
            _ => {
                Self::turbulence(between(self.card.mean(), size, at)?) / reference / MOST_TURBULENCE
            }
        };
        Some(value.clamp(0., 1.))
    }

    fn show_layers(&self) -> Vec<Value> {
        let layers = self.look.layers(&self.setup).into_iter();
        layers.map(|layer| self.show_layer(&layer)).collect()
    }

    fn show_layer(&self, layer: &Layer) -> Value {
        let mut cells = String::with_capacity(2 * layer.width * layer.height);
        for row in 0..layer.height {
            for column in 0..layer.width {
                // Zero is outside of the tunnel.
                let value = self
                    .shown(layer, layer.at(column, row))
                    .map_or(0, |value| 1 + (value * 254.) as u8);
                // Writing to a text cannot fail.
                write!(cells, "{value:02x}").ok();
            }
        }
        json!({
            "axis": layer.axis,
            "corner": layer.corner,
            "across": layer.across,
            "down": layer.down,
            "normal": layer.normal,
            "width": layer.width,
            "height": layer.height,
            "cells": cells,
        })
    }

    /// What the ends of the colors mean.
    fn ends(&self) -> [String; 2] {
        let speed = f64::from(self.setup.reference()) * self.setup.scale;
        let push = 0.5 * self.setup.density * speed * speed;
        match self.view {
            0 => ["0 m/s".into(), with_unit(2. * speed, "m/s")],
            1 => [with_unit(-2. * push, "Pa"), with_unit(push, "Pa")],
            2 => ["Clockwise".into(), "Counterclockwise".into()],
            _ => [
                "0%".into(),
                format!("{:.0}% or more", MOST_TURBULENCE * 100.),
            ],
        }
    }

    /// Everything that Zee draws. The shape comes only if it is not known yet.
    pub fn picture(&mut self, known: Option<u64>) -> Value {
        let setup = &self.setup;
        let probe = setup.at(self.look.probe);
        let smoke = self.smoke.iter().flatten();
        let smoke: Vec<_> = smoke.map(|side| (side * 10.).round() as i32).collect();
        let progress = self.steps as f64 / setup.crossing() as f64;
        let state =
            (!self.is_settled()).then(|| format!("The flow is settling: {:.0}%", progress * 100.));
        let is_new = known != Some(self.shape);
        let place = |side: usize| {
            let from = (probe[side] - setup.origin[side]) * setup.cell * 1e3;
            rounded(from)
        };
        let mut readings = vec![format!(
            "Probe at {}, {}, {} mm",
            place(0),
            place(1),
            place(2)
        )];
        readings.extend(self.probe.readings());
        json!({ "space": {
            "size": setup.size,
            "shape_id": self.shape,
            "shape": is_new.then_some(&setup.surfaces),
            "turned": self.card.turned(),
            "origin": setup.origin,
            "layers": self.layers,
            "part": setup.part.name,
            "centre": setup.part.centre,
            "ways": [["Upstream", "Downstream"], setup.part.ends, ["Down", "Up"]],
            "offsets": setup.offsets(),
            "view": VIEWS[self.view.min(TURBULENCE)],
            "ends": self.ends(),
            "smoke": smoke,
            "probe": probe,
            "charts": self.probe.charts(),
            "readings": readings,
            "state": state,
            "note": setup.note,
        } })
    }

    #[cfg(test)]
    pub fn mean_at(&self, at: [f64; 3]) -> [f64; 4] {
        let [x, y, z, _] = between(self.card.now(), self.setup.size, at).unwrap();
        let mean = between(self.card.mean(), self.setup.size, at).unwrap();
        assert!([x, y, z].iter().all(|side| side.is_finite()));
        let scale = self.setup.scale;
        [
            f64::from(mean[0]) * scale,
            f64::from(mean[1]) * scale,
            f64::from(mean[2]) * scale,
            f64::from(Self::turbulence(mean)) * scale,
        ]
    }

    #[cfg(test)]
    pub fn strongest(&self) -> Option<f64> {
        self.probe.strongest()
    }
}

/// The 3D tunnel needs Metal.
#[cfg(not(target_os = "macos"))]
pub struct Space;

#[cfg(not(target_os = "macos"))]
impl Space {
    pub fn new(_: Setup, _: &Look, _: usize) -> Result<Self> {
        Err("The 3D wind tunnel only works on a Mac so far.".into())
    }

    pub fn place(self, _: Setup, _: &Look, _: usize) -> Result<Self> {
        Ok(self)
    }

    fn look_at(self, _: &Look, _: usize) -> Result<Self> {
        Ok(self)
    }

    pub fn run(&mut self) -> Result<()> {
        Ok(())
    }

    pub fn picture(&mut self, _: Option<u64>) -> Value {
        Value::Null
    }
}

/// The tunnel of a study, or why there is none.
pub type Shown = std::result::Result<Space, String>;

/// Brings the tunnel up to date with a study. The setup is only asked for if
/// the flow is not the same as before.
pub fn update(
    last: Option<Shown>,
    is_same: bool,
    setup: impl FnOnce() -> Setup,
    look: &Look,
    view: usize,
) -> Option<Shown> {
    if !look.is_space() {
        return None;
    }
    Some(match last {
        Some(Ok(space)) if is_same => space.look_at(look, view),
        Some(Ok(space)) => space.place(setup(), look, view),
        _ => Space::new(setup(), look, view),
    })
}

/// The picture of the next moment.
pub fn picture(shown: &mut Shown, is_running: bool, known: Option<u64>) -> Value {
    let ran = match shown {
        Ok(space) if is_running => space.run(),
        _ => Ok(()),
    };
    if let Err(error) = ran {
        *shown = Err(error);
    }
    match shown {
        Ok(space) => space.picture(known),
        Err(error) => json!({ "problem": error }),
    }
}
