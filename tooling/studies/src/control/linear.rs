//! Poles, zeros, and a gain: how controllers and loops look in the domain of
//! Laplace (s), and for steps in time (z).

use serde::{Deserialize, Serialize};

use super::{formula::times, plant::Transfer};
use crate::{
    Result,
    numbers::{Complex, complex, dot, roots},
};

/// A real root, or a pair that mirrors each other.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Root {
    pub re: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub im: Option<f64>,
}

impl Root {
    pub fn real(re: f64) -> Self {
        Self { re, im: None }
    }

    pub fn both(self) -> impl Iterator<Item = Complex> {
        let im = self.im.unwrap_or_default();
        let other = self.im.map(|im| complex(self.re, -im));
        std::iter::once(complex(self.re, im)).chain(other)
    }

    pub fn upper(self) -> Complex {
        complex(self.re, self.im.unwrap_or_default())
    }

    /// The pair or the real root that a point stands for.
    pub fn at(point: Complex, is_pair: bool) -> Self {
        Self {
            re: tidy(point.re),
            im: is_pair.then(|| tidy(point.im.abs())),
        }
    }
}

/// Six digits. Fewer would move the roots of short steps, which are all close
/// to one.
pub fn tidy(value: f64) -> f64 {
    format!("{value:.5e}").parse().unwrap_or(value)
}

pub fn all(roots: &[Root]) -> Vec<Complex> {
    roots.iter().flat_map(|root| root.both()).collect()
}

/// Joins the roots of a polynomial to pairs.
fn paired(roots: &[Complex]) -> Vec<Root> {
    let is_real = |root: &Complex| root.im.abs() <= 1e-5 * root.abs();
    let kept = roots.iter().filter(|root| is_real(root) || root.im > 0.);
    kept.map(|root| Root::at(*root, !is_real(root))).collect()
}

pub fn roots_text(roots: &[Root]) -> String {
    if roots.is_empty() {
        return "None".into();
    }
    let texts = roots.iter().map(|root| match root.im {
        Some(im) => format!("{}±{im}i", root.re),
        None => root.re.to_string(),
    });
    texts.collect::<Vec<_>>().join(", ")
}

/// Reads roots such as `-1, -2±3i`.
pub fn read_roots(text: &str) -> Result<Vec<Root>> {
    let text: String = text
        .chars()
        .filter(|letter| !letter.is_whitespace())
        .map(|letter| match letter {
            '−' | '–' => '-',
            'j' | 'I' | 'J' => 'i',
            _ => letter,
        })
        .collect();
    if text.is_empty() || text.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut read: Vec<(Root, bool)> = Vec::new();
    for word in text.split([',', ';']).filter(|word| !word.is_empty()) {
        let wrong = || format!("“{word}” is not a pole or zero. Type them as in -1, -2±3i.");
        let number = |text: &str| -> Result<f64> {
            let value: f64 = text.parse().map_err(|_| wrong())?;
            if value.abs() < 1e9 {
                Ok(value)
            } else {
                Err(wrong())
            }
        };
        let Some(pair) = word.strip_suffix('i') else {
            read.push((Root::real(number(word)?), false));
            continue;
        };
        let pair = pair.replace("+-", "±").replace("+/-", "±");
        let bytes = pair.as_bytes();
        let split = pair
            .char_indices()
            .filter(|(index, letter)| {
                let follows_exponent =
                    *index > 0 && matches!(bytes.get(index - 1), Some(b'e' | b'E'));
                *index > 0 && matches!(letter, '+' | '-' | '±') && !follows_exponent
            })
            .next_back();
        let (re, sign, im) = match split {
            Some((index, sign)) => (
                number(&pair[..index])?,
                sign,
                &pair[index + sign.len_utf8()..],
            ),
            None => (0., '+', pair.trim_start_matches(['±', '+'])),
        };
        let im = if im.is_empty() { 1. } else { number(im)? };
        let is_lower = sign == '-' || im < 0.;
        let root = Root {
            re,
            im: Some(im.abs()),
        };
        // Someone who types both halves of a pair means one pair.
        let other = read
            .iter()
            .position(|(other, was_lower)| *other == root && *was_lower != is_lower);
        if sign != '±' && other.is_some() {
            continue;
        }
        read.push((root, is_lower));
    }
    Ok(read.into_iter().map(|(root, _)| root).collect())
}

