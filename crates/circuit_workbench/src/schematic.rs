//! Turns a simulated circuit into a plan for a KiCad schematic. Nothing here
//! writes anything, so that a person can look at the plan first.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use gpui::SharedString;
use serde::Deserialize;

/// A position on a sheet, in nanometres.
pub type Position = [i64; 2];

/// KiCad connects pins and wires on a grid of 50 mils. Half of a cell of the
/// circuit's grid becomes one step of it.
const GRID: i64 = 1_270_000;
const CIRCUIT_GRID: i64 = 8;
/// The middle of an A4 sheet.
const SHEET_MIDDLE: Position = [148_590_000, 105_410_000];
/// How far a symbol may be from the middle of its connections, in grid steps.
const PLACEMENT_RANGE: i64 = 4;

/// The power symbols of KiCad for the supplies that are usual in a circuit.
const SUPPLIES: [&str; 12] = [
    "+1V8", "+2V5", "+3V3", "+5V", "+9V", "+12V", "+15V", "+24V", "-5V", "-9V", "-12V", "-15V",
];

/// A part of the simulator's `netlist` reply.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CircuitPart {
    kind: String,
    name: SharedString,
    /// Tells variants of one kind apart, such as NPN and PNP.
    detail: String,
    start: [i64; 2],
    end: [i64; 2],
    values: Vec<CircuitValue>,
    pins: Vec<CircuitPin>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct CircuitValue {
    name: String,
    value: f64,
    text: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct CircuitPin {
    position: [i64; 2],
}

#[derive(Debug, PartialEq)]
pub struct Plan {
    pub symbols: Vec<PlacedSymbol>,
    pub power: Vec<PowerSymbol>,
    pub wires: Vec<[Position; 2]>,
    pub labels: Vec<NetLabel>,
    pub left_out: Vec<LeftOut>,
}

#[derive(Debug, PartialEq)]
pub struct PlacedSymbol {
    pub library_id: &'static str,
    pub name: SharedString,
    pub reference: String,
    pub value: Option<String>,
    pub at: Position,
    pub orientation: Orientation,
    /// The numbers of the pins and the nets that they belong to.
    pub pins: Vec<(&'static str, usize)>,
}

#[derive(Debug, PartialEq)]
pub struct PowerSymbol {
    pub name: SharedString,
    pub at: Position,
    pub angle: i64,
}

#[derive(Debug, PartialEq)]
pub struct NetLabel {
    pub text: SharedString,
    pub at: Position,
}

#[derive(Debug, PartialEq)]
pub struct LeftOut {
    pub name: SharedString,
    pub reason: SharedString,
}

/// Kelvin turns a symbol counterclockwise first, and then mirrors it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Orientation {
    pub angle: i64,
    /// Whether the symbol is mirrored from left to right.
    pub is_mirrored: bool,
}

impl Orientation {
    fn all() -> impl Iterator<Item = Self> {
        [false, true].into_iter().flat_map(|is_mirrored| {
            [0, 90, 180, 270]
                .into_iter()
                .map(move |angle| Self { angle, is_mirrored })
        })
    }

    fn apply(self, [x, y]: Position) -> Position {
        let [x, y] = match self.angle {
            90 => [y, -x],
            180 => [-x, -y],
            270 => [-y, x],
            _ => [x, y],
        };
        [if self.is_mirrored { -x } else { x }, y]
    }
}

/// A KiCad symbol that stands for a kind of part. The pins are in the order of
/// the part's connections, with their numbers and their places in grid steps.
struct Symbol {
    library_id: &'static str,
    prefix: &'static str,
    has_value: bool,
    pins: &'static [(&'static str, [i64; 2])],
    /// Pins for a supply, which the simulated part does not have.
    supply_pins: &'static [(&'static str, [i64; 2])],
}

const VERTICAL: &[(&str, [i64; 2])] = &[("1", [0, -3]), ("2", [0, 3])];
const HORIZONTAL: &[(&str, [i64; 2])] = &[("1", [-3, 0]), ("2", [3, 0])];
const DIODE: &[(&str, [i64; 2])] = &[("2", [3, 0]), ("1", [-3, 0])];
const SWITCH: &[(&str, [i64; 2])] = &[("1", [-4, 0]), ("2", [4, 0])];
const BIPOLAR: &[(&str, [i64; 2])] = &[("B", [-4, 0]), ("C", [2, -4]), ("E", [2, 4])];
const MOSFET: &[(&str, [i64; 2])] = &[("G", [-4, 0]), ("S", [2, 4]), ("D", [2, -4])];
const JFET: &[(&str, [i64; 2])] = &[("2", [-4, 0]), ("3", [2, 4]), ("1", [2, -4])];

