//! The little linear algebra that control needs.

use std::ops::{Add, Div, Mul, Sub};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Complex {
    pub re: f64,
    pub im: f64,
}

pub fn complex(re: f64, im: f64) -> Complex {
    Complex { re, im }
}

impl Complex {
    pub fn turn(angle: f64) -> Self {
        complex(angle.cos(), angle.sin())
    }

    pub fn abs(self) -> f64 {
        self.re.hypot(self.im)
    }

    pub fn angle(self) -> f64 {
        self.im.atan2(self.re)
    }

    /// The logarithm, with an angle between -π and π.
    pub fn ln(self) -> Self {
        complex(self.abs().ln(), self.angle())
    }
}

impl From<f64> for Complex {
    fn from(re: f64) -> Self {
        complex(re, 0.)
    }
}

impl Add for Complex {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        complex(self.re + other.re, self.im + other.im)
    }
}

impl Sub for Complex {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        complex(self.re - other.re, self.im - other.im)
    }
}

impl Mul for Complex {
    type Output = Self;
    fn mul(self, other: Self) -> Self {
        complex(
            self.re * other.re - self.im * other.im,
            self.re * other.im + self.im * other.re,
        )
    }
}

impl Div for Complex {
    type Output = Self;
    fn div(self, other: Self) -> Self {
        let size = other.re * other.re + other.im * other.im;
        complex(
            (self.re * other.re + self.im * other.im) / size,
            (self.im * other.re - self.re * other.im) / size,
        )
    }
}

/// The value of a polynomial whose highest power comes first.
pub fn polynomial(coefficients: &[f64], at: Complex) -> Complex {
    coefficients
        .iter()
        .fold(Complex::default(), |sum, next| sum * at + (*next).into())
}

/// The roots of a polynomial, found together (Durand and Kerner).
pub fn roots(coefficients: &[f64]) -> Vec<Complex> {
    let first = coefficients.iter().position(|value| *value != 0.);
    let last = coefficients.iter().rposition(|value| *value != 0.);
    let (Some(first), Some(last)) = (first, last) else {
        return Vec::new();
    };
    // Zeros at the end are roots at zero, which can be told exactly.
    let mut found = vec![Complex::default(); coefficients.len() - 1 - last];
    let coefficients = &coefficients[first..=last];
    let count = coefficients.len() - 1;
    if count == 0 {
        return found;
    }
    // The roots are looked for in a unit of their usual size.
    let size = (coefficients[count] / coefficients[0])
        .abs()
        .powf(1. / count as f64);
    let monic: Vec<_> = coefficients
        .iter()
        .enumerate()
        .map(|(power, value)| value / coefficients[0] / size.powi(power as i32))
        .collect();
    let bound = 1. + monic[1..].iter().fold(0_f64, |most, it| most.max(it.abs()));
    let mut roots: Vec<_> = (0..count)
        .map(|index| {
            let start = Complex::turn(0.4 + index as f64 * std::f64::consts::TAU / count as f64);
            start * (bound.min(1e6) / 2.).into()
        })
        .collect();
    for _ in 0..500 {
        let mut moved = 0_f64;
        for index in 0..count {
            let others = (0..count).filter(|other| *other != index);
            let product = others.fold(Complex::from(1.), |product, other| {
                product * (roots[index] - roots[other])
            });
            let step = polynomial(&monic, roots[index]) / product;
            if step.re.is_finite() && step.im.is_finite() {
                roots[index] = roots[index] - step;
                moved = moved.max(step.abs());
            }
        }
        if moved < 1e-14 {
            break;
        }
    }
    found.extend(roots.into_iter().map(|root| root * size.into()));
    found
}

/// A matrix, row by row.
#[derive(Clone, Debug, PartialEq)]
pub struct Matrix {
    pub rows: usize,
    pub columns: usize,
    pub data: Vec<f64>,
}

