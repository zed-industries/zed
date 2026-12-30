use serde::{Deserialize, Serialize};

pub const ZERO_CELSIUS: f64 = 273.15;
const GRAVITY: f64 = 9.81;
const STEFAN_BOLTZMANN: f64 = 5.670_374e-8;
const ATMOSPHERE: f64 = 101_325.;
/// The gas constant of dry air, in J/(kg·K).
const GAS_CONSTANT: f64 = 287.05;
/// Where the flow along a plate becomes turbulent.
const CRITICAL_REYNOLDS: f64 = 5e5;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Medium {
    #[default]
    Air,
    Water,
}

/// What a medium is like at one temperature.
#[derive(Clone, Copy, Debug)]
struct Properties {
    density: f64,
    conductivity: f64,
    /// Dynamic, in Pa·s.
    viscosity: f64,
    heat_capacity: f64,
    /// How much its volume grows for each degree.
    expansion: f64,
}

impl Properties {
    fn of(medium: Medium, celsius: f64) -> Self {
        match medium {
            Medium::Air => {
                let kelvin = (celsius + ZERO_CELSIUS).max(150.);
                Self {
                    density: ATMOSPHERE / (GAS_CONSTANT * kelvin),
                    // Sutherland's formulas.
                    conductivity: 0.024_14 * (kelvin / ZERO_CELSIUS).powf(1.5) * 467.15
                        / (kelvin + 194.),
                    viscosity: 1.458e-6 * kelvin.powf(1.5) / (kelvin + 110.4),
                    heat_capacity: 1006.,
                    expansion: 1. / kelvin,
                }
            }
            Medium::Water => {
                let celsius = celsius.clamp(1., 100.);
                let density = |celsius: f64| {
                    let away = (celsius - 3.983).powi(2) * (celsius + 283.);
                    999.97 * (1. - away / (503_570. * (celsius + 67.26)))
                };
                let share = (celsius + ZERO_CELSIUS) / 298.15;
                Self {
                    density: density(celsius),
                    // The reference equation of Ramires and others, 1995.
                    conductivity: 0.6065
                        * (-1.484_45 + 4.122_92 * share - 1.638_66 * share * share),
                    viscosity: 2.414e-5 * 10_f64.powf(247.8 / (celsius + ZERO_CELSIUS - 140.)),
                    heat_capacity: 4180.,
                    // Water below 4 °C shrinks when it warms up, which the
                    // formulas for rising water do not know.
                    expansion: ((density(celsius - 0.5) - density(celsius + 0.5))
                        / density(celsius))
                    .max(1e-6),
                }
            }
        }
    }

    fn prandtl(&self) -> f64 {
        self.viscosity * self.heat_capacity / self.conductivity
    }

    fn rayleigh(&self, difference: f64, length: f64) -> f64 {
        let kinematic = self.viscosity / self.density;
        GRAVITY * self.expansion * difference.abs() * length.powi(3) * self.prandtl()
            / (kinematic * kinematic)
    }

    fn reynolds(&self, speed: f64, length: f64) -> f64 {
        self.density * speed * length / self.viscosity
    }
}

/// How the air or the water moves.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Flow {
    /// Only its own warmth moves it.
    #[default]
    Still,
    /// A fan, wind, or a pump.
    Moving,
    /// Still air in a box without openings, which warms up as well.
    ClosedBox,
    /// A person knows how well the surface is cooled.
    Typed,
}

impl Flow {
    pub const ALL: [Self; 4] = [Self::Still, Self::Moving, Self::ClosedBox, Self::Typed];

    pub fn name(self) -> &'static str {
        match self {
            Self::Still => "Still Air",
            Self::Moving => "Fan",
            Self::ClosedBox => "Closed Box",
            Self::Typed => "Known Cooling Rate",
        }
    }

    /// How far the cooling of a real thing is usually from the formulas, as a
    /// share of it. Textbooks give up to 25% for a plate in a clean flow.
    /// Nobody can know the flow in a box that well.
    pub fn doubt(self) -> f64 {
        match self {
            Self::Still => 0.2,
            Self::Moving => 0.25,
            Self::ClosedBox => 0.3,
            Self::Typed => 0.,
        }
    }
}

/// What is around something warm.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Surroundings {
    pub flow: Flow,
    pub medium: Medium,
    /// Far away, or outside of the box, in °C.
    pub temperature: f64,
    /// In m/s.
    pub speed: f64,
    /// The length, width, and height of the closed box, in mm.
    pub enclosure: [f64; 3],
    /// In W/(m²·K).
    pub film: f64,
    /// How well the surface radiates, from 0 to 1.
    pub emissivity: f64,
}