fn symbol_for(part: &CircuitPart) -> Option<Symbol> {
    let is_pnp = part.detail.contains("PNP");
    let is_p_channel = part.detail.contains("p-");
    let is_momentary = part
        .values
        .iter()
        .any(|value| value.name == "Momentary Switch" && value.value != 0.);
    let (library_id, prefix, has_value, pins) = match part.kind.as_str() {
        "Resistor" => ("Device:R", "R", true, VERTICAL),
        "Capacitor" => ("Device:C", "C", true, VERTICAL),
        "PolarCapacitor" => ("Device:C_Polarized", "C", true, VERTICAL),
        "Inductor" => ("Device:L", "L", true, VERTICAL),
        "Pot" => (
            "Device:R_Potentiometer",
            "RV",
            true,
            &[("1", [0, -3]), ("3", [0, 3]), ("2", [3, 0])][..],
        ),
        "Diode" => ("Device:D", "D", false, DIODE),
        "Zener" => ("Device:D_Zener", "D", false, DIODE),
        "Led" => ("Device:LED", "D", false, DIODE),
        "Varactor" => ("Device:D_Capacitance", "D", false, DIODE),
        "TunnelDiode" => ("Device:D_Tunnel", "D", false, DIODE),
        "Transistor" if is_pnp => ("Device:Q_PNP", "Q", false, BIPOLAR),
        "Transistor" => ("Device:Q_NPN", "Q", false, BIPOLAR),
        "DarlingtonElm" if is_pnp => ("Device:Q_PNP_Darlington", "Q", false, BIPOLAR),
        "DarlingtonElm" => ("Device:Q_NPN_Darlington", "Q", false, BIPOLAR),
        "Mosfet" if is_p_channel => ("Device:Q_PMOS", "Q", false, MOSFET),
        "Mosfet" => ("Device:Q_NMOS", "Q", false, MOSFET),
        "Jfet" if is_p_channel => ("Device:Q_PJFET_DGS", "Q", false, JFET),
        "Jfet" => ("Device:Q_NJFET_DGS", "Q", false, JFET),
        "Scr" => (
            "Device:Q_SCR_KAG",
            "Q",
            false,
            &[("2", [0, -3]), ("1", [0, 3]), ("3", [-3, 2])][..],
        ),
        "Switch" if is_momentary => ("Switch:SW_Push", "SW", false, SWITCH),
        "Switch" => ("Switch:SW_SPST", "SW", false, SWITCH),
        "Switch2" => (
            "Switch:SW_SPDT",
            "SW",
            false,
            &[("2", [-4, 0]), ("1", [4, -2]), ("3", [4, 2])][..],
        ),
        "OpAmp" | "OpAmpSwap" => (
            OP_AMP,
            "U",
            false,
            &[("2", [-6, 2]), ("1", [-6, -2]), ("5", [6, 0])][..],
        ),
        "Transformer" => (
            "Device:Transformer_1P_1S",
            "T",
            false,
            &[
                ("1", [-8, -4]),
                ("4", [8, -4]),
                ("2", [-8, 4]),
                ("3", [8, 4]),
            ][..],
        ),
        "Lamp" => (
            "Device:Lamp",
            "LA",
            false,
            &[("2", [0, -4]), ("1", [0, 4])][..],
        ),
        "Fuse" => ("Device:Fuse", "F", false, VERTICAL),
        "Crystal" => ("Device:Crystal", "Y", false, HORIZONTAL),
        "Ldr" => ("Device:R_Photo", "R", false, VERTICAL),
        "ThermistorNtc" => ("Device:Thermistor_NTC", "TH", true, VERTICAL),
        "SparkGap" => ("Device:SparkGap", "E", false, SWITCH),
        "Memristor" => ("Device:Memristor", "MR", false, VERTICAL),
        "DcMotor" => (
            "Motor:Motor_DC",
            "M",
            false,
            &[("1", [0, -4]), ("2", [0, 6])][..],
        ),
        _ => return None,
    };
    let supply_pins = match part.kind.as_str() {
        "OpAmp" | "OpAmpSwap" => &[("3", [-2, -6]), ("4", [-2, 6])][..],
        _ => &[],
    };
    (pins.len() == part.pins.len()).then_some(Symbol {
        library_id,
        prefix,
        has_value,
        pins,
        supply_pins,
    })
}

/// A connection without resistance. An ammeter is one, too: without it the
/// circuit would be open.
fn is_wire(part: &CircuitPart) -> bool {
    matches!(part.kind.as_str(), "Wire" | "RoutedWire" | "Ammeter") && part.pins.len() == 2
}

