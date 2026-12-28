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
    Other,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fluid {
    pub kind: FluidKind,
    /// In °C.
    pub temperature: f64,
    /// In metres above the sea, for air.
    pub altitude: f64,
    /// In metres below the surface, for water.
    pub depth: f64,
    /// In kg/m³, for another fluid.
    pub density: f64,
    /// In mPa·s, for another fluid.
    pub viscosity: f64,
}

impl Default for Fluid {
    fn default() -> Self {
        Self {
            kind: FluidKind::Air,
            temperature: 15.,
            altitude: 0.,
            depth: 1.,
            density: 1.225,
            viscosity: 0.018,
        }
    }
}

impl Fluid {
    pub fn fields(&mut self, section: usize) -> Vec<Field<'_>> {
        let Self {
            kind: chosen,
            temperature,
            altitude,
            depth,
            density,
            viscosity,
        } = self;
        let kind = *chosen;
        let kinds = [FluidKind::Air, FluidKind::Water, FluidKind::Other];
        let mut fields = vec![Field {
            section,
            row: 0,
            name: "Fluid",
            kind: Kind::Choice {
                names: vec!["Air", "Water", "Other"],
                chosen: kind as usize,
                choose: Box::new(move |index| *chosen = kinds[index]),
            },
        }];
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
            FluidKind::Water => {
                add(1, "Temperature", temperature, "°C", [0., 95.]);
                add(3, "Depth", depth, "m", [0., 11_000.]);
            }
            FluidKind::Other => {
                add(4, "Density", density, "kg/m³", [1e-3, 1e5]);
                add(5, "Viscosity", viscosity, "mPa·s", [1e-4, 1e6]);
            }
        }
        fields
    }

    fn kelvin(&self) -> f64 {
        self.temperature + ZERO_CELSIUS
    }

    pub fn pressure(&self) -> f64 {
        match self.kind {
            // The standard atmosphere up to 11 km.
            FluidKind::Air => ATMOSPHERE * (1. - 2.25577e-5 * self.altitude).powf(5.25588),
            FluidKind::Water => ATMOSPHERE + self.density() * GRAVITY * self.depth,
            FluidKind::Other => ATMOSPHERE,
        }
    }

    /// In kg/m³.
    pub fn density(&self) -> f64 {
        let celsius = self.temperature;
        match self.kind {
            FluidKind::Air => self.pressure() / (GAS_CONSTANT * self.kelvin()),
            // Within 0.05% between 0 and 95 °C.
            FluidKind::Water => {
                999.97
                    * (1.
                        - (celsius - 3.983).powi(2) * (celsius + 283.)
                            / (503_570. * (celsius + 67.26)))
            }
            FluidKind::Other => self.density,
        }
    }

    /// In Pa·s.
    pub fn viscosity(&self) -> f64 {
        let kelvin = self.kelvin();
        match self.kind {
            // Sutherland's formula.
            FluidKind::Air => 1.458e-6 * kelvin.powf(1.5) / (kelvin + 110.4),
            // Within 2.5% between 0 and 370 °C.
            FluidKind::Water => 2.414e-5 * 10_f64.powf(247.8 / (kelvin - 140.)),
            FluidKind::Other => self.viscosity * 1e-3,
        }
    }

    /// In m/s, where it matters.
    pub fn speed_of_sound(&self) -> Option<f64> {
        let is_air = self.kind == FluidKind::Air;
        is_air.then(|| (HEAT_RATIO * GAS_CONSTANT * self.kelvin()).sqrt())
    }

    pub fn reynolds(&self, speed: f64, length: f64) -> f64 {
        self.density() * speed.abs() * length / self.viscosity()
    }

    /// How far the pressure can fall before water boils, as a pressure
    /// coefficient at a speed.
    pub fn cavitation(&self, speed: f64) -> Option<f64> {
        if self.kind != FluidKind::Water {
            return None;
        }
        // Antoine's equation, in millimetres of mercury.
        let boiling = 133.322 * 10_f64.powf(8.07131 - 1730.63 / (233.426 + self.temperature));
        Some((self.pressure() - boiling) / (0.5 * self.density() * speed * speed))
    }

    pub fn readings(&self) -> Vec<String> {
        if self.kind == FluidKind::Other {
            return Vec::new();
        }
        vec![
            format!("Density = {}", with_unit(self.density(), "kg/m³")),
            format!("Viscosity = {} mPa·s", rounded(self.viscosity() * 1e3)),
        ]
    }

    /// Why the methods may be wrong at this speed.
    pub fn warnings(&self, speed: f64, reynolds: f64, most_mach: f64) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(sound) = self.speed_of_sound() {
            let mach = speed / sound;
            if mach > most_mach {
                warnings.push(format!(
                    "Mach {mach:.2}: above {most_mach} the air is squeezed, which this method leaves out."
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