impl Default for Surroundings {
    fn default() -> Self {
        Self {
            flow: Flow::Still,
            medium: Medium::Air,
            temperature: 25.,
            speed: 2.,
            enclosure: [150., 100., 50.],
            film: 10.,
            emissivity: 0.9,
        }
    }
}

/// The air beside a part. In a closed box it is warmer than outside.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Air {
    pub temperature: f64,
    /// What the part radiates to.
    pub walls: f64,
}

/// A surface that the air or the water cools. Lengths are in metres.
#[derive(Clone, Copy, Debug)]
pub enum Surface {
    /// Upright, with its height and its length along a flow.
    Upright {
        height: f64,
        length: f64,
    },
    /// Facing up, with its area for its outline and its length along a flow.
    Up {
        share: f64,
        length: f64,
    },
    Down {
        share: f64,
        length: f64,
    },
    /// Between two upright fins.
    Channel {
        gap: f64,
        length: f64,
    },
    /// A lying round pin, with the flow across it.
    Pin {
        diameter: f64,
    },
}

impl Surface {
    /// A rectangle that faces up.
    pub fn up(length: f64, width: f64) -> Self {
        let share = length * width / (2. * (length + width));
        Self::Up { share, length }
    }

    pub fn down(length: f64, width: f64) -> Self {
        let share = length * width / (2. * (length + width));
        Self::Down { share, length }
    }
}

impl Surroundings {
    /// How well a surface is cooled by what touches it, in W/(m²·K).
    pub fn film(&self, surface: Surface, celsius: f64, air: Air) -> f64 {
        let still = || self.still_film(surface, celsius, air.temperature);
        match self.flow {
            Flow::Typed => self.film,
            Flow::Still | Flow::ClosedBox => still(),
            Flow::Moving => {
                let moved = self.moving_film(surface, celsius, air.temperature);
                // Both work together. The larger one counts most.
                (moved.powi(3) + still().powi(3)).cbrt()
            }
        }
    }

    fn still_film(&self, surface: Surface, celsius: f64, around: f64) -> f64 {
        let difference = (celsius - around).abs().max(1e-3);
        let medium = Properties::of(self.medium, (celsius + around) / 2.);
        let rayleigh = |length| medium.rayleigh(difference, length);
        let (nusselt, length) = match surface {
            // Churchill and Chu, 1975.
            Surface::Upright { height, .. } => {
                let bend = (1. + (0.492 / medium.prandtl()).powf(9. / 16.)).powf(8. / 27.);
                let nusselt = (0.825 + 0.387 * rayleigh(height).powf(1. / 6.) / bend).powi(2);
                (nusselt, height)
            }
            // McAdams, 1954.
            Surface::Up { share, .. } => {
                let rayleigh = rayleigh(share);
                let nusselt = if rayleigh < 1e7 {
                    0.54 * rayleigh.powf(0.25)
                } else {
                    0.15 * rayleigh.cbrt()
                };
                (nusselt, share)
            }
            Surface::Down { share, .. } => (0.27 * rayleigh(share).powf(0.25), share),
            // Churchill and Chu, 1975, for a cylinder.
            Surface::Pin { diameter } => {
                let bend = (1. + (0.559 / medium.prandtl()).powf(9. / 16.)).powf(8. / 27.);
                let nusselt = (0.6 + 0.387 * rayleigh(diameter).powf(1. / 6.) / bend).powi(2);
                (nusselt, diameter)
            }
            // Bar-Cohen and Rohsenow, 1984, for walls of one temperature.
            Surface::Channel { gap, length } => {
                let narrow = rayleigh(gap) * gap / length;
                let nusselt = (576. / narrow.powi(2) + 2.873 / narrow.sqrt()).powf(-0.5);
                (nusselt, gap)
            }
        };
        nusselt * medium.conductivity / length
    }