/// The name of a supply with a constant voltage, such as `+3V3`.
fn supply_name(part: &CircuitPart) -> Option<SharedString> {
    let value = |name: &str| {
        let value = part.values.iter().find(|value| value.name == name);
        value.map(|value| value.value)
    };
    if part.kind != "Rail" || value("Waveform") != Some(0.) {
        return None;
    }
    let volts = value("Voltage")? + value("DC Offset (V)").unwrap_or_default();
    let sign = if volts < 0. { '-' } else { '+' };
    let text = format!("{}", (volts.abs() * 1000.).round() / 1000.);
    let text = match text.split_once('.') {
        Some((whole, rest)) => format!("{sign}{whole}V{rest}"),
        None => format!("{sign}{text}V"),
    };
    Some(text.into())
}

/// Which connections of a circuit are one net.
#[derive(Default)]
struct Nets {
    numbers: HashMap<[i64; 2], usize>,
    named: HashMap<SharedString, usize>,
    parents: Vec<usize>,
}

impl Nets {
    fn add(&mut self) -> usize {
        self.parents.push(self.parents.len());
        self.parents.len() - 1
    }

    fn root(&self, mut net: usize) -> usize {
        while self.parents[net] != net {
            net = self.parents[net];
        }
        net
    }

    fn join(&mut self, one: usize, other: usize) {
        let (one, other) = (self.root(one), self.root(other));
        self.parents[one] = other;
    }

    fn number(&mut self, position: [i64; 2]) -> usize {
        if let Some(number) = self.numbers.get(&position) {
            return *number;
        }
        let number = self.add();
        self.numbers.insert(position, number);
        number
    }

    /// Connections with the same name belong together, wherever they are.
    fn name(&mut self, position: [i64; 2], name: SharedString) {
        let net = self.number(position);
        match self.named.get(&name) {
            Some(named) => self.join(net, *named),
            None => {
                self.named.insert(name, net);
            }
        }
    }

    fn at(&self, position: [i64; 2]) -> usize {
        let number = self.numbers.get(&position);
        number.map_or(usize::MAX, |number| self.root(*number))
    }
}

/// A name that stands at a place of the sheet.
#[derive(Clone)]
struct Marker {
    name: SharedString,
    is_power: bool,
    at: Position,
    angle: i64,
    net: usize,
}

const GROUND: &str = "GND";
const OP_AMP: &str = "Simulation_SPICE:OPAMP";

/// The angle of a ground symbol, which points down by itself.
fn ground_angle([x, y]: [i64; 2]) -> i64 {
    if y.abs() >= x.abs() {
        if y < 0 { 180 } else { 0 }
    } else if x > 0 {
        90
    } else {
        270
    }
}

