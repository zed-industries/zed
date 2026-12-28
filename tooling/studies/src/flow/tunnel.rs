//! A small wind tunnel to see the flow around a section.
//!
//! A lattice of cells passes on shares of the fluid in nine directions
//! (lattice Boltzmann). Swirls that are smaller than a cell are added as
//! viscosity (Smagorinsky). It can only show slow flow, so the numbers of a
//! study never come from here.

use std::fmt::Write;

use serde_json::{Value, json};

const WIDTH: usize = 208;
const HEIGHT: usize = 92;
const CELLS: usize = WIDTH * HEIGHT;
/// In cells.
const CHORD: f64 = 66.;
/// Where the quarter of the chord is.
const PLACE: [f64; 2] = [62., 46.];
/// In cells for each step. Faster flow would be squeezed.
const SPEED: f32 = 0.1;
const MOST_REYNOLDS: f64 = 2_000.;
const STEPS_PER_SECOND: f64 = 1_200.;
const MOST_STEPS: usize = 20;
const SMALL_SWIRLS: f32 = 0.14;

const DIRECTIONS: [[i32; 2]; 9] = [
    [0, 0],
    [1, 0],
    [0, 1],
    [-1, 0],
    [0, -1],
    [1, 1],
    [-1, 1],
    [-1, -1],
    [1, -1],
];
const OPPOSITE: [usize; 9] = [0, 3, 4, 1, 2, 7, 8, 5, 6];
const WEIGHTS: [f32; 9] = [
    4. / 9.,
    1. / 9.,
    1. / 9.,
    1. / 9.,
    1. / 9.,
    1. / 36.,
    1. / 36.,
    1. / 36.,
    1. / 36.,
];

const SMOKE_LINES: usize = 18;
/// In steps.
const SMOKE_INTERVAL: usize = 45;

pub const VIEWS: [&str; 3] = ["Speed", "Pressure", "Swirl"];

pub struct Tunnel {
    shares: Vec<[f32; 9]>,
    next: Vec<[f32; 9]>,
    is_solid: Vec<bool>,
    density: Vec<f32>,
    speed: Vec<[f32; 2]>,
    outline: Vec<[f64; 2]>,
    viscosity: f32,
    reynolds: f64,
    smoke: Vec<[f32; 2]>,
    steps: usize,
}

const ACROSS: [f32; 9] = [0., 1., 0., -1., 0., 1., -1., -1., 1.];
const UP: [f32; 9] = [0., 0., 1., 0., -1., 1., 1., -1., -1.];

#[inline(always)]
fn balance(density: f32, [x, y]: [f32; 2]) -> [f32; 9] {
    let rest = 1. - 1.5 * (x * x + y * y);
    let mut shares = [0.; 9];
    for index in 0..9 {
        let along = 3. * (ACROSS[index] * x + UP[index] * y);
        shares[index] = WEIGHTS[index] * density * (rest + along + along * along / 2.);
    }
    shares
}

impl Tunnel {
    pub fn new() -> Self {
        let still = balance(1., [SPEED, 0.]);
        Self {
            shares: vec![still; CELLS],
            next: vec![still; CELLS],
            is_solid: vec![false; CELLS],
            density: vec![1.; CELLS],
            speed: vec![[SPEED, 0.]; CELLS],
            outline: Vec::new(),
            viscosity: 0.01,
            reynolds: 0.,
            smoke: Vec::new(),
            steps: 0,
        }
    }

    /// Puts another section into the flow, which goes on.
    pub fn place(&mut self, outline: &[[f64; 2]], angle: f64, reynolds: f64) {
        self.reynolds = reynolds.min(MOST_REYNOLDS);
        self.viscosity = (f64::from(SPEED) * CHORD / self.reynolds.max(10.)) as f32;
        let (sine, cosine) = angle.to_radians().sin_cos();
        let turned = outline.iter().map(|[x, y]| {
            let (x, y) = ((x - 0.25) * CHORD, y * CHORD);
            [
                PLACE[0] + x * cosine + y * sine,
                PLACE[1] - x * sine + y * cosine,
            ]
        });
        self.outline = turned.collect();
        for row in 0..HEIGHT {
            for column in 0..WIDTH {
                let index = row * WIDTH + column;
                let was_solid = self.is_solid[index];
                let is_solid = self.is_inside([column as f64, row as f64]);
                self.is_solid[index] = is_solid;
                if was_solid && !is_solid {
                    self.shares[index] = balance(1., [0., 0.]);
                }
                if is_solid {
                    self.speed[index] = [0., 0.];
                    self.density[index] = 1.;
                }
            }
        }
    }

    fn is_inside(&self, [x, y]: [f64; 2]) -> bool {
        let next = self.outline.iter().cycle().skip(1);
        let crossings = self.outline.iter().zip(next).filter(|(from, to)| {
            (from[1] > y) != (to[1] > y)
                && x < (to[0] - from[0]) * (y - from[1]) / (to[1] - from[1]) + from[0]
        });
        crossings.count() % 2 == 1
    }

    pub fn run(&mut self, seconds: f64) {
        let steps = (seconds * STEPS_PER_SECOND).round() as usize;
        for _ in 0..steps.min(MOST_STEPS) {
            self.step();
        }
    }