    fn moving_film(&self, surface: Surface, celsius: f64, around: f64) -> f64 {
        let medium = Properties::of(self.medium, (celsius + around) / 2.);
        let prandtl = medium.prandtl();
        match surface {
            // Teertstra and others, 2000: between developing and full flow.
            Surface::Channel { gap, length } => {
                let reynolds = medium.reynolds(self.speed, gap) * gap / length;
                let full = reynolds * prandtl / 2.;
                let developing =
                    0.664 * reynolds.sqrt() * prandtl.cbrt() * (1. + 3.65 / reynolds.sqrt()).sqrt();
                let nusselt = (full.powi(-3) + developing.powi(-3)).powf(-1. / 3.);
                nusselt * medium.conductivity / gap
            }
            // Churchill and Bernstein, 1977.
            Surface::Pin { diameter } => {
                let reynolds = medium.reynolds(self.speed, diameter);
                let bend = (1. + (0.4 / prandtl).powf(2. / 3.)).powf(0.25);
                let growth = (1. + (reynolds / 282_000.).powf(0.625)).powf(0.8);
                let nusselt = 0.3 + 0.62 * reynolds.sqrt() * prandtl.cbrt() / bend * growth;
                nusselt * medium.conductivity / diameter
            }
            Surface::Upright { length, .. }
            | Surface::Up { length, .. }
            | Surface::Down { length, .. } => {
                let reynolds = medium.reynolds(self.speed, length);
                let nusselt = if reynolds < CRITICAL_REYNOLDS {
                    0.664 * reynolds.sqrt()
                } else {
                    0.037 * reynolds.powf(0.8) - 871.
                };
                nusselt * prandtl.cbrt() * medium.conductivity / length
            }
        }
    }

    /// The heat that a surface radiates for each degree above the air beside
    /// it, in W/(m²·K).
    pub fn radiation(&self, celsius: f64, air: Air) -> f64 {
        let has_none = self.flow == Flow::Typed || self.medium == Medium::Water;
        let difference = celsius - air.temperature;
        if has_none || difference.abs() < 1e-6 {
            return 0.;
        }
        let fourth = |celsius: f64| (celsius + ZERO_CELSIUS).max(0.).powi(4);
        let lost = self.emissivity * STEFAN_BOLTZMANN * (fourth(celsius) - fourth(air.walls));
        // Warm air beside a cold wall would turn the sign around.
        (lost / difference).max(0.)
    }

    /// The air beside a part that gives off this heat, in W. Cooling that is
    /// better or worse than the formulas counts for the box as well.
    pub fn air(&self, heat: f64, cooling: f64) -> Air {
        let outside = Air {
            temperature: self.temperature,
            walls: self.temperature,
        };
        if self.flow != Flow::ClosedBox || heat <= 0. {
            return outside;
        }
        let [length, width, height] = self.enclosure.map(|side| side / 1e3);
        let upright = Surface::Upright {
            height,
            length: height,
        };
        // Nothing leaves through the floor, on which the box stands.
        let faces = [
            (2. * (length + width) * height, upright),
            (length * width, Surface::up(length, width)),
        ];
        let lost = |warm: f64, air: Air, radiates: bool| -> f64 {
            faces
                .iter()
                .map(|(area, surface)| {
                    let film = cooling * self.film(*surface, warm, air);
                    let radiated = if radiates {
                        self.radiation(warm, air)
                    } else {
                        0.
                    };
                    area * (film + radiated) * (warm - air.temperature)
                })
                .sum()
        };
        let walls = balance(self.temperature, heat, |warm| lost(warm, outside, true));
        let beside = Air {
            temperature: walls,
            walls,
        };
        Air {
            temperature: balance(walls, heat, |warm| lost(warm, beside, false)),
            walls,
        }
    }
}