impl Matrix {
    pub fn zero(rows: usize, columns: usize) -> Self {
        Self {
            rows,
            columns,
            data: vec![0.; rows * columns],
        }
    }

    pub fn unit(size: usize) -> Self {
        let mut unit = Self::zero(size, size);
        for index in 0..size {
            *unit.at(index, index) = 1.;
        }
        unit
    }

    pub fn at(&mut self, row: usize, column: usize) -> &mut f64 {
        &mut self.data[row * self.columns + column]
    }

    pub fn get(&self, row: usize, column: usize) -> f64 {
        self.data[row * self.columns + column]
    }

    pub fn row(&self, row: usize) -> &[f64] {
        &self.data[row * self.columns..(row + 1) * self.columns]
    }

    pub fn times(&self, other: &Self) -> Self {
        let mut product = Self::zero(self.rows, other.columns);
        for row in 0..self.rows {
            for (middle, left) in self.row(row).iter().enumerate() {
                for column in 0..other.columns {
                    *product.at(row, column) += left * other.get(middle, column);
                }
            }
        }
        product
    }

    pub fn times_vector(&self, vector: &[f64]) -> Vec<f64> {
        (0..self.rows)
            .map(|row| dot(self.row(row), vector))
            .collect()
    }

    pub fn plus(&self, other: &Self, factor: f64) -> Self {
        let data = self.data.iter().zip(&other.data);
        Self {
            data: data.map(|(one, other)| one + factor * other).collect(),
            ..*self
        }
    }

    pub fn flipped(&self) -> Self {
        let mut flipped = Self::zero(self.columns, self.rows);
        for row in 0..self.rows {
            for column in 0..self.columns {
                *flipped.at(column, row) = self.get(row, column);
            }
        }
        flipped
    }

    /// The matrix as an exponent of e, by halving it until a series is exact.
    pub fn exponential(&self) -> Self {
        let size = self.data.iter().fold(0_f64, |most, it| most.max(it.abs())) * self.rows as f64;
        let halvings = (size.max(1e-12).log2().ceil() + 4.).clamp(0., 60.) as i32;
        let small = Self::zero(self.rows, self.rows).plus(self, 0.5_f64.powi(halvings));
        let mut sum = Self::unit(self.rows);
        let mut term = Self::unit(self.rows);
        for power in 1..12 {
            term = term.times(&small);
            term.data.iter_mut().for_each(|it| *it /= f64::from(power));
            sum = sum.plus(&term, 1.);
        }
        for _ in 0..halvings {
            sum = sum.times(&sum);
        }
        sum
    }
}

pub fn dot(one: &[f64], other: &[f64]) -> f64 {
    one.iter().zip(other).map(|(one, other)| one * other).sum()
}

/// Solves linear equations with one right side by elimination.
pub fn solve<T>(mut rows: Vec<Vec<T>>, size_of: impl Fn(T) -> f64) -> Option<Vec<T>>
where
    T: Copy + Sub<Output = T> + Mul<Output = T> + Div<Output = T>,
{
    let count = rows.len();
    for column in 0..count {
        let best = (column..count)
            .max_by(|a, b| size_of(rows[*a][column]).total_cmp(&size_of(rows[*b][column])))?;
        if size_of(rows[best][column]) < 1e-300 {
            return None;
        }
        rows.swap(column, best);
        let pivot = rows[column].clone();
        for row in rows.iter_mut().skip(column + 1) {
            let factor = row[column] / pivot[column];
            for (value, above) in row.iter_mut().zip(&pivot).skip(column) {
                *value = *value - factor * *above;
            }
        }
    }
    let mut solution: Vec<T> = rows.iter().map(|row| row[count]).collect();
    for index in (0..count).rev() {
        for later in index + 1..count {
            solution[index] = solution[index] - rows[index][later] * solution[later];
        }
        solution[index] = solution[index] / rows[index][index];
    }
    Some(solution)
}