/// A gain, zeros, and poles.
#[derive(Clone, Debug, Default)]
pub struct Zpk {
    pub gain: f64,
    pub zeros: Vec<Complex>,
    pub poles: Vec<Complex>,
}

/// More steps of delay than this hide everything else in a plot.
const MOST_DELAY: usize = 12;

impl Zpk {
    pub fn of(numerator: &[f64], denominator: &[f64]) -> Self {
        let first = |values: &[f64]| {
            let first = values.iter().find(|value| **value != 0.);
            first.copied().unwrap_or_default()
        };
        Self {
            gain: first(numerator) / first(denominator),
            zeros: roots(numerator),
            poles: roots(denominator),
        }
    }

    pub fn at(&self, point: Complex) -> Complex {
        let product = |roots: &[Complex]| {
            roots
                .iter()
                .fold(Complex::from(1.), |product, root| product * (point - *root))
        };
        product(&self.zeros) / product(&self.poles) * self.gain.into()
    }

    pub fn times(mut self, other: Self) -> Self {
        self.gain *= other.gain;
        self.zeros.extend(other.zeros);
        self.poles.extend(other.poles);
        self
    }

    /// The plant, in s or for steps of a time. Nothing if its delay is too
    /// long to show.
    pub fn of_plant(plant: &Transfer, sample: Option<f64>) -> Option<Self> {
        let Some(sample) = sample else {
            let mut shape = Self::of(&plant.numerator, &plant.denominator);
            if plant.delay > 0. {
                // Padé's approximation, close to a delay for slow waves.
                let delay = plant.delay;
                let powers = [delay.powi(3), 12. * delay * delay, 60. * delay, 120.];
                let below = powers;
                let above = [-powers[0], powers[1], -powers[2], powers[3]];
                shape = shape.times(Self::of(&above, &below));
            }
            return Some(shape);
        };
        let delay = (plant.delay / sample).round() as usize;
        if delay > MOST_DELAY {
            return None;
        }
        let mut shape = if plant.sample.is_some() {
            Self::of(&plant.numerator, &plant.denominator)
        } else {
            let turned = plant.poles().into_iter();
            let poles: Vec<_> = turned
                .map(|pole| Complex::turn(pole.im * sample) * (pole.re * sample).exp().into())
                .collect();
            let denominator = expanded(&poles);
            // The first answers to one pulse tell the numerator.
            let sampled = plant.sampled(sample);
            let mut state = sampled.b.clone();
            let answers: Vec<_> = (0..poles.len())
                .map(|_| {
                    let answer = dot(&sampled.c, &state);
                    state = sampled.a.times_vector(&state);
                    answer
                })
                .collect();
            let numerator: Vec<_> = (0..answers.len())
                .map(|index| {
                    let parts = (0..=index).map(|step| denominator[step] * answers[index - step]);
                    parts.sum()
                })
                .collect();
            let largest = numerator
                .iter()
                .fold(0_f64, |most, it: &f64| most.max(it.abs()));
            let numerator: Vec<_> = numerator
                .into_iter()
                .map(|value| {
                    if value.abs() < 1e-9 * largest {
                        0.
                    } else {
                        value
                    }
                })
                .collect();
            Self {
                poles,
                ..Self::of(&numerator, &[1.])
            }
        };
        shape.poles.extend(vec![Complex::default(); delay]);
        Some(shape)
    }