pub fn plan(parts: &[CircuitPart]) -> Plan {
    let mut nets = Nets::default();
    for part in parts {
        let numbers: Vec<_> = part
            .pins
            .iter()
            .map(|pin| nets.number(pin.position))
            .collect();
        if let ([one, other], true) = (numbers.as_slice(), is_wire(part)) {
            nets.join(*one, *other);
        }
    }
    let mut named = Vec::new();
    for part in parts {
        let Some(pin) = part.pins.first() else {
            continue;
        };
        let name = match part.kind.as_str() {
            "Ground" => Some((GROUND.into(), true)),
            "LabeledNode" => part
                .values
                .iter()
                .find(|value| value.name == "Text" && !value.text.is_empty())
                .map(|value| (value.text.clone().into(), false)),
            _ => supply_name(part).map(|name| {
                let is_power = SUPPLIES.contains(&name.as_ref());
                (name, is_power)
            }),
        };
        if let Some((name, is_power)) = name {
            nets.name(pin.position, SharedString::clone(&name));
            named.push((part, pin.position, name, is_power));
        }
    }

    let symbols: Vec<_> = parts
        .iter()
        .filter_map(|part| Some((part, symbol_for(part)?)))
        .collect();
    let scale = sheet_scale(&symbols);
    let on_sheet =
        |[x, y]: [i64; 2]| [x, y].map(|side| side * GRID / CIRCUIT_GRID * scale / 100 * 100);

    let mut markers: Vec<_> = named
        .iter()
        .map(|(part, position, name, is_power)| {
            let toward = [0, 1].map(|side| part.end[side] - part.start[side]);
            Marker {
                name: name.clone(),
                is_power: *is_power,
                at: on_sheet(*position),
                // A supply points up by itself.
                angle: match (part.kind.as_str(), is_power) {
                    ("Ground", _) => ground_angle(toward),
                    (_, true) => ground_angle(toward.map(|side| -side)),
                    _ => 0,
                },
                net: nets.at(*position),
            }
        })
        .collect();
    let mut names: BTreeMap<usize, (SharedString, bool)> = BTreeMap::new();
    for marker in &markers {
        let name = (marker.name.clone(), marker.is_power);
        let known = names.entry(marker.net).or_insert_with(|| name.clone());
        // The name of a power symbol is the one that KiCad gives the net.
        if marker.is_power && !known.1 {
            *known = name;
        }
    }

    // All connections of parts, which wires of other nets must not touch.
    let posts: Vec<_> = parts
        .iter()
        .flat_map(|part| &part.pins)
        .map(|pin| (on_sheet(pin.position), nets.at(pin.position)))
        .collect();
    let drawn: Vec<_> = parts
        .iter()
        .filter(|part| is_wire(part))
        .filter_map(|part| {
            let [from, to] = part.pins.as_slice() else {
                return None;
            };
            let ends = [from, to].map(|pin| on_sheet(pin.position));
            (ends[0] != ends[1]).then(|| (ends, nets.at(from.position)))
        })
        .collect();

    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut placed = Vec::new();
    let mut connections = Vec::new();
    let mut bodies = Vec::new();
    let mut occupied = posts;
    for (part, symbol) in &symbols {
        let targets: Vec<_> = part
            .pins
            .iter()
            .map(|pin| (on_sheet(pin.position), nets.at(pin.position)))
            .collect();
        let (at, orientation) = placement(symbol, &targets, &occupied, &drawn, &bodies);
        bodies.push(body(symbol, at, orientation));
        for ((_, pin), (post, net)) in symbol.pins.iter().zip(&targets) {
            let pin = pin_position(*pin, at, orientation);
            connections.push((pin, *post, *net));
            occupied.push((pin, *net));
        }
        let mut pins: Vec<_> = symbol
            .pins
            .iter()
            .zip(&targets)
            .map(|((number, _), (_, net))| (*number, *net))
            .collect();
        for (number, pin) in symbol.supply_pins {
            let net = nets.add();
            occupied.push((pin_position(*pin, at, orientation), net));
            pins.push((*number, net));
        }
        let count = counts.entry(symbol.prefix).or_default();
        *count += 1;
        let value = part.values.first().filter(|_| symbol.has_value);
        placed.push(PlacedSymbol {
            library_id: symbol.library_id,
            name: part.name.clone(),
            reference: format!("{}{count}", symbol.prefix),
            // KiCad and most lists of parts write micro as u.
            value: value.map(|value| value.text.replace(['μ', 'µ'], "u")),
            at,
            orientation,
            pins,
        });
    }

    let mut wires: Vec<([Position; 2], usize)> = Vec::new();
    for (ends, net) in drawn {
        if is_free(&ends, net, &occupied, &wires) {
            wires.push((ends, net));
        }
    }
    for (pin, post, net) in &connections {
        let ([x1, y1], [x2, y2]) = (*pin, *post);
        let route = [[x2, y1], [x1, y2]].into_iter().find_map(|corner| {
            let route: Vec<_> = [[*pin, corner], [corner, *post]]
                .into_iter()
                .filter(|[from, to]| from != to)
                .collect();
            let is_free = route
                .iter()
                .all(|ends| is_free(ends, *net, &occupied, &wires));
            is_free.then_some(route)
        });
        // Without a free way, names connect the pin further down.
        wires.extend(route.into_iter().flatten().map(|ends| (ends, *net)));
    }

    let used: BTreeSet<_> = connections.iter().map(|(_, _, net)| *net).collect();
    let mut left_out = Vec::new();
    let mut taken: BTreeSet<_> = names.values().map(|(name, _)| name.clone()).collect();
    let mut kinds: HashMap<&str, usize> = HashMap::new();
    let mut meeting_points = Vec::new();
    for symbol in &placed {
        if symbol.library_id == OP_AMP {
            left_out.push(LeftOut {
                name: format!("Supply of {}", symbol.reference).into(),
                reason: "its V+ and V- pins are not connected yet".into(),
            });
        }
    }
    for part in parts {
        let is_drawn = is_wire(part) && part.kind != "Ammeter";
        let is_name = matches!(part.kind.as_str(), "Ground" | "LabeledNode");
        if is_drawn || is_name || symbol_for(part).is_some() {
            continue;
        }
        if let Some(name) = supply_name(part) {
            left_out.push(LeftOut {
                name: part.name.clone(),
                reason: format!("becomes the supply {name}").into(),
            });
            continue;
        }
        if part.kind == "Ammeter" {
            left_out.push(LeftOut {
                name: part.name.clone(),
                reason: "only measures; a wire takes its place".into(),
            });
            continue;
        }
        let (prefix, purpose) = match part.kind.as_str() {
            "Voltage" => ("V", "only for the simulation"),
            "Current" => ("I", "only for the simulation"),
            "Rail" | "VarRail" | "Clock" | "LogicInput" => ("IN", "only for the simulation"),
            "Output" | "LogicOutput" => ("OUT", "only measures"),
            "Probe" | "OhmMeter" | "TestPoint" => ("TP", "only measures"),
            _ if part.pins.is_empty() => ("", "is only a note"),
            _ => ("X", "has no matching symbol yet"),
        };
        let count = kinds.entry(prefix).or_default();
        *count += 1;
        let mut ends = Vec::new();
        for (index, pin) in part.pins.iter().enumerate() {
            let net = nets.at(pin.position);
            if !used.contains(&net) {
                continue;
            }
            let (name, _) = names.entry(net).or_insert_with(|| {
                let end = match (part.pins.len(), prefix) {
                    (1, _) => String::new(),
                    // The second connection of a source is the positive one.
                    (2, "V" | "I") => ["-", "+"][index].to_owned(),
                    _ => format!("_{}", index + 1),
                };
                (free_name(format!("{prefix}{count}{end}"), &taken), false)
            });
            taken.insert(name.clone());
            ends.push(name.clone());
            meeting_points.push((on_sheet(pin.position), net));
        }
        ends.dedup();
        let reason = if ends.is_empty() {
            purpose.to_owned()
        } else {
            format!("{purpose}; it was at {}", ends.join(" and "))
        };
        left_out.push(LeftOut {
            name: part.name.clone(),
            reason: reason.into(),
        });
    }

    // Pieces of a net that no wire joins are joined by their names.
    let mut kept_wires = Vec::new();
    let mut kept_markers = Vec::new();
    for net in used {
        let pins: Vec<_> = connections
            .iter()
            .filter(|connection| connection.2 == net)
            .map(|connection| connection.0)
            .collect();
        let of_net = wires.iter().filter(|(_, other)| *other == net);
        let of_net: Vec<_> = of_net.map(|(ends, _)| *ends).collect();
        let pieces = pieces(&pins, &of_net);
        if pieces.len() > 1 && !names.contains_key(&net) {
            let number = (1..).find(|number| !taken.contains(format!("N{number}").as_str()));
            let name = SharedString::from(format!("N{}", number.unwrap_or_default()));
            taken.insert(name.clone());
            names.insert(net, (name, false));
        }
        for piece in pieces {
            let is_in_piece = |at: Position| {
                piece.pins.contains(&at) || piece.wires.iter().any(|ends| is_on(at, ends))
            };
            let before = kept_markers.len();
            kept_markers.extend(
                markers
                    .iter()
                    .filter(|marker| marker.net == net && is_in_piece(marker.at))
                    .cloned(),
            );
            if let (Some((name, is_power)), true) = (names.get(&net), kept_markers.len() == before)
            {
                let meeting_point = meeting_points
                    .iter()
                    .find(|(at, other)| *other == net && is_in_piece(*at));
                let at = meeting_point.map_or(piece.pins[0], |(at, _)| *at);
                kept_markers.push(Marker {
                    name: name.clone(),
                    is_power: *is_power,
                    at,
                    angle: 0,
                    net,
                });
            }
            let mut ends = piece.pins;
            ends.extend(kept_markers[before..].iter().map(|marker| marker.at));
            kept_wires.extend(without_loose_ends(piece.wires, &ends));
        }
    }
    markers = kept_markers;

    let mut plan = Plan {
        symbols: placed,
        power: Vec::new(),
        wires: kept_wires,
        labels: Vec::new(),
        left_out,
    };
    for marker in markers {
        let Marker {
            name, at, angle, ..
        } = marker;
        if marker.is_power {
            plan.power.push(PowerSymbol { name, at, angle });
        } else {
            plan.labels.push(NetLabel { text: name, at });
        }
    }
    plan.center();
    plan
}

