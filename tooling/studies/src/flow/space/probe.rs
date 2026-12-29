//! Watches the flow at one place: how it varies, and how often.

use std::{collections::VecDeque, f64::consts::TAU};

use super::{SAMPLE_STEPS, Setup};
use crate::{
    chart::{Chart, Line, Tone},
    fields::with_unit,
};

const KEPT: usize = 4_096;
const SHOWN: usize = 800;
/// How many samples go into one spectrum. The mean of several is smoother.
const PIECE: usize = 512;
/// The spectrum is slow to calculate, so it waits for this many samples.
const RENEWED: usize = 32;

pub struct Probe {
    /// The speed in m/s, and the pressure in Pa.
    samples: VecDeque<[f64; 4]>,
    /// Between two samples, in seconds.
    interval: f64,
    scale: f64,
    density: f64,
    reference: f64,
    waiting: usize,
    /// Frequencies in Hz, with how much they add to the variation.
    spectrum: Vec<[f64; 2]>,
}

impl Probe {
    pub fn new(setup: &Setup) -> Self {
        Self {
            samples: VecDeque::new(),
            interval: SAMPLE_STEPS as f64 * setup.step(),
            scale: setup.scale,
            density: setup.density,
            reference: f64::from(setup.reference()) * setup.scale,
            waiting: 0,
            spectrum: Vec::new(),
        }
    }

    pub fn add(&mut self, samples: &[[f32; 4]]) {
        for [x, y, z, density] in samples {
            let speed = [x, y, z].map(|side| f64::from(*side) * self.scale);
            let pressure = f64::from(density - 1.) / 3. * self.density * self.scale.powi(2);
            self.samples
                .push_back([speed[0], speed[1], speed[2], pressure]);
        }
        let extra = self.samples.len().saturating_sub(KEPT);
        self.samples.drain(..extra);
        self.waiting += samples.len();
        if self.waiting >= RENEWED && self.samples.len() >= PIECE {
            self.waiting = 0;
            self.spectrum = self.calculate();
        }
    }

    /// The mean of the spectra of pieces that overlap by a half (Welch).
    fn calculate(&self) -> Vec<[f64; 2]> {
        let samples: Vec<_> = self.samples.iter().copied().collect();
        let window: Vec<_> = (0..PIECE)
            .map(|index| 0.5 - 0.5 * (TAU * index as f64 / PIECE as f64).cos())
            .collect();
        let circle: Vec<_> = (0..PIECE)
            .map(|index| (TAU * index as f64 / PIECE as f64).sin_cos())
            .collect();
        let mut sums = vec![0.; PIECE / 2];
        let mut pieces = 0.;
        // From the end, so that the newest samples always count.
        let mut end = samples.len();
        while end >= PIECE {
            let piece = &samples[end - PIECE..end];
            for side in 0..3 {
                let mean = piece.iter().map(|it| it[side]).sum::<f64>() / PIECE as f64;
                let values: Vec<_> = piece
                    .iter()
                    .zip(&window)
                    .map(|(it, share)| (it[side] - mean) * share)
                    .collect();
                for (wave, sum) in sums.iter_mut().enumerate().skip(1) {
                    let (mut real, mut turned) = (0., 0.);
                    for (index, value) in values.iter().enumerate() {
                        let (sine, cosine) = circle[index * wave % PIECE];
                        real += value * cosine;
                        turned += value * sine;
                    }
                    *sum += real * real + turned * turned;
                }
            }
            pieces += 1.;
            end -= PIECE / 2;
        }
        let window: f64 = window.iter().map(|share| share * share).sum();
        let size = 2. * self.interval / window / pieces;
        let step = 1. / (PIECE as f64 * self.interval);
        let sums = sums.into_iter().enumerate().skip(1);
        sums.map(|(wave, sum)| [wave as f64 * step, sum * size])
            .collect()
    }

    fn mean(&self) -> [f64; 4] {
        let count = self.samples.len().max(1) as f64;
        std::array::from_fn(|side| self.samples.iter().map(|it| it[side]).sum::<f64>() / count)
    }

    fn turbulence(&self) -> f64 {
        let mean = self.mean();
        let squares = self
            .samples
            .iter()
            .flat_map(|sample| (0..3).map(move |side| (sample[side] - mean[side]).powi(2)));
        (squares.sum::<f64>() / 3. / self.samples.len().max(1) as f64).sqrt()
    }

    /// The frequency in Hz that stands out, if one does.
    pub fn strongest(&self) -> Option<f64> {
        let by_size = |one: &&[f64; 2], other: &&[f64; 2]| one[1].total_cmp(&other[1]);
        let all: f64 = self.spectrum.iter().map(|it| it[1]).sum();
        let index = (0..self.spectrum.len())
            .max_by(|one, other| by_size(&&self.spectrum[*one], &&self.spectrum[*other]))?;
        let first = index.saturating_sub(1);
        let near = &self.spectrum[first..(index + 2).min(self.spectrum.len())];
        let size: f64 = near.iter().map(|it| it[1]).sum();
        let is_clear = index > 0 && size > 0.3 * all;
        is_clear.then(|| near.iter().map(|it| it[0] * it[1]).sum::<f64>() / size)
    }

    pub fn readings(&self) -> Vec<String> {
        if self.samples.is_empty() {
            return Vec::new();
        }
        let [x, y, z, pressure] = self.mean();
        let speed = (x * x + y * y + z * z).sqrt();
        let share = self.turbulence() / self.reference * 100.;
        let mut readings = vec![
            format!("Mean speed = {}", with_unit(speed, "m/s")),
            format!("Mean pressure = {}", with_unit(pressure, "Pa")),
            format!("Turbulence = {share:.2}%"),
        ];
        if self.spectrum.is_empty() {
            readings.push("Listening for frequencies…".into());
        } else if share < 0.05 {
            readings.push("The flow is steady here".into());
        } else if let Some(frequency) = self.strongest() {
            readings.push(format!(
                "Strongest frequency = {}",
                with_unit(frequency, "Hz")
            ));
        } else {
            readings.push("No single frequency stands out".into());
        }
        readings
    }

    pub fn charts(&self) -> Vec<Chart> {
        let samples = self.samples.iter().rev().take(SHOWN).rev();
        let count = samples.len();
        // Short times are easier to read in thousandths.
        let (unit, factor) = if count as f64 * self.interval < 1. {
            ("ms", 1e3)
        } else {
            ("s", 1.)
        };
        let speed = samples.enumerate().map(|(index, [x, y, z, _])| {
            let ago = index as f64 - count as f64;
            [ago * self.interval * factor, (x * x + y * y + z * z).sqrt()]
        });
        let mut spectrum = Chart::new(
            "probe-spectrum",
            "Frequencies at the Probe",
            ("Frequency", "Hz"),
            ("Variation", "m²/s"),
            vec![Line::new("Speed", Tone::Main, self.spectrum.clone())],
        );
        if !self.spectrum.is_empty() {
            spectrum = spectrum.logarithmic();
        }
        if let Some(frequency) = self.strongest() {
            let near = self.spectrum.iter().min_by(|one, other| {
                let far = |it: &[f64; 2]| (it[0] - frequency).abs();
                far(one).total_cmp(&far(other))
            });
            if let Some(near) = near {
                spectrum = spectrum.mark("Strongest", *near);
            }
        }
        vec![
            Chart::new(
                "probe-speed",
                "Speed at the Probe",
                ("Time", unit),
                ("Speed", "m/s"),
                vec![Line::new("Speed", Tone::Main, speed.collect())],
            ),
            spectrum,
        ]
    }
}
