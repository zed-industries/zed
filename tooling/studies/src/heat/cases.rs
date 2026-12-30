//! What follows from the values, with formulas from textbooks. Everything is
//! in SI units here, apart from temperatures, which are in °C.

use std::f64::consts::PI;

use engineering_heat::{Air, Surface, Surroundings, balance};

use super::{Block, Chip, Fin, Shape, Sink, Wall};

/// Where a sink that a chip sits on is warm.
pub struct SinkState {
    pub base: f64,
    pub air: Air,
    pub efficiency: f64,
    /// Between two fins, in W/(m²·K).
    pub film: f64,
}

/// One place on the way of the heat, from the chip to the air.
pub struct Place {
    pub name: &'static str,
    pub temperature: f64,
    /// To the next place, in K/W.
    pub resistance: f64,
}

/// `tanh(x) / x`, which is the efficiency of a fin.
fn efficiency(bend: f64) -> f64 {
    if bend < 1e-6 { 1. } else { bend.tanh() / bend }
}

impl Sink {
    /// Between two fins, in mm.
    pub fn gap(&self) -> f64 {
        let count = self.count as f64;
        (self.width - count * self.thickness) / (count - 1.)
    }

    /// The heat that leaves at a temperature of the base. The back, on which
    /// the chip sits, counts as covered.
    fn lost(&self, around: &Surroundings, air: Air, warm: f64, cooling: f64) -> [f64; 3] {
        let [length, width, base, height, thickness] = [
            self.length,
            self.width,
            self.base,
            self.height,
            self.thickness,
        ]
        .map(|size| size / 1e3);
        let count = self.count as f64;
        let gap = self.gap() / 1e3;
        let film = |surface| cooling * around.film(surface, warm, air);
        let beside = Surface::Upright {
            height: length,
            length,
        };
        let (between, beside) = (film(Surface::Channel { gap, length }), film(beside));
        let bend = |film: f64| {
            let reach = height + thickness / 2.;
            reach * (2. * film / (self.material.conductivity * thickness)).sqrt()
        };
        let sides = height * length;
        let inner = 2. * (count - 1.) * sides * between * efficiency(bend(between));
        let outer = 2. * sides * beside * efficiency(bend(beside));
        let ends = count * thickness * (length + 2. * height) * beside * efficiency(bend(beside));
        let floor = (count - 1.) * gap * length * between;
        let edges = 2. * (length + width) * base * beside;
        // Fins see each other, so only the outline radiates.
        let depth = base + height;
        let outline = length * width + 2. * (length + width) * depth;
        let radiated = outline * around.radiation(warm, air);
        let total = inner + outer + ends + floor + edges + radiated;
        [
            total * (warm - air.temperature),
            efficiency(bend(between)),
            between,
        ]
    }

    pub fn state(&self, around: &Surroundings, heat: f64, cooling: f64) -> SinkState {
        let air = around.air(heat, cooling);
        let base = balance(air.temperature, heat, |warm| {
            self.lost(around, air, warm, cooling)[0]
        });
        let [_, efficiency, film] = self.lost(around, air, base, cooling);
        SinkState {
            base,
            air,
            efficiency,
            film,
        }
    }

    /// From a small chip into a wide base, in K/W: Lee, Song, and others, 1995.
    pub fn spreading(&self, contact: f64, beyond: f64) -> f64 {
        let area = self.length * self.width / 1e6;
        let (small, wide) = ((contact / PI).sqrt(), (area / PI).sqrt());
        let share = (small / wide).min(1.);
        let depth = self.base / 1e3 / wide;
        let conductivity = self.material.conductivity;
        let leaving = wide / (conductivity * area * beyond.max(1e-9));
        let bend = PI + 1. / (PI.sqrt() * share);
        let steep = (bend * depth).tanh();
        let narrowing = (steep + bend / leaving) / (1. + bend / leaving * steep);
        // For the mean temperature below the chip. Its middle is a little warmer.
        let shape = share * depth / PI.sqrt() + (1. - share).powf(1.5) * narrowing / 2.;
        shape / (conductivity * small * PI.sqrt())
    }
}

