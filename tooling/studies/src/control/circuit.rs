//! Turns a continuous PID controller into a circuit of operational amplifiers.

use super::{Design, ExportOption, ExportRequest, Exported, ExportedFile, Kind};
use crate::{Result, fields::rounded};

/// The values of common resistors in each decade (E24).
const RESISTORS: [f64; 24] = [
    1.0, 1.1, 1.2, 1.3, 1.5, 1.6, 1.8, 2.0, 2.2, 2.4, 2.7, 3.0, 3.3, 3.6, 3.9, 4.3, 4.7, 5.1, 5.6,
    6.2, 6.8, 7.5, 8.2, 9.1,
];
/// The values of common capacitors in each decade (E6).
const CAPACITORS: [f64; 6] = [1.0, 1.5, 2.2, 3.3, 4.7, 6.8];
/// Smaller resistors need too much current, and larger ones pick up noise.
const RESISTANCE: [f64; 2] = [1e3, 1e7];
/// A resistor that suits every operational amplifier.
const USUAL: f64 = 1e4;

pub fn problem(design: &Design) -> Option<String> {
    let controller = &design.controller;
    let gains = [
        controller.proportional,
        controller.integral,
        controller.derivative,
    ];
    let reason = if controller.kind == Kind::Mpc {
        "Prediction solves equations in each step, which needs software."
    } else if controller.kind == Kind::Compensator {
        "Zee can only build a PID as a circuit so far, not free poles and zeros."
    } else if design.is_discrete() {
        "A discrete controller calculates in steps, which needs software. Choose continuous time for a circuit."
    } else if gains.iter().all(|gain| *gain == 0.) {
        "All three gains are zero, so there is nothing to build."
    } else if gains.iter().any(|gain| *gain > 0.) && gains.iter().any(|gain| *gain < 0.) {
        "The gains have different signs."
    } else {
        return None;
    };
    Some(reason.into())
}

fn resistor(wanted: f64) -> f64 {
    nearest(wanted, &RESISTORS)
}

fn nearest(wanted: f64, values: &[f64]) -> f64 {
    let decade = 10_f64.powf(wanted.log10().floor());
    let away = |value: &f64| (value / wanted).ln().abs();
    let choices = values.iter().map(|value| value * decade);
    choices
        .chain([decade * 10.])
        .min_by(|a, b| away(a).total_cmp(&away(b)))
        .unwrap_or(wanted)
}

fn is_usual(resistance: f64) -> bool {
    (RESISTANCE[0]..=RESISTANCE[1]).contains(&resistance)
}

fn capacitors() -> impl Iterator<Item = f64> {
    let decades = (-10..=-5).map(|power| 10_f64.powi(power));
    decades.flat_map(|decade| CAPACITORS.map(|value| value * decade))
}

/// How far a value is from the wanted one, and how far a part is from one that
/// is easy to use.
fn cost(errors: &[f64], resistances: &[f64], capacitance: f64) -> f64 {
    let error: f64 = errors.iter().map(|ratio| ratio.ln().abs()).sum();
    // Large capacitors leak, which an integral cannot stand.
    let large = (capacitance / 1e-6).log10();
    let unusual = |resistance: &f64| (resistance / (3. * USUAL)).log10().abs();
    error * 10. + resistances.iter().map(unusual).sum::<f64>() * 0.05 + large.max(0.) * 0.3
}

/// Two resistors for a gain: at the input, and back from the output.
fn for_gain(gain: f64) -> Option<[f64; 2]> {
    let inputs = (3..7).flat_map(|power| RESISTORS.map(|value| value * 10_f64.powi(power)));
    let pairs = inputs.map(|input| [input, resistor(gain * input)]);
    let error = |[input, back]: &[f64; 2]| cost(&[back / input / gain], &[*input, *back], 1e-9);
    pairs
        .filter(|pair| pair.iter().all(|value| is_usual(*value)))
        .min_by(|a, b| error(a).total_cmp(&error(b)))
}

/// A resistor and a capacitor for an integral.
fn for_integral(gain: f64) -> Option<[f64; 2]> {
    let pairs = capacitors().map(|capacitor| [resistor(1. / (gain * capacitor)), capacitor]);
    let error =
        |[input, capacitor]: &[f64; 2]| cost(&[gain * input * capacitor], &[*input], *capacitor);
    pairs
        .filter(|[input, _]| is_usual(*input))
        .min_by(|a, b| error(a).total_cmp(&error(b)))
}

/// A resistor and a capacitor at the input, and a resistor back.
fn for_derivative(gain: f64, filter: f64) -> Option<[f64; 3]> {
    let choices = capacitors().map(|capacitor| {
        let (input, back) = (resistor(filter / capacitor), resistor(gain / capacitor));
        [input, capacitor, back]
    });
    let error = |[input, capacitor, back]: &[f64; 3]| {
        let ratios = [back * capacitor / gain, input * capacitor / filter];
        cost(&ratios, &[*input, *back], *capacitor)
    };
    choices
        .filter(|[input, _, back]| is_usual(*input) && is_usual(*back))
        .min_by(|a, b| error(a).total_cmp(&error(b)))
}