    pub fn step(&mut self) {
        let calm = balance(1., [SPEED, 0.]);
        let base = 3. * self.viscosity + 0.5;
        for index in 0..CELLS {
            if self.is_solid[index] {
                continue;
            }
            let shares = &mut self.shares[index];
            let density: f32 = shares.iter().sum();
            let speed = [
                (shares[1] + shares[5] + shares[8] - shares[3] - shares[6] - shares[7]) / density,
                (shares[2] + shares[5] + shares[6] - shares[4] - shares[7] - shares[8]) / density,
            ];
            self.density[index] = density;
            self.speed[index] = speed;
            let balanced = balance(density, speed);
            let mut stress = [0.; 3];
            for direction in 0..9 {
                let extra = shares[direction] - balanced[direction];
                let (x, y) = (ACROSS[direction], UP[direction]);
                stress[0] += x * x * extra;
                stress[1] += y * y * extra;
                stress[2] += x * y * extra;
            }
            let [xx, yy, xy] = stress;
            let size = (2. * (xx * xx + yy * yy + 2. * xy * xy)).sqrt();
            let swirls = 18. * SMALL_SWIRLS * SMALL_SWIRLS * size / density;
            let time = 0.5 * (base + (base * base + swirls).sqrt());
            let part = 1. / time;
            for direction in 0..9 {
                shares[direction] += (balanced[direction] - shares[direction]) * part;
            }
        }
        for row in 0..HEIGHT {
            for column in 0..WIDTH {
                let index = row * WIDTH + column;
                if self.is_solid[index] {
                    continue;
                }
                // Far from the section the flow is as it came in. Behind it,
                // everything can leave.
                if column == 0 || row == 0 || row == HEIGHT - 1 {
                    self.next[index] = calm;
                    continue;
                }
                if column == WIDTH - 1 {
                    self.next[index] = self.shares[index - 1];
                    continue;
                }
                for direction in 0..9 {
                    let [x, y] = DIRECTIONS[direction];
                    let from = (index as i32 - x - y * WIDTH as i32) as usize;
                    self.next[index][direction] = if self.is_solid[from] {
                        self.shares[index][OPPOSITE[direction]]
                    } else {
                        self.shares[from][direction]
                    };
                }
            }
        }
        std::mem::swap(&mut self.shares, &mut self.next);
        self.move_smoke();
        self.steps += 1;
    }

    fn move_smoke(&mut self) {
        if self.steps.is_multiple_of(SMOKE_INTERVAL) {
            let lines = (0..SMOKE_LINES).map(|line| {
                let share = (line as f32 + 0.5) / SMOKE_LINES as f32;
                [1., share * HEIGHT as f32]
            });
            self.smoke.extend(lines);
        }
        let (speed, is_solid) = (&self.speed, &self.is_solid);
        self.smoke.retain_mut(|place| {
            let (column, row) = (place[0] as usize, place[1] as usize);
            if place[1] < 0. || column >= WIDTH - 1 || row >= HEIGHT - 1 {
                return false;
            }
            let index = row * WIDTH + column;
            let (right, down) = (place[0].fract(), place[1].fract());
            let mix = |axis: usize| {
                let across = |index: usize| {
                    speed[index][axis] * (1. - right) + speed[index + 1][axis] * right
                };
                across(index) * (1. - down) + across(index + WIDTH) * down
            };
            *place = [place[0] + mix(0), place[1] + mix(1)];
            place[0] >= 0. && !is_solid[index]
        });
    }

    #[cfg(test)]
    pub fn speed_at(&self, column: usize, row: usize) -> [f32; 2] {
        self.speed[row * WIDTH + column].map(|part| part / SPEED)
    }

    /// What a cell shows, between zero and one. Without swirl it is a half.
    fn shown(&self, view: usize, index: usize) -> f32 {
        let [x, y] = self.speed[index];
        match view {
            0 => (x * x + y * y).sqrt() / SPEED / 2.,
            1 => {
                let pressure = (self.density[index] - 1.) / 3. / (0.5 * SPEED * SPEED);
                (pressure + 2.) / 3.
            }
            _ => {
                let (row, column) = (index / WIDTH, index % WIDTH);
                if row == 0 || row == HEIGHT - 1 || column == 0 || column == WIDTH - 1 {
                    return 0.5;
                }
                let across = self.speed[index + 1][1] - self.speed[index - 1][1];
                let up = self.speed[index + WIDTH][0] - self.speed[index - WIDTH][0];
                0.5 + (across - up) / 2. * 40. / SPEED / 16.
            }
        }
    }

    /// One byte for each cell, from the top, as hexadecimal text.
    pub fn picture(&self, view: usize, angle: f64) -> Value {
        let mut cells = String::with_capacity(2 * CELLS);
        for row in (0..HEIGHT).rev() {
            for column in 0..WIDTH {
                let value = self.shown(view, row * WIDTH + column).clamp(0., 1.);
                // Writing to a text cannot fail.
                write!(cells, "{:02x}", (value * 255.) as u8).ok();
            }
        }
        let flip = |[x, y]: [f64; 2]| {
            [x, (HEIGHT - 1) as f64 - y].map(|part| (part * 100.).round() / 100.)
        };
        let outline: Vec<_> = self.outline.iter().map(|point| flip(*point)).collect();
        let smoke = self.smoke.iter().map(|place| flip(place.map(f64::from)));
        let smoke: Vec<_> = smoke.collect();
        json!({
            "width": WIDTH,
            "height": HEIGHT,
            "view": VIEWS[view.min(VIEWS.len() - 1)],
            "cells": cells,
            "outline": outline,
            "smoke": smoke,
            "angle": angle,
            "reynolds": self.reynolds,
        })
    }
}