impl Chip {
    /// The way of the heat from the junction to the air.
    pub fn path(&self, sink: &Sink, around: &Surroundings, heat: f64, cooling: f64) -> Vec<Place> {
        let place = |name, temperature, resistance| Place {
            name,
            temperature,
            resistance,
        };
        if !self.has_sink {
            return self.path_alone(around, heat, cooling);
        }
        let state = sink.state(around, heat, cooling);
        let contact = self.contact_length * self.contact_width / 1e6;
        let outward = (state.base - state.air.temperature) / heat;
        let spreading = sink.spreading(contact, outward);
        let pad = self.pad_thickness / 1e3 / (self.pad_conductivity * contact);
        let below = state.base + heat * spreading;
        let case = below + heat * pad;
        vec![
            place("Junction", case + heat * self.inside, self.inside),
            place("Case", case, pad),
            place("Under the Chip", below, spreading),
            place("Heat Sink", state.base, outward),
            place("Air", state.air.temperature, 0.),
        ]
    }

    /// Without a heat sink, as its data sheet says for still air.
    pub fn path_alone(&self, around: &Surroundings, heat: f64, cooling: f64) -> Vec<Place> {
        let air = around.air(heat, cooling).temperature;
        let outward = (self.alone - self.inside).max(0.) / cooling;
        let case = air + heat * outward;
        vec![
            Place {
                name: "Junction",
                temperature: case + heat * self.inside,
                resistance: self.inside,
            },
            Place {
                name: "Case",
                temperature: case,
                resistance: outward,
            },
            Place {
                name: "Air",
                temperature: air,
                resistance: 0.,
            },
        ]
    }

    pub fn junction(&self, sink: &Sink, around: &Surroundings, heat: f64, cooling: f64) -> f64 {
        let path = self.path(sink, around, heat, cooling);
        path.first().map_or(f64::NAN, |place| place.temperature)
    }

    /// The most heat that keeps the junction below its limit.
    pub fn most_heat(&self, sink: &Sink, around: &Surroundings, cooling: f64) -> Option<f64> {
        let is_fine = |heat| self.junction(sink, around, heat, cooling) <= self.limit;
        let (mut low, mut high) = (1e-6, 1e5);
        if !is_fine(low) || is_fine(high) {
            return None;
        }
        for _ in 0..50 {
            let middle = f64::sqrt(low * high);
            if is_fine(middle) {
                low = middle;
            } else {
                high = middle;
            }
        }
        Some(low)
    }
}

impl Wall {
    /// From the air inside to the air outside: the place in m, and the
    /// temperature there. The air on both sides has no place of its own.
    pub fn profile(&self) -> Vec<[f64; 2]> {
        let flux = self.flux();
        let mut place = 0.;
        let mut warm = self.inside - flux / self.inside_film;
        let mut points = vec![[place, warm]];
        for layer in &self.layers {
            let thickness = layer.thickness / 1e3;
            place += thickness;
            warm -= flux * thickness / layer.material.conductivity;
            points.push([place, warm]);
        }
        points
    }

    /// How much heat passes for each degree, in W/(m²·K).
    pub fn transmittance(&self) -> f64 {
        let layers = self.layers.iter();
        let layers = layers.map(|layer| layer.thickness / 1e3 / layer.material.conductivity);
        1. / (1. / self.inside_film + layers.sum::<f64>() + 1. / self.outside_film)
    }

    /// In W/m².
    pub fn flux(&self) -> f64 {
        (self.inside - self.outside) * self.transmittance()
    }
}

pub struct FinState {
    pub heat: f64,
    pub efficiency: f64,
    /// How much more leaves than without the fin.
    pub gain: f64,
    pub film: f64,
    pub air: Air,
    /// The place in m, and the temperature there.
    pub profile: Vec<[f64; 2]>,
}

