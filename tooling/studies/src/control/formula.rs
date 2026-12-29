//! Reads transfer functions that a person types, such as `10/(s*(s+2))`.

use crate::Result;

/// Longer formulas are not typed by hand.
const MOST_LETTERS: usize = 400;
const MOST_POWER: usize = 16;

/// One polynomial divided by another. The highest powers come first.
#[derive(Clone, Debug, PartialEq)]
pub struct Rational {
    pub numerator: Vec<f64>,
    pub denominator: Vec<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Formula {
    pub value: Rational,
    /// Whether it is written in z, for steps, instead of in s.
    pub is_sampled: bool,
}

pub fn times(one: &[f64], other: &[f64]) -> Vec<f64> {
    let mut product = vec![0.; one.len() + other.len() - 1];
    for (index, left) in one.iter().enumerate() {
        for (place, right) in other.iter().enumerate() {
            product[index + place] += left * right;
        }
    }
    product
}

fn plus(one: &[f64], other: &[f64], factor: f64) -> Vec<f64> {
    let count = one.len().max(other.len());
    let at = |values: &[f64], index: usize| {
        let missing = count - values.len();
        index.checked_sub(missing).map_or(0., |index| values[index])
    };
    trimmed(
        (0..count)
            .map(|index| at(one, index) + factor * at(other, index))
            .collect(),
    )
}

/// Without zeros in front, but with at least one number.
fn trimmed(values: Vec<f64>) -> Vec<f64> {
    let zeros = values.iter().take_while(|value| **value == 0.).count();
    values[zeros.min(values.len() - 1)..].to_vec()
}

impl Rational {
    fn constant(value: f64) -> Self {
        Self {
            numerator: vec![value],
            denominator: vec![1.],
        }
    }

    fn is_zero(&self) -> bool {
        self.numerator.iter().all(|value| *value == 0.)
    }

    fn times(&self, other: &Self) -> Self {
        Self {
            numerator: trimmed(times(&self.numerator, &other.numerator)),
            denominator: times(&self.denominator, &other.denominator),
        }
    }

    fn over(&self, other: &Self) -> Result<Self> {
        if other.is_zero() {
            return Err("The formula divides by zero.".into());
        }
        Ok(self.times(&Self {
            numerator: other.denominator.clone(),
            denominator: other.numerator.clone(),
        }))
    }

    fn plus(&self, other: &Self, factor: f64) -> Self {
        // Blocks side by side often share their denominator, which must not
        // be counted twice.
        if self.denominator == other.denominator {
            return Self {
                numerator: plus(&self.numerator, &other.numerator, factor),
                denominator: self.denominator.clone(),
            };
        }
        Self {
            numerator: plus(
                &times(&self.numerator, &other.denominator),
                &times(&other.numerator, &self.denominator),
                factor,
            ),
            denominator: times(&self.denominator, &other.denominator),
        }
    }

    /// This block with another one that leads its output back.
    fn feedback(&self, back: &Self) -> Result<Self> {
        let denominator = plus(
            &times(&self.denominator, &back.denominator),
            &times(&self.numerator, &back.numerator),
            1.,
        );
        if denominator.iter().all(|value| *value == 0.) {
            return Err("The formula divides by zero.".into());
        }
        Ok(Self {
            numerator: trimmed(times(&self.numerator, &back.denominator)),
            denominator,
        })
    }
}

struct Reader {
    letters: Vec<char>,
    at: usize,
    variable: Option<char>,
}

pub fn read(text: &str) -> Result<Formula> {
    let mut letters = Vec::new();
    for letter in text.chars().filter(|letter| !letter.is_whitespace()) {
        match letter {
            '−' | '–' => letters.push('-'),
            '·' | '×' => letters.push('*'),
            '²' => letters.extend(['^', '2']),
            '³' => letters.extend(['^', '3']),
            '[' | '{' => letters.push('('),
            ']' | '}' => letters.push(')'),
            _ => letters.push(letter.to_ascii_lowercase()),
        }
    }
    if letters.is_empty() {
        return Err("Type a formula, such as 10/(s*(s+2)).".into());
    }
    if letters.len() > MOST_LETTERS {
        return Err("The formula is too long.".into());
    }
    let mut reader = Reader {
        letters,
        at: 0,
        variable: None,
    };
    let value = reader.sum()?;
    if let Some(letter) = reader.peek() {
        return Err(format!("“{letter}” does not belong there in the formula."));
    }
    let values = value.numerator.iter().chain(&value.denominator);
    if !values.clone().all(|value| value.is_finite()) {
        return Err("The numbers in the formula are too large.".into());
    }
    Ok(Formula {
        value,
        is_sampled: reader.variable == Some('z'),
    })
}

impl Reader {
    fn peek(&self) -> Option<char> {
        self.letters.get(self.at).copied()
    }

