//! What flows: air, water, or something with known properties.

use serde::{Deserialize, Serialize};

use crate::fields::{Field, Kind, rounded, with_unit};

/// The gas constant of dry air, in J/(kg·K), and its ratio of heat capacities.
const GAS_CONSTANT: f64 = 287.05;
const HEAT_RATIO: f64 = 1.4;
const ZERO_CELSIUS: f64 = 273.15;
const ATMOSPHERE: f64 = 101_325.;
const GRAVITY: f64 = 9.81;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FluidKind {
    #[default]
    Air,
    Water,
    SeaWater,
    Other,
}

const KINDS: [FluidKind; 4] = [
    FluidKind::Air,
    FluidKind::Water,
    FluidKind::SeaWater,
    FluidKind::Other,
];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Fluid {
    pub kind: FluidKind,
    /// In °C.
    pub temperature: f64,
    /// In metres above the sea, for air.
    pub altitude: f64,
    /// In metres below the surface, for water.
    pub depth: f64,
    #[serde(flatten)]
    pub typed: Typed,
}

/// The properties of another fluid.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Typed {
    /// In kg/m³.
    pub density: f64,
    /// In mPa·s.
    pub viscosity: f64,
    /// In m/s.
    pub sound: Option<f64>,
    /// Around the wing, in kPa.
    pub pressure: f64,
    /// Below this pressure the fluid boils, in kPa.
    pub vapour: Option<f64>,
}

impl Default for Typed {
    fn default() -> Self {
        Self {
            density: 1.225,
            viscosity: 0.018,
            sound: None,
            pressure: ATMOSPHERE / 1e3,
            vapour: None,
        }
    }
}

impl Default for Fluid {
    fn default() -> Self {
        Self {
            kind: FluidKind::Air,
            temperature: 15.,
            altitude: 0.,
            depth: 1.,
            typed: Typed::default(),
        }
    }
}

