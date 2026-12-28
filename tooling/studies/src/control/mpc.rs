//! Model predictive control: in each step, the moves are chosen for which a
//! model of the plant comes closest to the wanted value.

use super::{Controller, Limits};
use crate::{
    Result,
    control::plant::Transfer,
    numbers::{Matrix, dot},
};

/// How often the moves are improved in each step. The exported code does the
/// same, so that a step always takes the same time.
pub const ROUNDS: usize = 60;
const MOST_DELAY: usize = 60;
/// How strongly the model believes in disturbances, compared to its own input.
const DISTURBANCE_TRUST: f64 = 0.3;

/// Everything that a step needs, calculated once.
#[derive(Clone, Debug)]
pub struct Model {
    /// The plant with its delay, and a constant disturbance as the last state.
    pub a: Matrix,
    pub b: Vec<f64>,
    pub c: Vec<f64>,
    /// How the states follow a measurement that was not expected.
    pub correction: Vec<f64>,
    /// The curvature of the cost, and its slope for the states, for the wanted
    /// value, and for the last output.
    pub curvature: Matrix,
    pub for_states: Matrix,
    pub for_reference: Vec<f64>,
    pub for_last: f64,
    pub limits: Limits,
}

#[derive(Clone, Debug)]
pub struct Mpc {
    model: Model,
    states: Vec<f64>,
    moves: Vec<f64>,
    last: f64,
}

impl Model {
    pub fn new(
        plant: &Transfer,
        controller: &Controller,
        limits: Limits,
        noise: f64,
    ) -> Result<Self> {
        let sampled = plant.sampled(controller.sample_time);
        let delay = (plant.delay / controller.sample_time).round() as usize;
        if delay > MOST_DELAY {
            return Err(format!(
                "The delay is {delay} samples. Prediction needs a longer sample time, for at most {MOST_DELAY} samples."
            ));
        }
        let (horizon, count) = (controller.horizon, controller.moves);
        if horizon < count + delay {
            return Err(format!(
                "The prediction has to look at least {} steps ahead, to see what its moves do.",
                count + delay
            ));
        }
        let order = sampled.b.len();
        let size = order + delay + 1;
        let disturbance = size - 1;
        let mut a = Matrix::zero(size, size);
        let mut b = vec![0.; size];
        for row in 0..order {
            for column in 0..order {
                *a.at(row, column) = sampled.a.get(row, column);
            }
            *a.at(row, disturbance) = sampled.b[row];
            if delay > 0 {
                *a.at(row, order) = sampled.b[row];
            } else {
                b[row] = sampled.b[row];
            }
        }
        for step in 1..delay {
            *a.at(order + step - 1, order + step) = 1.;
        }
        if delay > 0 {
            b[order + delay - 1] = 1.;
        }
        *a.at(disturbance, disturbance) = 1.;
        let mut c = sampled.c;
        c.resize(size, 0.);

        // What the output is after each step, for the states and for the moves.
        let mut from_states = Matrix::zero(horizon, size);
        let mut line = c.clone();
        let mut answers = Vec::with_capacity(horizon);
        for step in 0..horizon {
            answers.push(dot(&line, &b));
            let next = a.flipped().times_vector(&line);
            for (column, value) in next.iter().enumerate() {
                *from_states.at(step, column) = *value;
            }
            line = next;
        }
        let mut from_moves = Matrix::zero(horizon, count);
        for step in 0..horizon {
            for moved in 0..=step {
                // The last move stays until the end of the prediction.
                *from_moves.at(step, moved.min(count - 1)) += answers[step - moved];
            }
        }
        let flipped = from_moves.flipped();
        let mut curvature = flipped.times(&from_moves);
        let trace: f64 = (0..count).map(|index| curvature.get(index, index)).sum();
        // The strength is a share of the curvature, so that the same value is
        // as smooth for a large plant as for a small one.
        let smoothness = controller.smoothness * trace / count as f64;
        for index in 0..count {
            *curvature.at(index, index) += smoothness;
            if index + 1 < count {
                *curvature.at(index, index) += smoothness;
                *curvature.at(index, index + 1) -= smoothness;
                *curvature.at(index + 1, index) -= smoothness;
            }
        }
        let sums = (0..count).map(|index| -flipped.row(index).iter().sum::<f64>());
        let correction = correction(&a, &b, &c, delay, &sampled.b, noise);
        Ok(Self {
            for_states: flipped.times(&from_states),
            for_reference: sums.collect(),
            for_last: -smoothness,
            curvature,
            correction: correction
                .ok_or("The states of this plant cannot be found from its output.")?,
            a,
            b,
            c,
            limits,
        })
    }
}