    /// Where the poles go if this loop is closed with a gain, starting from a
    /// guess for each (Durand and Kerner).
    pub fn closed_from(&self, gain: f64, start: &[Complex]) -> Vec<Complex> {
        let gain = gain * self.gain;
        let is_level = self.zeros.len() == self.poles.len();
        let lead = 1. + if is_level { gain } else { 0. };
        let size = start.iter().fold(1e-9_f64, |most, it| most.max(it.abs()));
        let product = |roots: &[Complex], at: Complex| {
            roots
                .iter()
                .fold(Complex::from(1.), |product, root| product * (at - *root))
        };
        // Roots that start in the same place, or all on the real axis, would
        // never part.
        let mut found: Vec<_> = start
            .iter()
            .enumerate()
            .map(|(index, root)| {
                let near = root.abs().max(1e-3 * size);
                *root + Complex::turn(0.4 + 2.4 * index as f64) * (1e-5 * near).into()
            })
            .collect();
        for _ in 0..200 {
            let mut moved = 0_f64;
            for index in 0..found.len() {
                let at = found[index];
                let others = (0..found.len()).filter(|other| *other != index);
                let apart = others.fold(Complex::from(lead), |apart, other| {
                    apart * (at - found[other])
                });
                let value = product(&self.poles, at) + product(&self.zeros, at) * gain.into();
                let step = value / apart;
                if step.re.is_finite() && step.im.is_finite() {
                    found[index] = at - step;
                    moved = moved.max(step.abs());
                }
            }
            if moved < 1e-12 * size {
                break;
            }
        }
        found
    }

    /// The poles of the closed loop.
    pub fn closed(&self) -> Vec<Complex> {
        let count = self.poles.len();
        let spare = count.saturating_sub(self.zeros.len()).max(1);
        let far = self.gain.abs().powf(1. / spare as f64).min(1e9);
        let size = self
            .poles
            .iter()
            .chain(&self.zeros)
            .fold(far, |most, root| most.max(root.abs()));
        let start: Vec<_> = (0..count)
            .map(|index| {
                let turn = 0.4 + index as f64 * std::f64::consts::TAU / count as f64;
                Complex::turn(turn) * (size * 0.7).into()
            })
            .collect();
        self.closed_from(1., &start)
    }
}

/// The polynomial with these roots, which come in pairs.
pub fn expanded(roots: &[Complex]) -> Vec<f64> {
    let mut product = vec![Complex::from(1.)];
    for root in roots {
        let mut next = product.clone();
        next.push(Complex::default());
        for (index, value) in product.iter().enumerate() {
            next[index + 1] = next[index + 1] - *value * *root;
        }
        product = next;
    }
    product.iter().map(|value| value.re).collect()
}

/// A controller that is given by its poles and zeros.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Compensator {
    pub gain: f64,
    #[serde(default)]
    pub zeros: Vec<Root>,
    #[serde(default)]
    pub poles: Vec<Root>,
    /// Whether the roots are in z instead of in s.
    #[serde(default)]
    pub is_sampled: bool,
}

/// A part of the controller with at most two poles, for one step:
/// `b0 + b1/z + b2/z²` over `1 + a1/z + a2/z²`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Section {
    pub b: [f64; 3],
    pub a: [f64; 2],
}

/// Something that a person can add to a controller.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Block {
    Integral,
    Lead,
    Lag,
    Notch,
    LowPass,
}

pub const BLOCKS: [(&str, &str); 5] = [
    ("integral", "Integral, for No Lasting Error"),
    ("lead", "Lead, for More Phase"),
    ("lag", "Lag, for Smaller Lasting Error"),
    ("notch", "Notch, against a Resonance"),
    ("low_pass", "Low Pass, against Noise"),
];

impl Compensator {
    pub fn of(shape: &Zpk, is_sampled: bool) -> Self {
        Self {
            gain: tidy(shape.gain),
            zeros: paired(&shape.zeros),
            poles: paired(&shape.poles),
            is_sampled,
        }
    }

    pub fn shape(&self) -> Zpk {
        Zpk {
            gain: self.gain,
            zeros: all(&self.zeros),
            poles: all(&self.poles),
        }
    }

    pub fn check(&self) -> Result<()> {
        let (above, below) = (all(&self.zeros).len(), all(&self.poles).len());
        if above > below {
            return Err(
                "The controller needs at least as many poles as zeros. Otherwise it would have to know the future. Add a fast pole."
                    .into(),
            );
        }
        if below > 10 {
            return Err("The controller can have at most ten poles.".into());
        }
        if self.gain == 0. {
            return Err("A controller with a gain of zero does nothing.".into());
        }
        Ok(())
    }