/// Lines of a circuit file. Stages stand below each other, and names connect
/// them.
struct Circuit {
    lines: Vec<String>,
    supply: f64,
    top: i32,
}

/// What is between a name and the input of an amplifier.
enum Input {
    Resistor(f64),
    /// First a resistor, then a capacitor.
    Both(f64, f64),
}

enum Back {
    Resistor(f64),
    Capacitor(f64),
}

const LEFT: i32 = 160;
const AMPLIFIER: i32 = 448;
const RIGHT: i32 = 592;

impl Circuit {
    fn add(&mut self, line: String) {
        self.lines.push(line);
    }

    fn wire(&mut self, from: [i32; 2], to: [i32; 2]) {
        self.add(format!("w {} {} {} {} 0", from[0], from[1], to[0], to[1]));
    }

    fn part(&mut self, kind: &str, from: [i32; 2], to: [i32; 2], values: &str) {
        let ([x, y], [to_x, to_y]) = (from, to);
        self.add(format!("{kind} {x} {y} {to_x} {to_y} 0 {values}"));
    }

    fn name(&mut self, at: [i32; 2], towards: i32, name: &str) {
        let [x, y] = at;
        self.add(format!("207 {x} {y} {} {y} 4 {name}", x + towards));
    }

    /// An amplifier that turns the sum of its inputs around.
    fn inverting(&mut self, inputs: &[(&str, Input)], back: Back, output: &str) {
        let top = self.top;
        let minus = [AMPLIFIER, top + 48];
        let end = [RIGHT, top + 64];
        for (index, (name, input)) in inputs.iter().enumerate() {
            let y = top + 48 + 48 * index as i32;
            let start = [LEFT, y];
            let joined = [AMPLIFIER - 48, y];
            self.name(start, -48, name);
            match input {
                Input::Resistor(resistance) => {
                    self.part("r", start, joined, &resistance.to_string());
                }
                Input::Both(resistance, capacitance) => {
                    let middle = [LEFT + 112, y];
                    self.part("r", start, middle, &resistance.to_string());
                    self.part("c", middle, joined, &format!("{capacitance:.1e} 0"));
                }
            }
            if index > 0 {
                self.wire([joined[0], y - 48], joined);
            }
        }
        self.wire([AMPLIFIER - 48, minus[1]], minus);
        let (from, to) = ([AMPLIFIER, top], [RIGHT, top]);
        self.wire(minus, from);
        match back {
            Back::Resistor(resistance) => self.part("r", from, to, &resistance.to_string()),
            Back::Capacitor(capacitance) => {
                self.part("c", from, to, &format!("{capacitance:.1e} 0"))
            }
        }
        self.wire(to, end);
        self.amplifier(end);
        self.part("g", [AMPLIFIER, top + 80], [AMPLIFIER, top + 112], "");
        self.name(end, 48, output);
        self.top += 112 + 48 * inputs.len() as i32;
    }

    /// The plus input is below the minus input.
    fn amplifier(&mut self, [x, y]: [i32; 2]) {
        let supply = self.supply;
        self.part(
            "a",
            [AMPLIFIER, y],
            [x, y],
            &format!("{supply} -{supply} 1000000"),
        );
    }

    /// The first name minus the second one.
    fn difference(&mut self, [plus, minus]: [&str; 2], output: &str) {
        let top = self.top;
        let end = [RIGHT, top + 64];
        let usual = USUAL.to_string();
        self.name([LEFT, top + 48], -48, minus);
        self.name([LEFT, top + 80], -48, plus);
        self.part("r", [LEFT, top + 48], [AMPLIFIER, top + 48], &usual);
        self.part("r", [LEFT, top + 80], [AMPLIFIER, top + 80], &usual);
        self.part("r", [AMPLIFIER, top + 80], [AMPLIFIER, top + 160], &usual);
        self.part("g", [AMPLIFIER, top + 160], [AMPLIFIER, top + 192], "");
        self.wire([AMPLIFIER, top + 48], [AMPLIFIER, top]);
        self.part("r", [AMPLIFIER, top], [RIGHT, top], &usual);
        self.wire([RIGHT, top], end);
        self.amplifier(end);
        self.name(end, 48, output);
        self.top += 256;
    }
}

const TOO_FAR: &str = "No common parts give these gains. Change how many volts stand for one unit.";