    fn take(&mut self, wanted: char) -> bool {
        let is_there = self.peek() == Some(wanted);
        self.at += usize::from(is_there);
        is_there
    }

    fn sum(&mut self) -> Result<Rational> {
        let mut sum = self.product()?;
        loop {
            let factor = if self.take('+') {
                1.
            } else if self.take('-') {
                -1.
            } else {
                return Ok(sum);
            };
            sum = limited(sum.plus(&self.product()?, factor))?;
        }
    }

    fn product(&mut self) -> Result<Rational> {
        let mut product = self.signed()?;
        let mut is_divided = false;
        loop {
            product = if self.take('*') {
                is_divided = false;
                product.times(&self.signed()?)
            } else if self.take('/') {
                is_divided = true;
                product.over(&self.signed()?)?
            } else if self
                .peek()
                .is_some_and(|next| next == '(' || next.is_ascii_alphanumeric())
            {
                if is_divided {
                    // People mean different things by 10/s(s+2).
                    return Err(
                        "Put brackets around everything below the line, as in 10/(s*(s+2)).".into(),
                    );
                }
                product.times(&self.power()?)
            } else {
                return Ok(product);
            };
            product = limited(product)?;
        }
    }

    fn signed(&mut self) -> Result<Rational> {
        let mut sign = 1.;
        loop {
            if self.take('-') {
                sign = -sign;
            } else if !self.take('+') {
                break;
            }
        }
        Ok(self.power()?.times(&Rational::constant(sign)))
    }

    fn power(&mut self) -> Result<Rational> {
        let base = self.atom()?;
        if !self.take('^') {
            return Ok(base);
        }
        let is_bracketed = self.take('(');
        let is_below = self.take('-');
        let power = self.number()?;
        if is_bracketed && !self.take(')') {
            return Err("A bracket is not closed in the formula.".into());
        }
        if power.fract() != 0. || power > MOST_POWER as f64 {
            return Err(format!(
                "Powers have to be whole numbers up to {MOST_POWER}."
            ));
        }
        let mut result = Rational::constant(1.);
        for _ in 0..power as usize {
            result = limited(result.times(&base))?;
        }
        if is_below {
            Rational::constant(1.).over(&result)
        } else {
            Ok(result)
        }
    }

    fn number(&mut self) -> Result<f64> {
        let start = self.at;
        while let Some(letter) = self.peek() {
            let is_exponent = letter == 'e'
                && self.at > start
                && match self.letters.get(self.at + 1) {
                    Some('+' | '-') => self
                        .letters
                        .get(self.at + 2)
                        .is_some_and(char::is_ascii_digit),
                    Some(next) => next.is_ascii_digit(),
                    None => false,
                };
            if is_exponent {
                self.at += 2;
            } else if letter.is_ascii_digit() || letter == '.' {
                self.at += 1;
            } else {
                break;
            }
        }
        let text: String = self.letters[start..self.at].iter().collect();
        text.parse()
            .map_err(|_| "A number is missing in the formula.".into())
    }