    /// The same controller for steps of a time (Tustin).
    pub fn stepped(&self, sample: f64) -> Zpk {
        let shape = self.shape();
        if self.is_sampled {
            return shape;
        }
        let rate = Complex::from(2. / sample);
        let turned = |root: &Complex| (rate + *root) / (rate - *root);
        let scaled = |roots: &[Complex]| {
            roots
                .iter()
                .fold(Complex::from(1.), |product, root| product * (rate - *root))
        };
        let mut zeros: Vec<_> = shape.zeros.iter().map(turned).collect();
        zeros.resize(shape.poles.len(), Complex::from(-1.));
        Zpk {
            gain: shape.gain * (scaled(&shape.zeros) / scaled(&shape.poles)).re,
            zeros,
            poles: shape.poles.iter().map(turned).collect(),
        }
    }

    /// Parts with two poles each. One long equation would lose the digits of
    /// roots that are close together.
    pub fn sections(&self, sample: f64) -> Vec<Section> {
        let shape = self.stepped(sample);
        let factors = |roots: &[Complex]| {
            let is_real = |root: &&Complex| root.im == 0.;
            let mut factors: Vec<[f64; 2]> = roots
                .iter()
                .filter(|root| root.im > 0.)
                .map(|root| [-2. * root.re, root.re * root.re + root.im * root.im])
                .collect();
            let reals: Vec<_> = roots.iter().filter(is_real).map(|root| root.re).collect();
            factors.extend(reals.chunks(2).map(|pair| match pair {
                [one, other] => [-(one + other), one * other],
                _ => [-pair[0], 0.],
            }));
            factors
        };
        // With fewer zeros than poles, the answer comes some steps later.
        let missing = shape.poles.len() - shape.zeros.len();
        let (above, below) = (factors(&shape.zeros), factors(&shape.poles));
        let count = above.len().max(below.len()).max(missing.div_ceil(2)).max(1);
        let mut sections: Vec<_> = (0..count)
            .map(|index| {
                let [b1, b2] = above.get(index).copied().unwrap_or_default();
                Section {
                    b: [1., b1, b2],
                    a: below.get(index).copied().unwrap_or_default(),
                }
            })
            .collect();
        for value in &mut sections[0].b {
            *value *= shape.gain;
        }
        let mut late = missing;
        for section in sections.iter_mut().rev() {
            while late > 0 && section.b[2] == 0. {
                section.b.rotate_right(1);
                late -= 1;
            }
        }
        sections
    }

    /// Adds a block that suits a loop with this speed, in rad/s. The gain at
    /// that speed stays the same.
    pub fn add(&mut self, block: Block, speed: f64, resonance: Option<f64>, sample: f64) {
        let pair = |speed: f64, damping: f64| Root {
            re: -damping * speed,
            im: Some(speed * (1. - damping * damping).sqrt()),
        };
        let (zeros, poles, at) = match block {
            Block::Integral => (vec![Root::real(-speed / 10.)], vec![Root::real(0.)], speed),
            Block::Lead => (
                vec![Root::real(-speed / 3.)],
                vec![Root::real(-speed * 3.)],
                speed,
            ),
            Block::Lag => (
                vec![Root::real(-speed / 10.)],
                vec![Root::real(-speed / 100.)],
                speed,
            ),
            Block::Notch => {
                let at = resonance.unwrap_or(speed * 3.);
                (
                    vec![pair(at, 0.1)],
                    vec![Root::real(-at), Root::real(-at)],
                    speed,
                )
            }
            Block::LowPass => (Vec::new(), vec![Root::real(-speed * 10.)], speed),
        };
        let turned = |root: Root| {
            if self.is_sampled {
                let turned = Complex::turn(root.im.unwrap_or_default() * sample)
                    * (root.re * sample).exp().into();
                Root::at(turned, root.im.is_some())
            } else {
                Root::at(root.upper(), root.im.is_some())
            }
        };
        let place = if self.is_sampled {
            Complex::turn(at * sample)
        } else {
            complex(0., at)
        };
        let before = self.shape().at(place).abs();
        self.zeros.extend(zeros.into_iter().map(turned));
        self.poles.extend(poles.into_iter().map(turned));
        let after = self.shape().at(place).abs();
        if before > 0. && after > 0. {
            self.gain = tidy(self.gain * before / after);
        }
    }

