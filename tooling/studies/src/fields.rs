//! The values of a study that a person changes. Showing, typing, and sliding
//! all work on the same description of a value.

use serde::{Deserialize, Serialize};

use crate::Result;

/// A value with its place in the panel.
pub struct Field<'a> {
    pub section: usize,
    pub row: usize,
    pub name: &'static str,
    pub kind: Kind<'a>,
}

type Choose<'a> = Box<dyn FnOnce(usize) + 'a>;

type Setter<'a> = Box<dyn FnOnce(&str) -> Result<()> + 'a>;

pub enum Kind<'a> {
    Number {
        value: &'a mut f64,
        unit: &'static str,
        allowed: [f64; 2],
    },
    Whole {
        value: &'a mut usize,
        allowed: [usize; 2],
    },
    /// A number, or a word that stands for not having one.
    Optional {
        value: &'a mut Option<f64>,
        unit: &'static str,
        allowed: [f64; 2],
        none: &'static str,
    },
    Switch(&'a mut bool),
    Choice {
        names: Vec<&'static str>,
        chosen: usize,
        choose: Choose<'a>,
    },
    Numbers(&'a mut Vec<f64>),
    /// Something with a notation of its own.
    Typed {
        text: String,
        set: Setter<'a>,
    },
}

#[derive(Debug, Serialize)]
pub struct ShownField {
    row: usize,
    name: &'static str,
    #[serde(flatten)]
    kind: ShownKind,
    can_slide: bool,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ShownKind {
    Text {
        text: String,
    },
    Switch {
        is_on: bool,
    },
    Choice {
        choices: Vec<&'static str>,
        chosen: usize,
    },
}

/// Moves a value between two limits.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slider {
    pub section: usize,
    pub row: usize,
    pub lowest: f64,
    pub highest: f64,
}

/// Four digits, without zeros at the end.
pub fn rounded(value: f64) -> String {
    if value == 0. || !value.is_finite() {
        return if value == 0. {
            "0".into()
        } else {
            value.to_string()
        };
    }
    let size = value.abs().log10().floor() as i32;
    if !(-4..7).contains(&size) {
        return format!("{value:.3e}");
    }
    let digits = (3 - size).max(0) as usize;
    let text = format!("{value:.digits$}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').into()
    } else {
        text
    }
}

pub fn with_unit(value: f64, unit: &str) -> String {
    match unit {
        "" => rounded(value),
        "°" | "%" => format!("{}{unit}", rounded(value)),
        _ => format!("{} {unit}", rounded(value)),
    }
}

/// Reads a number that may have a unit behind it.
pub fn parse(text: &str) -> Result<f64> {
    let text = text.trim().replace(',', ".").replace('−', "-");
    let end = text
        .char_indices()
        .take_while(|(index, letter)| {
            let is_exponent = matches!(letter, 'e' | 'E')
                && text[index + 1..]
                    .starts_with(|next: char| next.is_ascii_digit() || "+-".contains(next));
            letter.is_ascii_digit() || matches!(letter, '.' | '-' | '+') || is_exponent
        })
        .last()
        .map_or(0, |(index, letter)| index + letter.len_utf8());
    let number: f64 = text[..end]
        .parse()
        .map_err(|_| format!("“{text}” is not a number."))?;
    if number.is_finite() && number.abs() < 1e12 {
        Ok(number)
    } else {
        Err(format!("{number} is too large."))
    }
}

fn check(name: &str, value: f64, [lowest, highest]: [f64; 2]) -> Result<f64> {
    if (lowest..=highest).contains(&value) {
        return Ok(value);
    }
    Err(format!(
        "{name} has to be between {} and {}.",
        rounded(lowest),
        rounded(highest)
    ))
}

impl Field<'_> {
    pub fn show(self) -> ShownField {
        let can_slide = matches!(&self.kind, Kind::Number { .. } | Kind::Whole { .. });
        let text = |text: String| ShownKind::Text { text };
        let kind = match self.kind {
            Kind::Number { value, unit, .. } => text(with_unit(*value, unit)),
            Kind::Whole { value, .. } => text(value.to_string()),
            Kind::Optional {
                value, unit, none, ..
            } => text(value.map_or(none.into(), |value| with_unit(value, unit))),
            Kind::Switch(value) => ShownKind::Switch { is_on: *value },
            Kind::Choice { names, chosen, .. } => ShownKind::Choice {
                choices: names,
                chosen,
            },
            Kind::Numbers(values) => {
                let numbers: Vec<_> = values.iter().map(|value| rounded(*value)).collect();
                text(numbers.join("  "))
            }
            Kind::Typed { text: typed, .. } => text(typed),
        };
        ShownField {
            row: self.row,
            name: self.name,
            kind,
            can_slide,
        }
    }

    /// Whether the value is within its limits.
    pub fn check(self) -> Result<()> {
        match self.kind {
            Kind::Number { value, allowed, .. } => check(self.name, *value, allowed)?,
            Kind::Whole { value, allowed } => {
                check(self.name, *value as f64, allowed.map(|limit| limit as f64))?
            }
            Kind::Optional {
                value: Some(value),
                allowed,
                ..
            } => check(self.name, *value, allowed)?,
            _ => return Ok(()),
        };
        Ok(())
    }

    pub fn number(&self) -> Option<(f64, &'static str)> {
        match &self.kind {
            Kind::Number { value, unit, .. } => Some((**value, unit)),
            Kind::Whole { value, .. } => Some((**value as f64, "")),
            _ => None,
        }
    }

    pub fn set(self, text: &str) -> Result<()> {
        let is = |word: &str| text.trim().is_empty() || text.trim().eq_ignore_ascii_case(word);
        match self.kind {
            Kind::Number { value, allowed, .. } => {
                *value = check(self.name, parse(text)?, allowed)?;
            }
            Kind::Whole { value, allowed } => {
                let allowed = allowed.map(|limit| limit as f64);
                *value = check(self.name, parse(text)?.round(), allowed)? as usize;
            }
            Kind::Optional {
                value,
                none,
                allowed,
                ..
            } => {
                *value = if is(none) {
                    None
                } else {
                    Some(check(self.name, parse(text)?, allowed)?)
                };
            }
            Kind::Switch(value) => *value = text == "1",
            Kind::Choice { names, choose, .. } => {
                let chosen = text.parse().ok().filter(|index| *index < names.len());
                choose(chosen.ok_or("There is no such choice.")?);
            }
            Kind::Numbers(values) => {
                let words = text.split(|letter: char| letter.is_whitespace() || letter == ';');
                let read: Result<Vec<_>> =
                    words.filter(|word| !word.is_empty()).map(parse).collect();
                *values = read?;
            }
            Kind::Typed { set, .. } => set(text)?,
        }
        Ok(())
    }

    /// Where a slider for the value begins and ends.
    pub fn range(&self) -> Option<[f64; 2]> {
        let (value, _) = self.number()?;
        let allowed = match &self.kind {
            Kind::Number { allowed, .. } => *allowed,
            Kind::Whole { allowed, .. } => allowed.map(|limit| limit as f64),
            _ => return None,
        };
        // Limits that are close are the best range. Others only prevent errors.
        if allowed[1] - allowed[0] <= 200. {
            return Some(allowed);
        }
        let wide = if value == 0. {
            [-1., 1.]
        } else {
            [value.min(0.), value.max(0.) + value.abs()]
        };
        Some([wide[0].max(allowed[0]), wide[1].min(allowed[1])])
    }
}