fn free_name(name: String, taken: &BTreeSet<SharedString>) -> SharedString {
    let mut free = name.clone();
    let mut number = 2;
    while taken.contains(free.as_str()) {
        free = format!("{name}_{number}");
        number += 1;
    }
    free.into()
}

/// Shortens wires to what is connected. Wires to parts that are left out would
/// end nowhere.
fn without_loose_ends(mut wires: Vec<[Position; 2]>, points: &[Position]) -> Vec<[Position; 2]> {
    loop {
        let before = wires.clone();
        for index in (0..wires.len()).rev() {
            let wire = wires.remove(index);
            let mut connected: Vec<_> = points
                .iter()
                .chain(wires.iter().flatten())
                .copied()
                .filter(|point| is_on(*point, &wire))
                .collect();
            connected.extend(
                wire.into_iter()
                    .filter(|end| wires.iter().any(|other| is_on(*end, other))),
            );
            // The points are on one line, so their order is the order along it.
            let ends = connected.iter().min().zip(connected.iter().max());
            if let Some((from, to)) = ends
                && from != to
                && !wires.contains(&[*from, *to])
            {
                wires.insert(index, [*from, *to]);
            }
        }
        if wires == before {
            return wires;
        }
    }
}

/// Twice as large if a symbol would not fit between its connections.
fn sheet_scale(symbols: &[(&CircuitPart, Symbol)]) -> i64 {
    let length = |[x1, y1]: [i64; 2], [x2, y2]: [i64; 2]| (x1 - x2).abs().max((y1 - y2).abs());
    let is_tight = symbols.iter().any(|(part, symbol)| {
        let pins: Vec<_> = part.pins.iter().zip(symbol.pins).collect();
        pins.iter().enumerate().any(|(index, (from, (_, one)))| {
            pins[..index].iter().any(|(to, (_, other))| {
                length(from.position, to.position) < length(*one, *other) * CIRCUIT_GRID
            })
        })
    });
    if is_tight { 2 } else { 1 }
}