    fn atom(&mut self) -> Result<Rational> {
        let Some(letter) = self.peek() else {
            return Err("The formula stops too early.".into());
        };
        if letter.is_ascii_digit() || letter == '.' {
            return Ok(Rational::constant(self.number()?));
        }
        if self.take('(') {
            let inner = self.sum()?;
            return if self.take(')') {
                Ok(inner)
            } else {
                Err("A bracket is not closed in the formula.".into())
            };
        }
        let start = self.at;
        while self.peek().is_some_and(|next| next.is_ascii_alphabetic()) {
            self.at += 1;
        }
        let word: String = self.letters[start..self.at].iter().collect();
        match word.as_str() {
            "s" | "z" => {
                if self.variable.is_some_and(|variable| variable != letter) {
                    return Err("Use either s or z in a formula, not both.".into());
                }
                self.variable = Some(letter);
                Ok(Rational {
                    numerator: vec![1., 0.],
                    denominator: vec![1.],
                })
            }
            "feedback" => {
                if !self.take('(') {
                    return Err("Write feedback(G, H), or feedback(G).".into());
                }
                let forward = self.sum()?;
                let back = if self.take(',') {
                    self.sum()?
                } else {
                    Rational::constant(1.)
                };
                if !self.take(')') {
                    return Err("Write feedback(G, H), or feedback(G).".into());
                }
                limited(forward.feedback(&back)?)
            }
            "exp" | "e" => Err("Type a delay in its own field below, not in the formula.".into()),
            _ => Err(format!(
                "“{}” is not known in formulas. Use s or z, numbers, + − * / ^, brackets, and feedback(G, H).",
                if word.is_empty() {
                    letter.to_string()
                } else {
                    word
                }
            )),
        }
    }
}

fn limited(value: Rational) -> Result<Rational> {
    if value.numerator.len().max(value.denominator.len()) > MOST_POWER + 1 {
        return Err(format!("The formula has more than {MOST_POWER} powers."));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reads_what_people_type() {
        for (text, numerator, denominator) in [
            ("10/(s*(s+2))", vec![10.], vec![1., 2., 0.]),
            ("10 / (s(s + 2))", vec![10.], vec![1., 2., 0.]),
            ("(2s+1)/(s²+0.5s+4)", vec![2., 1.], vec![1., 0.5, 4.]),
            ("-3e-1*s^-1", vec![-0.3], vec![1., 0.]),
            ("1/(s+1) + 2/(s+1)", vec![3.], vec![1., 1.]),
            ("1/(s+1) + 1/s", vec![2., 1.], vec![1., 1., 0.]),
            ("feedback(4/(s+1), 2)", vec![4.], vec![1., 9.]),
            ("feedback(1/s)", vec![1.], vec![1., 1.]),
        ] {
            let formula = read(text).unwrap();
            assert_eq!(formula.value.numerator, numerator, "{text}");
            assert_eq!(formula.value.denominator, denominator, "{text}");
            assert!(!formula.is_sampled);
        }
        assert!(read("0.1/(z-0.9)").unwrap().is_sampled);
    }

    #[test]
    fn test_says_what_is_wrong() {
        for (text, part) in [
            ("", "Type a formula"),
            ("10/s(s+2)", "brackets"),
            ("1/(s+2", "not closed"),
            ("1/(s-s)", "divides by zero"),
            ("s + z", "not both"),
            ("exp(-s)", "delay"),
            ("3 + x", "“x”"),
            ("1/(s+", "too early"),
            ("s^2.5", "whole"),
            ("(s+1)^16*s", "powers"),
            ("1/s)", "does not belong"),
            ("1e999*s", "too large"),
        ] {
            let problem = read(text).unwrap_err();
            assert!(problem.contains(part), "{text}: {problem}");
        }
    }
}