/// The steady gain of a Kalman filter.
fn correction(
    a: &Matrix,
    b: &[f64],
    c: &[f64],
    delay: usize,
    input: &[f64],
    noise: f64,
) -> Option<Vec<f64>> {
    let size = b.len();
    let order = input.len();
    let mut doubt = Matrix::zero(size, size);
    for row in 0..order {
        for column in 0..order {
            *doubt.at(row, column) = input[row] * input[column];
        }
        *doubt.at(row, row) += 1e-9;
    }
    *doubt.at(order + delay, order + delay) = DISTURBANCE_TRUST * DISTURBANCE_TRUST;
    let turned = a.flipped();
    let mut spread = Matrix::unit(size);
    let mut gain = vec![0.; size];
    for _ in 0..5_000 {
        let seen = spread.times_vector(c);
        let total = dot(c, &seen) + noise * noise;
        let next: Vec<_> = seen.iter().map(|value| value / total).collect();
        let mut left = spread.clone();
        for (row, share) in next.iter().enumerate() {
            for (column, value) in seen.iter().enumerate() {
                *left.at(row, column) -= share * value;
            }
        }
        spread = a.times(&left).times(&turned).plus(&doubt, 1.);
        let moved = next.iter().zip(&gain).map(|(new, old)| (new - old).abs());
        let (moved, largest) = (
            moved.fold(0., f64::max),
            next.iter().fold(0_f64, |most, it| most.max(it.abs())),
        );
        gain = next;
        if !largest.is_finite() {
            return None;
        }
        if moved < 1e-10 * largest {
            break;
        }
    }
    Some(gain)
}

impl Mpc {
    pub fn new(model: Model) -> Self {
        Self {
            states: vec![0.; model.b.len()],
            moves: vec![0.; model.curvature.rows],
            last: 0.,
            model,
        }
    }

    pub fn step(&mut self, reference: f64, measured: f64) -> f64 {
        let model = &self.model;
        let missed = measured - dot(&model.c, &self.states);
        for (state, gain) in self.states.iter_mut().zip(&model.correction) {
            *state += gain * missed;
        }
        let count = self.moves.len();
        let mut slope = model.for_states.times_vector(&self.states);
        for (slope, factor) in slope.iter_mut().zip(&model.for_reference) {
            *slope += factor * reference;
        }
        slope[0] += model.for_last * self.last;
        // The moves of the last step are a good start, one step later.
        self.moves.rotate_left(1);
        self.moves[count - 1] = self.moves[count.saturating_sub(2)];
        for _ in 0..ROUNDS {
            for index in 0..count {
                let steepness = dot(model.curvature.row(index), &self.moves) + slope[index];
                let best = self.moves[index] - steepness / model.curvature.get(index, index);
                self.moves[index] = model.limits.clamp(best);
            }
        }
        let output = self.moves[0];
        let mut next = model.a.times_vector(&self.states);
        for (state, b) in next.iter_mut().zip(&model.b) {
            *state += b * output;
        }
        self.states = next;
        self.last = output;
        output
    }

    #[cfg(test)]
    pub fn moves(&self) -> &[f64] {
        &self.moves
    }
}
