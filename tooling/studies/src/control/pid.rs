//! A PID controller in steps of time. The exported code does the same steps.

use super::{Controller, Limits, Method};
use super::{formula::times, linear::Zpk};
use crate::numbers::{Complex, complex};

/// The factors of the steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Steps {
    pub proportional: f64,
    /// How much the integral grows for the error now, and for the last one.
    pub integral: [f64; 2],
    /// How much of the derivative stays, and what a change adds to it.
    pub derivative: [f64; 2],
    pub is_on_measurement: bool,
    pub limits: Limits,
}

#[derive(Clone, Debug)]
pub struct Pid {
    steps: Steps,
    integral: f64,
    derivative: f64,
    last_error: f64,
    last_measured: Option<f64>,
}

impl Steps {
    pub fn of(controller: &Controller, limits: Limits, time: f64) -> Self {
        let (ki, kd, filter) = (
            controller.integral,
            controller.derivative,
            controller.filter,
        );
        let (integral, derivative) = match controller.method {
            Method::Backward => (
                [ki * time, 0.],
                [filter / (filter + time), kd / (filter + time)],
            ),
            Method::Trapezoid => (
                [ki * time / 2.; 2],
                [
                    (2. * filter - time) / (2. * filter + time),
                    2. * kd / (2. * filter + time),
                ],
            ),
        };
        Self {
            proportional: controller.proportional,
            integral,
            derivative: if kd == 0. { [0., 0.] } else { derivative },
            is_on_measurement: controller.is_derivative_on_measurement,
            limits,
        }
    }

    /// What the steps do to a wave, with z for one step ahead.
    pub fn at(&self, z: Complex) -> Complex {
        let one = Complex::from(1.);
        let [now, before] = self.integral.map(Complex::from);
        let [stays, change] = self.derivative.map(Complex::from);
        let integral = if self.integral == [0., 0.] {
            Complex::default()
        } else {
            (now * z + before) / (z - one)
        };
        integral + self.proportional.into() + change * (z - one) / (z - stays)
    }
}

fn sum(parts: [Vec<f64>; 3]) -> Vec<f64> {
    let count = parts.iter().map(Vec::len).max().unwrap_or_default();
    let mut sum = vec![0.; count];
    for part in &parts {
        for (value, added) in sum.iter_mut().rev().zip(part.iter().rev()) {
            *value += added;
        }
    }
    sum
}

/// The poles and zeros of a PID controller, in s or for steps of a time.
pub fn shape(controller: &Controller, sample: Option<f64>) -> Zpk {
    let has_integral = controller.integral != 0.;
    let has_derivative = controller.derivative != 0.;
    let one = vec![1.];
    let (proportional, integral, derivative, integrator, filter) = match sample {
        None => (
            controller.proportional,
            vec![controller.integral],
            vec![controller.derivative, 0.],
            vec![1., 0.],
            vec![controller.filter, 1.],
        ),
        Some(sample) => {
            let steps = Steps::of(controller, Limits::default(), sample);
            let [stays, change] = steps.derivative;
            (
                steps.proportional,
                steps.integral.to_vec(),
                vec![change, -change],
                vec![1., -1.],
                vec![1., -stays],
            )
        }
    };
    let integrator = if has_integral {
        integrator
    } else {
        one.clone()
    };
    let filter = if has_derivative { filter } else { one };
    let below = times(&integrator, &filter);
    let above = sum([
        times(&below, &[proportional]),
        if has_integral {
            times(&integral, &filter)
        } else {
            vec![0.]
        },
        if has_derivative {
            times(&derivative, &integrator)
        } else {
            vec![0.]
        },
    ]);
    Zpk::of(&above, &below)
}

/// A controller that never stops to calculate.
pub fn continuous(controller: &Controller, frequency: f64) -> Complex {
    let s = complex(0., frequency);
    let filter = Complex::from(1.) + s * controller.filter.into();
    Complex::from(controller.proportional)
        + Complex::from(controller.integral) / s
        + s * controller.derivative.into() / filter
}

impl Pid {
    pub fn new(steps: Steps) -> Self {
        Self {
            steps,
            integral: 0.,
            derivative: 0.,
            last_error: 0.,
            last_measured: None,
        }
    }

    pub fn step(&mut self, reference: f64, measured: f64) -> f64 {
        let steps = &self.steps;
        let error = reference - measured;
        let change = if steps.is_on_measurement {
            self.last_measured.unwrap_or(measured) - measured
        } else {
            error - self.last_error
        };
        let [stays, added] = steps.derivative;
        self.derivative = stays * self.derivative + added * change;
        let growth = steps.integral[0] * error + steps.integral[1] * self.last_error;
        let others = steps.proportional * error + self.derivative;
        let wanted = others + self.integral + growth;
        let output = steps.limits.clamp(wanted);
        // An integral that grows while the output is at its limit would take
        // as long to shrink again, and the plant would overshoot.
        let winds_up = (wanted > output && growth > 0.) || (wanted < output && growth < 0.);
        if !winds_up {
            self.integral += growth;
        }
        self.last_error = error;
        self.last_measured = Some(measured);
        steps.limits.clamp(others + self.integral)
    }
}