impl Fluid {
    pub fn fields(&mut self, section: usize) -> Vec<Field<'_>> {
        // Another fluid starts as a copy of the last one, so that a person
        // changes only what is different.
        let start = Typed {
            density: tidy(self.density()),
            viscosity: tidy(self.viscosity() * 1e3),
            sound: self.speed_of_sound().map(tidy),
            pressure: tidy(self.pressure() / 1e3),
            vapour: self.vapour_pressure().map(|value| tidy(value / 1e3)),
        };
        let Self {
            kind: chosen,
            temperature,
            altitude,
            depth,
            typed,
        } = self;
        let kind = *chosen;
        let mut fields = Vec::new();
        let mut add = |row, name, value, unit, allowed| {
            fields.push(Field {
                section,
                row,
                name,
                kind: Kind::Number {
                    value,
                    unit,
                    allowed,
                },
            });
        };
        match kind {
            FluidKind::Air => {
                add(1, "Temperature", temperature, "°C", [-60., 60.]);
                add(2, "Altitude", altitude, "m", [0., 11_000.]);
            }
            FluidKind::Water | FluidKind::SeaWater => {
                add(1, "Temperature", temperature, "°C", [0., 95.]);
                add(3, "Depth", depth, "m", [0., 11_000.]);
            }
            FluidKind::Other => {}
        }
        let choose: Box<dyn FnOnce(usize) + '_> = if kind == FluidKind::Other {
            let Typed {
                density,
                viscosity,
                sound,
                pressure,
                vapour,
            } = typed;
            add(4, "Density", density, "kg/m³", [1e-3, 1e5]);
            add(5, "Viscosity", viscosity, "mPa·s", [1e-4, 1e6]);
            add(7, "Pressure", pressure, "kPa", [1e-3, 1e6]);
            for (row, name, value, unit, allowed, none) in [
                (6, "Speed of Sound", sound, "m/s", [1., 1e4], "Leave out"),
                (8, "Boils Below", vapour, "kPa", [1e-6, 1e6], "Never"),
            ] {
                fields.push(Field {
                    section,
                    row,
                    name,
                    kind: Kind::Optional {
                        value,
                        unit,
                        allowed,
                        none,
                    },
                });
            }
            Box::new(move |index| *chosen = KINDS[index])
        } else {
            Box::new(move |index| {
                *chosen = KINDS[index];
                if *chosen == FluidKind::Other {
                    *typed = start;
                }
            })
        };
        fields.insert(
            0,
            Field {
                section,
                row: 0,
                name: "Fluid",
                kind: Kind::Choice {
                    names: vec!["Air", "Fresh Water", "Sea Water", "Other"],
                    chosen: kind as usize,
                    choose,
                },
            },
        );
        fields
    }

    fn kelvin(&self) -> f64 {
        self.temperature + ZERO_CELSIUS
    }

    pub fn pressure(&self) -> f64 {
        match self.kind {
            // The standard atmosphere up to 11 km.
            FluidKind::Air => ATMOSPHERE * (1. - 2.25577e-5 * self.altitude).powf(5.25588),
            FluidKind::Water | FluidKind::SeaWater => {
                ATMOSPHERE + self.density() * GRAVITY * self.depth
            }
            FluidKind::Other => self.typed.pressure * 1e3,
        }
    }

    /// In kg/m³.
    pub fn density(&self) -> f64 {
        let celsius = self.temperature;
        // Within 0.05% between 0 and 95 °C.
        let fresh = || {
            let away = (celsius - 3.983).powi(2) * (celsius + 283.);
            999.97 * (1. - away / (503_570. * (celsius + 67.26)))
        };
        match self.kind {
            FluidKind::Air => self.pressure() / (GAS_CONSTANT * self.kelvin()),
            FluidKind::Water => fresh(),
            // For 35 g of salt in each kilogram, within 0.05% up to 40 °C of
            // the equation of state by UNESCO.
            FluidKind::SeaWater => fresh() + 28.2 - 0.09 * celsius + 0.0008 * celsius * celsius,
            FluidKind::Other => self.typed.density,
        }
    }

    /// In Pa·s.
    pub fn viscosity(&self) -> f64 {
        let kelvin = self.kelvin();
        // Within 2.5% between 0 and 370 °C.
        let fresh = || 2.414e-5 * 10_f64.powf(247.8 / (kelvin - 140.));
        match self.kind {
            // Sutherland's formula.
            FluidKind::Air => 1.458e-6 * kelvin.powf(1.5) / (kelvin + 110.4),
            FluidKind::Water => fresh(),
            FluidKind::SeaWater => fresh() * (1.05 + 0.0012 * self.temperature),
            FluidKind::Other => self.typed.viscosity * 1e-3,
        }
    }

    /// In m/s, if it is known.
    pub fn speed_of_sound(&self) -> Option<f64> {
        let celsius = self.temperature;
        // Within 1% between 0 and 40 °C.
        let fresh = || 1402.4 + 5.01 * celsius - 0.055 * celsius.powi(2) + 2.2e-4 * celsius.powi(3);
        match self.kind {
            FluidKind::Air => Some((HEAT_RATIO * GAS_CONSTANT * self.kelvin()).sqrt()),
            FluidKind::Water => Some(fresh()),
            FluidKind::SeaWater => Some(fresh() + 47. - 0.35 * celsius),
            FluidKind::Other => self.typed.sound,
        }
    }

    /// In Pa, for something that can boil.
    pub fn vapour_pressure(&self) -> Option<f64> {
        // Antoine's equation, in millimetres of mercury.
        let fresh = || 133.322 * 10_f64.powf(8.07131 - 1730.63 / (233.426 + self.temperature));
        match self.kind {
            FluidKind::Air => None,
            FluidKind::Water => Some(fresh()),
            FluidKind::SeaWater => Some(0.98 * fresh()),
            FluidKind::Other => self.typed.vapour.map(|value| value * 1e3),
        }
    }

    pub fn reynolds(&self, speed: f64, length: f64) -> f64 {
        self.density() * speed.abs() * length / self.viscosity()
    }

    /// How far the pressure can fall before the fluid boils, in Pa.
    pub fn room(&self) -> Option<f64> {
        Some(self.pressure() - self.vapour_pressure()?)
    }

    /// How far the pressure can fall before the fluid boils, as a pressure
    /// coefficient at a speed.
    pub fn cavitation(&self, speed: f64) -> Option<f64> {
        Some(self.room()? / (0.5 * self.density() * speed * speed))
    }

    pub fn readings(&self) -> Vec<String> {
        let kinematic = self.viscosity() / self.density() * 1e6;
        let kinematic = format!("Viscosity for its density = {} mm²/s", rounded(kinematic));
        if self.kind == FluidKind::Other {
            return vec![kinematic];
        }
        let mut readings = vec![
            format!("Density = {}", with_unit(self.density(), "kg/m³")),
            format!("Viscosity = {} mPa·s", rounded(self.viscosity() * 1e3)),
            kinematic,
        ];
        if let Some(sound) = self.speed_of_sound() {
            readings.push(format!("Speed of sound = {}", with_unit(sound, "m/s")));
        }
        if let Some(vapour) = self.vapour_pressure() {
            readings.push(format!("Boils below {}", with_unit(vapour / 1e3, "kPa")));
        }
        readings
    }

    /// Why the methods may be wrong at this speed.
    pub fn warnings(&self, speed: f64, reynolds: f64, most_mach: f64) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(sound) = self.speed_of_sound() {
            let mach = speed / sound;
            if mach > most_mach {
                warnings.push(format!(
                    "Mach {mach:.2}: above {most_mach} the fluid is squeezed, which this method leaves out."
                ));
            }
        }
        if reynolds < 1e5 {
            warnings.push(format!(
                "Reynolds number {}: below 100000 the flow separates and comes back in ways that this method only guesses.",
                rounded(reynolds)
            ));
        }
        warnings
    }
}

/// Four digits, as they are shown.
fn tidy(value: f64) -> f64 {
    format!("{value:.3e}").parse().unwrap_or(value)
}