/// The temperature at which something loses as much heat as it gets. It has to
/// lose more the warmer it is.
pub fn balance(coldest: f64, heat: f64, lost: impl Fn(f64) -> f64) -> f64 {
    let (mut low, mut high) = (coldest, coldest + 1.);
    while lost(high) < heat && high < 1e5 {
        high = coldest + (high - coldest) * 2.;
    }
    for _ in 0..60 {
        let middle = (low + high) / 2.;
        if lost(middle) < heat {
            low = middle;
        } else {
            high = middle;
        }
    }
    (low + high) / 2.
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTSIDE: Air = Air {
        temperature: 25.,
        walls: 25.,
    };

    fn is_near(value: f64, wanted: f64, share: f64) {
        assert!(
            (value - wanted).abs() <= share * wanted.abs(),
            "{value} is not {wanted}"
        );
    }

    #[test]
    fn test_air_and_water_are_as_in_tables() {
        // Incropera, tables A.4 at 300 K and A.6 at 300 K.
        let air = Properties::of(Medium::Air, 26.85);
        is_near(air.conductivity, 0.0263, 0.01);
        is_near(air.viscosity, 184.6e-7, 0.01);
        is_near(air.prandtl(), 0.707, 0.01);
        let water = Properties::of(Medium::Water, 26.85);
        is_near(water.conductivity, 0.613, 0.01);
        is_near(water.viscosity, 855e-6, 0.02);
        is_near(water.expansion, 276.1e-6, 0.03);
        is_near(water.prandtl(), 5.83, 0.03);
    }

    #[test]
    fn test_plates_are_cooled_as_in_the_textbook() {
        // Incropera, example 9.2: a glass door of 0.71 m at 232 °C, in air of
        // 23 °C, loses 7 W/(m²·K).
        let still = Surroundings::default();
        let door = Surface::Upright {
            height: 0.71,
            length: 1.02,
        };
        let air = Air {
            temperature: 23.,
            walls: 23.,
        };
        is_near(still.film(door, 232., air), 7., 0.03);

        // The laminar flow of air at 300 K over a plate of 0.5 m, at 10 m/s.
        let fan = Surroundings {
            flow: Flow::Moving,
            speed: 10.,
            ..Surroundings::default()
        };
        let plate = Surface::up(0.5, 0.5);
        let reynolds: f64 = 10. * 0.5 / 15.89e-6;
        let wanted = 0.664 * reynolds.sqrt() * 0.707_f64.cbrt() * 0.0263 / 0.5;
        let air = Air {
            temperature: 26.85,
            walls: 26.85,
        };
        is_near(fan.moving_film(plate, 26.86, 26.85), wanted, 0.01);
        assert!(fan.film(plate, 60., air) > still.film(plate, 60., air));
    }

    #[test]
    fn test_pins_are_cooled_as_in_the_textbook() {
        // Incropera, example 7.4: 12.7 mm at 128.4 °C in 10 m/s gives 96.
        let fan = Surroundings {
            flow: Flow::Moving,
            speed: 10.,
            ..Surroundings::default()
        };
        let pin = Surface::Pin { diameter: 0.0127 };
        is_near(fan.moving_film(pin, 128.4, 26.2), 96., 0.05);
        // Incropera, example 9.4: a pipe of 0.1 m at 165 °C in air of 23 °C
        // loses 7.29 W/(m²·K), from a Nusselt number of 23.3.
        let pipe = Surface::Pin { diameter: 0.1 };
        is_near(fan.still_film(pipe, 165., 23.), 7.29, 0.03);
    }

    #[test]
    fn test_narrow_and_wide_channels_have_their_limits() {
        let still = Surroundings::default();
        let film = |gap| still.film(Surface::Channel { gap, length: 0.1 }, 65., OUTSIDE);
        // Wide apart, each fin is alone. Close together, the air sticks.
        let alone = still.film(
            Surface::Upright {
                height: 0.1,
                length: 0.1,
            },
            65.,
            OUTSIDE,
        );
        is_near(film(0.05), alone, 0.25);
        assert!(film(0.002) < alone / 5.);

        // Between those, a gap near 7 mm cools most for its volume. This is
        // the optimum of Bar-Cohen and Rohsenow: 2.714 for the shape.
        let medium = Properties::of(Medium::Air, 45.);
        let shape = medium.rayleigh(40., 0.1) / 0.1_f64.powi(4);
        let best = 2.714 / shape.powf(0.25);
        let cooled = |gap: f64| film(gap) / (gap + 0.001);
        assert!(cooled(best) > cooled(best * 0.6) && cooled(best) > cooled(best * 1.6));
        is_near(best, 0.0066, 0.1);
    }

    #[test]
    fn test_radiation_and_typed_films() {
        let still = Surroundings::default();
        // 0.9 σ (T⁴ - T₀⁴) at 75 °C against 25 °C.
        is_near(still.radiation(75., OUTSIDE) * 50., 346.6, 0.005);
        let typed = Surroundings {
            flow: Flow::Typed,
            film: 12.,
            ..Surroundings::default()
        };
        assert_eq!(typed.film(Surface::up(0.1, 0.1), 80., OUTSIDE), 12.);
        assert_eq!(typed.radiation(80., OUTSIDE), 0.);
    }

    #[test]
    fn test_a_closed_box_is_warmer_inside() {
        let closed = Surroundings {
            flow: Flow::ClosedBox,
            ..Surroundings::default()
        };
        let air = closed.air(5., 1.);
        assert!(air.walls > 30. && air.temperature > air.walls + 3.);
        assert!(closed.air(5., 0.7).temperature > air.temperature);
        assert!(closed.air(10., 1.).temperature > air.temperature);
        assert_eq!(Surroundings::default().air(5., 1.), OUTSIDE);
    }
}
