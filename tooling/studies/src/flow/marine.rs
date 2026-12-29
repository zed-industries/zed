//! Propellers for ships: the Wageningen B-series to compare with, and how much
//! blade it takes to keep the water from boiling.

use std::f64::consts::TAU;

/// A factor, and the powers of the advance ratio, the pitch ratio, the blade
/// area ratio, and the number of blades that it belongs to.
type Term = (f64, [i32; 4]);

/// The thrust coefficient by Oosterveld and van Oossanen (1975), for a Reynolds
/// number of two million.
const THRUST: [Term; 39] = [
    (0.00880496, [0, 0, 0, 0]),
    (-0.204554, [1, 0, 0, 0]),
    (0.166351, [0, 1, 0, 0]),
    (0.158114, [0, 2, 0, 0]),
    (-0.147581, [2, 0, 1, 0]),
    (-0.481497, [1, 1, 1, 0]),
    (0.415437, [0, 2, 1, 0]),
    (0.0144043, [0, 0, 0, 1]),
    (-0.0530054, [2, 0, 0, 1]),
    (0.0143481, [0, 1, 0, 1]),
    (0.0606826, [1, 1, 0, 1]),
    (-0.0125894, [0, 0, 1, 1]),
    (0.0109689, [1, 0, 1, 1]),
    (-0.133698, [0, 3, 0, 0]),
    (0.00638407, [0, 6, 0, 0]),
    (-0.00132718, [2, 6, 0, 0]),
    (0.168496, [3, 0, 1, 0]),
    (-0.0507214, [0, 0, 2, 0]),
    (0.0854559, [2, 0, 2, 0]),
    (-0.0504475, [3, 0, 2, 0]),
    (0.010465, [1, 6, 2, 0]),
    (-0.00648272, [2, 6, 2, 0]),
    (-0.00841728, [0, 3, 0, 1]),
    (0.0168424, [1, 3, 0, 1]),
    (-0.00102296, [3, 3, 0, 1]),
    (-0.0317791, [0, 3, 1, 1]),
    (0.018604, [1, 0, 2, 1]),
    (-0.00410798, [0, 2, 2, 1]),
    (-0.000606848, [0, 0, 0, 2]),
    (-0.0049819, [1, 0, 0, 2]),
    (0.0025983, [2, 0, 0, 2]),
    (-0.000560528, [3, 0, 0, 2]),
    (-0.00163652, [1, 2, 0, 2]),
    (-0.000328787, [1, 6, 0, 2]),
    (0.000116502, [2, 6, 0, 2]),
    (0.000690904, [0, 0, 1, 2]),
    (0.00421749, [0, 3, 1, 2]),
    (5.65229e-5, [3, 6, 1, 2]),
    (-0.00146564, [0, 3, 2, 2]),
];

/// The torque coefficient. Published copies disagree about a digit of the term
/// with the powers 0, 6, 2, 2, which some give as 0.0004689. That changes the
/// torque by 1.2% at most.
const TORQUE: [Term; 47] = [
    (0.00379368, [0, 0, 0, 0]),
    (0.00886523, [2, 0, 0, 0]),
    (-0.032241, [1, 1, 0, 0]),
    (0.00344778, [0, 2, 0, 0]),
    (-0.0408811, [0, 1, 1, 0]),
    (-0.108009, [1, 1, 1, 0]),
    (-0.0885381, [2, 1, 1, 0]),
    (0.188561, [0, 2, 1, 0]),
    (-0.00370871, [1, 0, 0, 1]),
    (0.00513696, [0, 1, 0, 1]),
    (0.0209449, [1, 1, 0, 1]),
    (0.00474319, [2, 1, 0, 1]),
    (-0.00723408, [2, 0, 1, 1]),
    (0.00438388, [1, 1, 1, 1]),
    (-0.0269403, [0, 2, 1, 1]),
    (0.0558082, [3, 0, 1, 0]),
    (0.0161886, [0, 3, 1, 0]),
    (0.00318086, [1, 3, 1, 0]),
    (0.015896, [0, 0, 2, 0]),
    (0.0471729, [1, 0, 2, 0]),
    (0.0196283, [3, 0, 2, 0]),
    (-0.0502782, [0, 1, 2, 0]),
    (-0.030055, [3, 1, 2, 0]),
    (0.0417122, [2, 2, 2, 0]),
    (-0.0397722, [0, 3, 2, 0]),
    (-0.00350024, [0, 6, 2, 0]),
    (-0.0106854, [3, 0, 0, 1]),
    (0.00110903, [3, 3, 0, 1]),
    (-0.000313912, [0, 6, 0, 1]),
    (0.0035985, [3, 0, 1, 1]),
    (-0.00142121, [0, 6, 1, 1]),
    (-0.00383637, [1, 0, 2, 1]),
    (0.0126803, [0, 2, 2, 1]),
    (-0.00318278, [2, 3, 2, 1]),
    (0.00334268, [0, 6, 2, 1]),
    (-0.00183491, [1, 1, 0, 2]),
    (0.000112451, [3, 2, 0, 2]),
    (-2.97228e-5, [3, 6, 0, 2]),
    (0.000269551, [1, 0, 1, 2]),
    (0.00083265, [2, 0, 1, 2]),
    (0.00155334, [0, 2, 1, 2]),
    (0.000302683, [0, 6, 1, 2]),
    (-0.0001843, [0, 0, 2, 2]),
    (-0.000425399, [0, 3, 2, 2]),
    (8.69243e-5, [3, 3, 2, 2]),
    (-0.0004659, [0, 6, 2, 2]),
    (5.54194e-5, [1, 6, 2, 2]),
];

/// The propeller of the series that is most like a design.
#[derive(Clone, Copy, Debug)]
pub struct Series {
    pub blades: usize,
    /// Of all blades, laid out flat, against the circle around them.
    pub area: f64,
    /// Against the diameter.
    pub pitch: f64,
}

impl Series {
    /// Why the series has no such propeller.
    pub fn problem(&self) -> Option<&'static str> {
        if !(2..=7).contains(&self.blades) {
            Some("it has 2 to 7 blades")
        } else if !(0.3..=1.05).contains(&self.area) {
            Some("its blade area ratio is between 0.3 and 1.05")
        } else if !(0.5..=1.4).contains(&self.pitch) {
            Some("its pitch ratio is between 0.5 and 1.4")
        } else {
            None
        }
    }

    /// The thrust and the torque coefficient at an advance ratio.
    pub fn at(&self, advance: f64) -> [f64; 2] {
        let values = [advance, self.pitch, self.area, self.blades as f64];
        [&THRUST[..], &TORQUE[..]].map(|terms| {
            let terms = terms.iter().map(|(factor, powers)| {
                let parts = values.iter().zip(powers);
                factor
                    * parts
                        .map(|(value, power)| value.powi(*power))
                        .product::<f64>()
            });
            terms.sum()
        })
    }
}

/// The share of the power that moves a propeller forward.
pub fn efficiency(advance: f64, [thrust, torque]: [f64; 2]) -> f64 {
    advance * thrust / (TAU * torque)
}

/// The least blade area ratio by Keller, for a ship with one propeller. The
/// thrust is in N, the room above the vapour pressure in Pa, and the diameter
/// in metres.
pub fn least_area(blades: usize, thrust: f64, room: f64, diameter: f64) -> f64 {
    (1.3 + 0.3 * blades as f64) * thrust / (room * diameter * diameter) + 0.2
}
