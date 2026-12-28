//! The parts that can be placed, by the names of their classes in CircuitJS1.

use serde::Serialize;

#[derive(Serialize)]
pub struct Entry {
    pub class: &'static str,
    pub name: &'static str,
    pub group: &'static str,
}

const GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Basics",
        &[
            ("WireElm", "Wire"),
            ("GroundElm", "Ground"),
            ("ResistorElm", "Resistor"),
            ("CapacitorElm", "Capacitor"),
            ("PolarCapacitorElm", "Polarized Capacitor"),
            ("InductorElm", "Inductor"),
            ("PotElm", "Potentiometer"),
            ("SwitchElm", "Switch"),
            ("PushSwitchElm", "Push Button"),
            ("Switch2Elm", "Two-Way Switch"),
            ("LabeledNodeElm", "Net Label"),
            ("TextElm", "Text"),
        ],
    ),
    (
        "Sources",
        &[
            ("DCVoltageElm", "Voltage Source"),
            ("ACVoltageElm", "AC Voltage Source"),
            ("RailElm", "Supply Voltage"),
            ("ACRailElm", "AC Supply"),
            ("SquareRailElm", "Square Wave"),
            ("ClockElm", "Clock"),
            ("VarRailElm", "Variable Voltage"),
            ("NoiseElm", "Noise"),
            ("CurrentElm", "Current Source"),
        ],
    ),
    (
        "Semiconductors",
        &[
            ("DiodeElm", "Diode"),
            ("ZenerElm", "Zener Diode"),
            ("LEDElm", "LED"),
            ("NTransistorElm", "NPN Transistor"),
            ("PTransistorElm", "PNP Transistor"),
            ("NMosfetElm", "N-Channel MOSFET"),
            ("PMosfetElm", "P-Channel MOSFET"),
            ("NJfetElm", "N-Channel JFET"),
            ("PJfetElm", "P-Channel JFET"),
            ("NPNDarlingtonElm", "NPN Darlington"),
            ("PNPDarlingtonElm", "PNP Darlington"),
            ("SCRElm", "Thyristor"),
            ("DiacElm", "Diac"),
            ("TriacElm", "Triac"),
            ("VaractorElm", "Varactor"),
            ("TunnelDiodeElm", "Tunnel Diode"),
            ("OptocouplerElm", "Optocoupler"),
        ],
    ),
    (
        "Analog",
        &[
            ("OpAmpElm", "Op Amp"),
            ("OpAmpSwapElm", "Op Amp, Inverting on Top"),
            ("OpAmpRealElm", "Real Op Amp"),
            ("ComparatorElm", "Comparator"),
            ("OTAElm", "Transconductance Amplifier"),
            ("SchmittElm", "Schmitt Trigger"),
            ("InvertingSchmittElm", "Inverting Schmitt Trigger"),
            ("AnalogSwitchElm", "Analog Switch"),
            ("AnalogSwitch2Elm", "Two-Way Analog Switch"),
            ("TriStateElm", "Tri-State Buffer"),
            ("VCVSElm", "Voltage-Controlled Voltage Source"),
            ("VCCSElm", "Voltage-Controlled Current Source"),
            ("CCVSElm", "Current-Controlled Voltage Source"),
            ("CCCSElm", "Current-Controlled Current Source"),
            ("TimerElm", "555 Timer"),
            ("VCOElm", "Voltage-Controlled Oscillator"),
            ("PhaseCompElm", "Phase Comparator"),
            ("ADCElm", "Analog-to-Digital Converter"),
            ("DACElm", "Digital-to-Analog Converter"),
        ],
    ),
    (
        "Logic",
        &[
            ("LogicInputElm", "Logic Input"),
            ("LogicOutputElm", "Logic Output"),
            ("InverterElm", "Inverter"),
            ("AndGateElm", "AND Gate"),
            ("NandGateElm", "NAND Gate"),
            ("OrGateElm", "OR Gate"),
            ("NorGateElm", "NOR Gate"),
            ("XorGateElm", "XOR Gate"),
            ("DFlipFlopElm", "D Flip-Flop"),
            ("JKFlipFlopElm", "JK Flip-Flop"),
            ("TFlipFlopElm", "T Flip-Flop"),
            ("LatchElm", "Latch"),
            ("CounterElm", "Counter"),
            ("RingCounterElm", "Ring Counter"),
            ("MultiplexerElm", "Multiplexer"),
            ("DeMultiplexerElm", "Demultiplexer"),
            ("SipoShiftElm", "Serial-In Shift Register"),
            ("PisoShiftElm", "Parallel-In Shift Register"),
            ("HalfAdderElm", "Half Adder"),
            ("FullAdderElm", "Full Adder"),
            ("MonostableElm", "Monostable"),
            ("SevenSegElm", "Seven-Segment Display"),
            ("SevenSegDecoderElm", "Seven-Segment Decoder"),
        ],
    ),
    (
        "Electromechanical",
        &[
            ("TransformerElm", "Transformer"),
            ("TappedTransformerElm", "Tapped Transformer"),
            ("TransLineElm", "Transmission Line"),
            ("RelayElm", "Relay"),
            ("DCMotorElm", "DC Motor"),
            ("LampElm", "Lamp"),
            ("FuseElm", "Fuse"),
            ("SparkGapElm", "Spark Gap"),
            ("CrystalElm", "Crystal"),
            ("MemristorElm", "Memristor"),
            ("LDRElm", "Photoresistor"),
            ("ThermistorNTCElm", "Thermistor"),
        ],
    ),
    (
        "Measurement",
        &[("ProbeElm", "Voltmeter"), ("OutputElm", "Voltage Output")],
    ),
];

pub fn entries() -> impl Iterator<Item = Entry> {
    GROUPS.iter().flat_map(|(group, parts)| {
        parts
            .iter()
            .map(|(class, name)| Entry { class, name, group })
    })
}

/// `PolarCapacitor` as `Polar Capacitor`.
pub fn spaced(name: &str) -> String {
    let mut spaced = String::new();
    let mut is_after_small = false;
    for character in name.chars() {
        if character.is_uppercase() && is_after_small {
            spaced.push(' ');
        }
        is_after_small = character.is_lowercase();
        spaced.push(character);
    }
    spaced
}