fn pin_position(pin: [i64; 2], at: Position, orientation: Orientation) -> Position {
    let [x, y] = orientation.apply(pin);
    [at[0] + x * GRID, at[1] + y * GRID]
}

/// The corners of what a symbol covers, without the ends of its pins.
fn body(symbol: &Symbol, at: Position, orientation: Orientation) -> [Position; 2] {
    let pins = symbol.pins.iter().chain(symbol.supply_pins);
    let pins: Vec<_> = pins
        .map(|(_, pin)| pin_position(*pin, at, orientation))
        .collect();
    let sides = [0, 1].map(|side| {
        let from = pins.iter().map(|pin| pin[side]).min().unwrap_or(at[side]);
        let to = pins.iter().map(|pin| pin[side]).max().unwrap_or(at[side]);
        let middle = (from + to) / 2;
        let half = ((to - from) / 2 - GRID).max(GRID);
        [middle - half, middle + half]
    });
    [sides.map(|side| side[0]), sides.map(|side| side[1])]
}

/// Finds where the pins of a symbol are closest to its connections.
fn placement(
    symbol: &Symbol,
    targets: &[(Position, usize)],
    occupied: &[(Position, usize)],
    drawn: &[([Position; 2], usize)],
    bodies: &[[Position; 2]],
) -> (Position, Orientation) {
    let count = targets.len().max(1) as i64;
    let middle = [0, 1].map(|side| {
        let sum: i64 = targets.iter().map(|(target, _)| target[side]).sum();
        (sum / count + GRID / 2).div_euclid(GRID) * GRID
    });
    let is_taken = |pin: Position, net: Option<usize>| {
        occupied
            .iter()
            .any(|(at, other)| Some(*other) != net && *at == pin)
            || drawn
                .iter()
                .any(|(ends, other)| Some(*other) != net && is_on(pin, ends))
    };
    let mut best: Option<((i64, i64), Position, Orientation)> = None;
    for orientation in Orientation::all() {
        for across in -PLACEMENT_RANGE..=PLACEMENT_RANGE {
            for down in -PLACEMENT_RANGE..=PLACEMENT_RANGE {
                let at = [middle[0] + across * GRID, middle[1] + down * GRID];
                let mut cost = 0;
                for ((_, pin), (target, net)) in symbol.pins.iter().zip(targets) {
                    let pin = pin_position(*pin, at, orientation);
                    let away = [0, 1].map(|side| (pin[side] - target[side]).abs());
                    cost += away[0] + away[1];
                    if away[0] > 0 && away[1] > 0 {
                        cost += 4 * GRID;
                    }
                    if is_taken(pin, Some(*net)) {
                        cost += 100 * GRID;
                    }
                }
                for (_, pin) in symbol.supply_pins {
                    if is_taken(pin_position(*pin, at, orientation), None) {
                        cost += 100 * GRID;
                    }
                }
                let [from, to] = body(symbol, at, orientation);
                let covers = |[other_from, other_to]: &[Position; 2]| {
                    [0, 1]
                        .into_iter()
                        .all(|side| from[side] < other_to[side] && other_from[side] < to[side])
                };
                cost += 20 * GRID * bodies.iter().filter(|other| covers(other)).count() as i64;
                let cost = (cost, across.abs() + down.abs());
                if best.is_none_or(|(least, ..)| cost < least) {
                    best = Some((cost, at, orientation));
                }
            }
        }
    }
    let upright = Orientation {
        angle: 0,
        is_mirrored: false,
    };
    best.map_or((middle, upright), |(_, at, orientation)| (at, orientation))
}

