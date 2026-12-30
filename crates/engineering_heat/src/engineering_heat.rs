//! How heat leaves things: published formulas for cooling by air and water,
//! and the temperatures of a circuit board. Zee and its studies program share
//! them, so that an estimate and a map agree. All values are in SI units, and
//! temperatures in °C.

mod board;
mod cooling;

pub use board::{Board, BoardLayer, FINE, Heated, Solution};
pub use cooling::{Air, Flow, Medium, Surface, Surroundings, ZERO_CELSIUS, balance};