pub fn export(design: &Design, request: &ExportRequest) -> Result<Exported> {
    let controller = &design.controller;
    let sensor = request.option("sensor", 1.)?;
    let supply = request.option("supply", 12.)?;
    // The amplifiers can reach the largest output with some room.
    let needed = design.largest_output()? / (supply * 0.8);
    let suggested = (0..7)
        .map(|power| 10_f64.powi(-power))
        .find(|volts| volts * needed <= 1.);
    let actuator = request.option("actuator", suggested.unwrap_or(1.))?;
    let scale = actuator / sensor;
    let gains = [
        controller.proportional,
        controller.integral,
        controller.derivative,
    ];
    let is_reversed = gains.iter().any(|gain| *gain < 0.);
    let [proportional, integral, derivative] = gains.map(|gain| gain.abs() * scale);
    let mut circuit = Circuit {
        lines: Vec::new(),
        supply,
        top: 64,
    };
    let filter = controller.filter;
    let duration = design.shown_duration();
    let step = (filter.min(duration / 500.) / 20.).clamp(1e-7, 1e-3);
    // Simulated time runs about as fast as real time.
    circuit.add(format!("$ 1 {step} 10.20027730826997 50 5 50 5e-11"));
    let wanted = design.test.reference * sensor;
    let turns = 1. / duration;
    let half = wanted / 2.;
    circuit.part(
        "R",
        [LEFT, 0],
        [LEFT - 48, 0],
        &format!("2 {turns} {half} {half} 0 0.5"),
    );
    circuit.name([LEFT, 0], 48, "wanted");
    circuit.part("R", [LEFT + 288, 0], [LEFT + 240, 0], "0 40 0 0 0 0.5");
    circuit.name([LEFT + 288, 0], 48, "measured");
    let names = if is_reversed {
        ["measured", "wanted"]
    } else {
        ["wanted", "measured"]
    };
    circuit.difference(names, "error");

    let mut notes = Vec::new();
    let mut parts = Vec::new();
    let mut note = |name: &str, wanted: f64, real: f64| {
        let away = (real / wanted - 1.) * 100.;
        notes.push(format!(
            "{name}: {} with common parts ({away:+.1}%).",
            rounded(real / scale)
        ));
    };
    if proportional > 0. {
        let [input, back] = for_gain(proportional).ok_or(TOO_FAR)?;
        note("Proportional", proportional, back / input);
        circuit.inverting(
            &[("error", Input::Resistor(input))],
            Back::Resistor(back),
            "p",
        );
        parts.push(("p", Input::Resistor(USUAL)));
    }
    if integral > 0. {
        let [input, capacitor] = for_integral(integral).ok_or(TOO_FAR)?;
        note("Integral", integral, 1. / (input * capacitor));
        circuit.inverting(
            &[("error", Input::Resistor(input))],
            Back::Capacitor(capacitor),
            "i",
        );
        parts.push(("i", Input::Resistor(USUAL)));
    }
    if derivative > 0. {
        let [input, capacitor, back] = for_derivative(derivative, filter).ok_or(TOO_FAR)?;
        note("Derivative", derivative, back * capacitor);
        // The derivative of the output counts against the wanted value, like
        // the error does, so the amplifiers need its opposite.
        let source = match (controller.is_derivative_on_measurement, is_reversed) {
            (false, _) => "error",
            (true, true) => "measured",
            (true, false) => {
                let input = [("measured", Input::Resistor(USUAL))];
                circuit.inverting(&input, Back::Resistor(USUAL), "minus");
                "minus"
            }
        };
        circuit.inverting(
            &[(source, Input::Both(input, capacitor))],
            Back::Resistor(back),
            "d",
        );
        parts.push(("d", Input::Resistor(USUAL)));
    }
    circuit.inverting(&parts, Back::Resistor(USUAL), "output");

    let limits = [design.limits.lowest, design.limits.highest];
    let largest = limits
        .iter()
        .flatten()
        .fold(0_f64, |most, it| most.max(it.abs()))
        * actuator;
    if design.has_limits() {
        notes.push(format!(
            "The output is limited by the supply of ±{} V, not by the limits of the controller.",
            rounded(supply)
        ));
    }
    if largest > supply {
        notes.push("The supply is too small for the limits of the controller.".into());
    }
    notes.push("Two sources stand in for the wanted and the measured value. Connect a sensor and an actuator with its driver instead.".into());
    if integral > 0. {
        notes.push("The integral keeps growing while the output is at its limit. The simulated controller stops it there.".into());
    }
    let option = |id, name, value: f64| ExportOption {
        id,
        name,
        text: rounded(value),
    };
    Ok(Exported {
        files: vec![ExportedFile {
            name: format!("{}.circuit", request.name),
            text: circuit.lines.join("\n") + "\n",
        }],
        notes,
        options: vec![
            option("sensor", "Volts per Unit of the Plant's Output", sensor),
            option(
                "actuator",
                "Volts per Unit of the Controller's Output",
                actuator,
            ),
            option("supply", "Supply (±V)", supply),
        ],
    })
}