fn is_on([x, y]: Position, [[x1, y1], [x2, y2]]: &[Position; 2]) -> bool {
    let across = i128::from(x2 - x1) * i128::from(y - y1);
    let down = i128::from(y2 - y1) * i128::from(x - x1);
    across == down
        && (*x1.min(x2)..=*x1.max(x2)).contains(&x)
        && (*y1.min(y2)..=*y1.max(y2)).contains(&y)
}

/// Wires may cross, but KiCad connects them where one of them ends.
fn do_touch(one: &[Position; 2], other: &[Position; 2]) -> bool {
    one.iter().any(|end| is_on(*end, other)) || other.iter().any(|end| is_on(*end, one))
}

fn is_free(
    ends: &[Position; 2],
    net: usize,
    points: &[(Position, usize)],
    wires: &[([Position; 2], usize)],
) -> bool {
    !points
        .iter()
        .any(|(point, other)| *other != net && is_on(*point, ends))
        && !wires
            .iter()
            .any(|(wire, other)| *other != net && do_touch(wire, ends))
}

/// Pins and wires that are connected with each other on the sheet.
#[derive(Default)]
struct Piece {
    pins: Vec<Position>,
    wires: Vec<[Position; 2]>,
}

/// Only the pieces that have a pin, because the rest led to parts that are left
/// out.
fn pieces(pins: &[Position], wires: &[[Position; 2]]) -> Vec<Piece> {
    let mut pins: Vec<_> = pins.to_vec();
    let mut wires: Vec<_> = wires.to_vec();
    let mut pieces = Vec::new();
    while let Some(first) = pins.pop() {
        let mut piece = Piece {
            pins: vec![first],
            wires: Vec::new(),
        };
        loop {
            let size = piece.pins.len() + piece.wires.len();
            for wire in std::mem::take(&mut wires) {
                let is_joined = piece.pins.iter().any(|pin| is_on(*pin, &wire))
                    || piece.wires.iter().any(|other| do_touch(other, &wire));
                if is_joined {
                    piece.wires.push(wire);
                } else {
                    wires.push(wire);
                }
            }
            for pin in std::mem::take(&mut pins) {
                let is_joined =
                    piece.pins.contains(&pin) || piece.wires.iter().any(|wire| is_on(pin, wire));
                if is_joined {
                    piece.pins.push(pin);
                } else {
                    pins.push(pin);
                }
            }
            if piece.pins.len() + piece.wires.len() == size {
                break;
            }
        }
        pieces.push(piece);
    }
    pieces
}

impl Plan {
    fn positions(&mut self) -> impl Iterator<Item = &mut Position> {
        let symbols = self.symbols.iter_mut().map(|symbol| &mut symbol.at);
        let power = self.power.iter_mut().map(|symbol| &mut symbol.at);
        let labels = self.labels.iter_mut().map(|label| &mut label.at);
        let wires = self.wires.iter_mut().flatten();
        symbols.chain(power).chain(labels).chain(wires)
    }