impl Fin {
    /// The fin of a textbook, whose tip loses heat as well.
    pub fn state(&self, around: &Surroundings, cooling: f64) -> FinState {
        let [length, width, thickness] =
            [self.length, self.width, self.thickness].map(|size| size / 1e3);
        let (outline, section, surface) = match self.shape {
            Shape::Flat => (
                2. * (width + thickness),
                width * thickness,
                Surface::Upright {
                    height: width,
                    length: width,
                },
            ),
            Shape::Round => (
                PI * thickness,
                PI * thickness * thickness / 4.,
                Surface::Pin {
                    diameter: thickness,
                },
            ),
        };
        let conductivity = self.material.conductivity;
        let area = outline * length + section;
        let mut air = around.air(0., cooling);
        // The cooling follows from the mean temperature, and the other way
        // around.
        let mut mean = (self.root + air.temperature) / 2.;
        let mut state = (0., 1., 0., 0., 0.);
        for _ in 0..60 {
            let film = cooling * around.film(surface, mean, air) + around.radiation(mean, air);
            let bend = (film * outline / (conductivity * section)).sqrt();
            let tip = film / (bend * conductivity);
            let back = (1. - tip) * (-2. * bend * length).exp();
            let flow = (film * outline * conductivity * section).sqrt();
            let above = self.root - air.temperature;
            let heat = flow * above * (1. + tip - back) / (1. + tip + back);
            let efficiency = heat / (film * area * above);
            state = (heat, efficiency, film, bend, tip);
            mean = (mean + air.temperature + efficiency * above) / 2.;
            if around.flow == engineering_heat::Flow::ClosedBox {
                let warm = around.air(heat, cooling);
                air.temperature = (air.temperature + warm.temperature.min(self.root - 0.1)) / 2.;
                air.walls = (air.walls + warm.walls.min(self.root - 0.1)) / 2.;
            }
        }
        let (heat, efficiency, film, bend, tip) = state;
        let above = self.root - air.temperature;
        let whole = 1. + tip + (1. - tip) * (-2. * bend * length).exp();
        let profile = (0..=60).map(|step| {
            let place = length * f64::from(step) / 60.;
            let back = (1. - tip) * (-2. * bend * (length - place)).exp();
            let share = (-bend * place).exp() * (1. + tip + back) / whole;
            [place, air.temperature + above * share]
        });
        FinState {
            heat,
            efficiency,
            gain: heat / (film * section * above),
            film,
            air,
            profile: profile.collect(),
        }
    }
}

pub struct BlockState {
    pub air: Air,
    /// In kg.
    pub mass: f64,
    /// When it stays as it is.
    pub settled: f64,
    /// In s: after it, 63% of the change is done.
    pub time_constant: f64,
    /// Below 0.1, all of the block has nearly one temperature.
    pub biot: f64,
    /// The time in s, and the temperature then.
    pub course: Vec<[f64; 2]>,
}

impl Block {
    pub fn state(&self, around: &Surroundings, cooling: f64) -> BlockState {
        let [length, width, height] = [self.length, self.width, self.height].map(|size| size / 1e3);
        let air = around.air(self.heat, cooling);
        let upright = Surface::Upright { height, length };
        let faces = [
            (2. * (length + width) * height, upright),
            (length * width, Surface::up(length, width)),
            (length * width, Surface::down(length, width)),
        ];
        let conductance = |warm: f64| -> f64 {
            let faces = faces.iter().map(|(area, surface)| {
                area * (cooling * around.film(*surface, warm, air) + around.radiation(warm, air))
            });
            faces.sum()
        };
        let volume = length * width * height;
        let area: f64 = faces.iter().map(|(area, _)| area).sum();
        let mass = volume * self.material.density.unwrap_or(f64::NAN);
        let capacity = mass * self.material.heat_capacity.unwrap_or(f64::NAN);
        let settled = if self.heat > 0. {
            balance(air.temperature, self.heat, |warm| {
                conductance(warm) * (warm - air.temperature)
            })
        } else {
            air.temperature
        };
        // A change slows down where the cooling is weak, near the end of it.
        let time_constant = capacity / conductance((self.start + settled) / 2.);
        let duration = self
            .duration
            .map_or(time_constant * 5., |minutes| minutes * 60.);
        const STEPS: usize = 600;
        let step = duration / STEPS as f64;
        let change =
            |warm: f64| (self.heat - conductance(warm) * (warm - air.temperature)) / capacity;
        let mut warm = self.start;
        let mut course = vec![[0., warm]];
        for index in 1..=STEPS {
            // A long duration must not make a step longer than the change.
            let parts = (step / (time_constant * 0.02)).ceil().clamp(1., 200.);
            let part = step / parts;
            for _ in 0..parts as usize {
                let middle = warm + change(warm) * part / 2.;
                warm += change(middle) * part;
            }
            course.push([index as f64 * step, warm]);
        }
        let film = conductance((self.start + settled) / 2.) / area;
        BlockState {
            air,
            mass,
            settled,
            time_constant,
            biot: film * volume / area / self.material.conductivity,
            course,
        }
    }
}

/// When a course first reaches a temperature, in s.
pub fn reaches(course: &[[f64; 2]], wanted: f64) -> Option<f64> {
    course.windows(2).find_map(|pair| {
        let [[start, before], [end, after]] = pair else {
            return None;
        };
        let is_between = (before - wanted) * (after - wanted) <= 0. && before != after;
        is_between.then(|| start + (end - start) * (wanted - before) / (after - before))
    })
}