    /// The numerator and the denominator, to read.
    pub fn polynomials(&self) -> [Vec<f64>; 2] {
        let shape = self.shape();
        let above = times(&expanded(&shape.zeros), &[self.gain]);
        [above, expanded(&shape.poles)]
    }
}

/// A compensator at work. The exported code does the same steps.
#[derive(Clone, Debug)]
pub struct Stepper {
    sections: Vec<Section>,
    states: Vec<[f64; 2]>,
    sign: f64,
    limits: super::Limits,
}

impl Stepper {
    pub fn new(compensator: &Compensator, limits: super::Limits, sample: f64) -> Self {
        let sections = compensator.sections(sample);
        Self {
            states: vec![[0.; 2]; sections.len()],
            sections,
            sign: compensator.gain.signum(),
            limits,
        }
    }

    pub fn step(&mut self, reference: f64, measured: f64) -> f64 {
        let error = reference - measured;
        let mut value = error;
        let mut next = self.states.clone();
        for (section, state) in self.sections.iter().zip(&mut next) {
            let Section { b, a } = section;
            let output = b[0] * value + state[0];
            *state = [
                b[1] * value - a[0] * output + state[1],
                b[2] * value - a[1] * output,
            ];
            value = output;
        }
        let output = self.limits.clamp(value);
        // Memory that grows while the output is at its limit would take as
        // long to shrink again.
        let push = self.sign * error;
        let winds_up = (value > output && push > 0.) || (value < output && push < 0.);
        if !winds_up {
            self.states = next;
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_roots_are_read_and_shown() {
        let pair = Root {
            re: -2.,
            im: Some(3.),
        };
        for text in ["-1, -2±3i", "-1; -2 + 3i", "−1, -2+3j, -2-3j", "-1,-2-3i"] {
            assert_eq!(read_roots(text).unwrap(), [Root::real(-1.), pair], "{text}");
        }
        assert_eq!(roots_text(&[Root::real(-1.), pair]), "-1, -2±3i");
        assert_eq!(read_roots("none").unwrap(), []);
        assert_eq!(read_roots("1e-3+2e-1i").unwrap()[0].im, Some(0.2));
        assert_eq!(read_roots("i").unwrap()[0].im, Some(1.));
        assert!(read_roots("-1 -2").is_err());
        assert!(read_roots("abc").is_err());
    }

    #[test]
    fn test_steps_do_what_the_poles_say() {
        // A lead with a resonance, once in s and once for short steps.
        let compensator = Compensator {
            gain: 3.,
            zeros: read_roots("-1").unwrap(),
            poles: read_roots("-10, -2±20i").unwrap(),
            is_sampled: false,
        };
        let sample = 1e-3;
        let at = 15.;
        let wanted = compensator.shape().at(complex(0., at));
        let z = Complex::turn(at * sample);
        let stepped = compensator.stepped(sample).at(z);
        assert!((wanted - stepped).abs() < 1e-3 * wanted.abs());
        let back = Complex::from(1.) / z;
        let sections = compensator.sections(sample);
        let product = sections.iter().fold(Complex::from(1.), |product, part| {
            let above =
                Complex::from(part.b[0]) + back * part.b[1].into() + back * back * part.b[2].into();
            let below =
                Complex::from(1.) + back * part.a[0].into() + back * back * part.a[1].into();
            product * above / below
        });
        assert!((product - stepped).abs() < 1e-9 * stepped.abs());
    }

    #[test]
    fn test_poles_of_a_loop_are_found() {
        // s² + 2s + 10 has its roots at -1 ± 3i.
        let shape = Zpk::of(&[10.], &[1., 2., 0.]);
        let mut closed = shape.closed();
        closed.sort_by(|a, b| a.im.total_cmp(&b.im));
        assert!((closed[1] - complex(-1., 3.)).abs() < 1e-9, "{closed:?}");
        assert!((closed[0] - complex(-1., -3.)).abs() < 1e-9);
    }
}