    fn center(&mut self) {
        let offset = [0, 1].map(|side| {
            let all: Vec<_> = self.positions().map(|position| position[side]).collect();
            let (least, most) = (all.iter().min(), all.iter().max());
            let middle = least
                .zip(most)
                .map_or(0, |(least, most)| (least + most) / 2);
            (SHEET_MIDDLE[side] - middle).div_euclid(2 * GRID) * 2 * GRID
        });
        for position in self.positions() {
            *position = [position[0] + offset[0], position[1] + offset[1]];
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn part(kind: &str, pins: &[[i64; 2]], values: serde_json::Value) -> CircuitPart {
        let pins: Vec<_> = pins.iter().map(|pin| json!({ "position": pin })).collect();
        let end = [0, 32];
        serde_json::from_value(json!({
            "kind": kind, "name": kind, "detail": "", "start": [0, 0], "end": end,
            "values": values, "pins": pins,
        }))
        .unwrap()
    }

    fn resistor(pins: &[[i64; 2]]) -> CircuitPart {
        let value = json!([{ "name": "Resistance (ohms)", "value": 1e-6, "text": "1μ" }]);
        part("Resistor", pins, value)
    }

    #[test]
    fn test_a_source_leaves_its_names_behind() {
        let plan = plan(&[
            part("Voltage", &[[0, 64], [0, 0]], json!([])),
            resistor(&[[0, 0], [64, 0]]),
            part("Wire", &[[64, 0], [64, 64]], json!([])),
            part("Wire", &[[64, 64], [0, 64]], json!([])),
            part("Ground", &[[0, 64]], json!([])),
        ]);
        let [symbol] = plan.symbols.as_slice() else {
            panic!("{plan:?}");
        };
        assert_eq!(symbol.reference, "R1");
        assert_eq!(symbol.value.as_deref(), Some("1u"));
        let labels: Vec<_> = plan
            .labels
            .iter()
            .map(|label| label.text.as_ref())
            .collect();
        assert_eq!(labels, ["V1+"]);
        assert_eq!(plan.power.len(), 1);
        assert_eq!(plan.power[0].name, "GND");
        assert_eq!(
            plan.left_out,
            [LeftOut {
                name: "Voltage".into(),
                reason: "only for the simulation; it was at GND and V1+".into(),
            }]
        );
        // The symbol is between its connections, with a wire at both sides.
        assert_eq!(plan.wires.len(), 4);
    }

    #[test]
    fn test_wires_never_touch_another_net() {
        // The wire passes the end of a resistor that it is not connected with.
        let plan = plan(&[
            resistor(&[[0, 0], [64, 0]]),
            resistor(&[[128, 0], [192, 0]]),
            part("Wire", &[[64, 0], [128, 0]], json!([])),
            resistor(&[[96, 0], [96, 64]]),
        ]);
        let labels: Vec<_> = plan
            .labels
            .iter()
            .map(|label| label.text.as_ref())
            .collect();
        assert_eq!(labels, ["N1", "N1"]);
    }

    #[test]
    fn test_symbols_of_a_bridge_keep_apart() {
        // Slanted parts that meet in the corners of a diamond.
        let [top, bottom, left, right] = [[64, 0], [64, 128], [0, 64], [128, 64]];
        let corners = [[top, right], [bottom, right], [left, top], [left, bottom]];
        let plan = plan(&corners.map(|pins| resistor(&pins)));
        let mut net_at = HashMap::new();
        for symbol in &plan.symbols {
            let shape = symbol_for(&resistor(&corners[0])).unwrap();
            for ((_, pin), (_, net)) in shape.pins.iter().zip(&symbol.pins) {
                let at = pin_position(*pin, symbol.at, symbol.orientation);
                assert_eq!(net_at.entry(at).or_insert(*net), net);
            }
        }
        let places: BTreeSet<_> = plan.symbols.iter().map(|symbol| symbol.at).collect();
        assert_eq!(places.len(), 4);
    }

    #[test]
    fn test_supply_pins_of_stacked_amplifiers_stay_apart() {
        let amplifier = |top: i64| {
            part(
                "OpAmp",
                &[[0, top + 32], [0, top], [96, top + 16]],
                json!([]),
            )
        };
        let plan = plan(&[amplifier(0), amplifier(96)]);
        let shape = symbol_for(&amplifier(0)).unwrap();
        let places: BTreeSet<_> = plan
            .symbols
            .iter()
            .flat_map(|symbol| {
                let pins = shape.pins.iter().chain(shape.supply_pins);
                pins.map(|(_, pin)| pin_position(*pin, symbol.at, symbol.orientation))
            })
            .collect();
        assert_eq!(places.len(), 10);
        let nets: BTreeSet<_> = plan
            .symbols
            .iter()
            .flat_map(|symbol| &symbol.pins)
            .collect();
        assert_eq!(nets.len(), 10);
        assert_eq!(plan.left_out.len(), 2);
    }

    #[test]
    fn test_wires_end_where_something_is_connected() {
        let wires = vec![[[0, 0], [0, 90]], [[0, 50], [40, 50]], [[0, 90], [30, 90]]];
        let kept = without_loose_ends(wires, &[[0, 10], [40, 50]]);
        assert_eq!(kept, [[[0, 10], [0, 50]], [[0, 50], [40, 50]]]);
    }

    #[test]
    fn test_supplies_are_named_as_in_kicad() {
        for (volts, name) in [(5., "+5V"), (3.3, "+3V3"), (-12., "-12V"), (0.05, "+0V05")] {
            let values = json!([
                { "name": "Voltage", "value": volts, "text": "" },
                { "name": "Waveform", "value": 0, "text": "" },
            ]);
            let rail = part("Rail", &[[0, 0]], values);
            assert_eq!(supply_name(&rail).as_deref(), Some(name));
        }
        let wave = json!([{ "name": "Waveform", "value": 1, "text": "" }]);
        assert_eq!(supply_name(&part("Rail", &[[0, 0]], wave)), None);
    }
}
