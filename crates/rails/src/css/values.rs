//! CSS values as the specs define them: lengths, percentages and math
//! functions (CSS Values 4), angles, and colors (CSS Color 4 and 5).

use cssparser::{ParseError, Parser, Token};
use gpui::Rgba;

pub(crate) type ParseResult<T> = Result<T, ParseError<()>>;

fn invalid<T>() -> ParseResult<T> {
    Err(ParseError::from_basic_kind(
        cssparser::BasicParseErrorKind::QualifiedRuleInvalid,
    ))
}

/// What relative lengths are relative to, where they're computed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Lengths {
    pub(crate) font_size: f32,
    pub(crate) root_font_size: f32,
    pub(crate) viewport_width: f32,
    pub(crate) viewport_height: f32,
}

impl Lengths {
    /// Pixels in `value` of `unit`, or `None` for a unit that isn't a length.
    pub(crate) fn pixels(&self, value: f32, unit: &str) -> Option<f32> {
        let unit = unit.to_ascii_lowercase();
        let scale = match unit.as_str() {
            "px" => 1.,
            "em" => self.font_size,
            "rem" => self.root_font_size,
            // The x-height and the advance of `0` aren't measured: half an em
            // is the specs' fallback for `ex`, and fonts are near it for `ch`.
            "ex" | "ch" => self.font_size * 0.5,
            "rex" | "rch" => self.root_font_size * 0.5,
            "cap" => self.font_size * 0.7,
            "ic" => self.font_size,
            "lh" => self.font_size * 1.2,
            "rlh" => self.root_font_size * 1.2,
            "vw" | "svw" | "lvw" | "dvw" | "vi" | "svi" | "lvi" | "dvi" => {
                self.viewport_width / 100.
            }
            "vh" | "svh" | "lvh" | "dvh" | "vb" | "svb" | "lvb" | "dvb" => {
                self.viewport_height / 100.
            }
            "vmin" | "svmin" | "lvmin" | "dvmin" => {
                self.viewport_width.min(self.viewport_height) / 100.
            }
            "vmax" | "svmax" | "lvmax" | "dvmax" => {
                self.viewport_width.max(self.viewport_height) / 100.
            }
            "cqw" | "cqi" => self.viewport_width / 100.,
            "cqh" | "cqb" => self.viewport_height / 100.,
            "cqmin" => self.viewport_width.min(self.viewport_height) / 100.,
            "cqmax" => self.viewport_width.max(self.viewport_height) / 100.,
            "in" => 96.,
            "cm" => 96. / 2.54,
            "mm" => 96. / 25.4,
            "q" => 96. / 101.6,
            "pt" => 96. / 72.,
            "pc" => 16.,
            _ => return None,
        };
        Some(value * scale)
    }
}

/// A length, or a share of the box it's measured against, as `calc()` and
/// the comparison functions put them together.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Length {
    /// `pixels` plus `percent`% of the basis.
    Linear {
        pixels: f32,
        percent: f32,
    },
    Sum(Vec<Length>),
    Scaled(Box<Length>, f32),
    Min(Vec<Length>),
    Max(Vec<Length>),
}

impl Length {
    pub(crate) const ZERO: Length = Length::Linear {
        pixels: 0.,
        percent: 0.,
    };

    pub(crate) fn px(pixels: f32) -> Self {
        Length::Linear {
            pixels,
            percent: 0.,
        }
    }

    pub(crate) fn percent(percent: f32) -> Self {
        Length::Linear {
            pixels: 0.,
            percent,
        }
    }

    /// The length in pixels, with percentages taken of `basis`.
    pub(crate) fn resolve(&self, basis: f32) -> f32 {
        match self {
            Length::Linear { pixels, percent } => pixels + percent / 100. * basis,
            Length::Sum(parts) => parts.iter().map(|part| part.resolve(basis)).sum(),
            Length::Scaled(length, factor) => length.resolve(basis) * factor,
            Length::Min(parts) => parts
                .iter()
                .map(|part| part.resolve(basis))
                .fold(f32::INFINITY, f32::min),
            Length::Max(parts) => parts
                .iter()
                .map(|part| part.resolve(basis))
                .fold(f32::NEG_INFINITY, f32::max),
        }
    }

    /// The length in pixels, when it doesn't depend on a basis.
    pub(crate) fn pixels(&self) -> Option<f32> {
        (!self.has_percentage()).then(|| self.resolve(0.))
    }

    pub(crate) fn has_percentage(&self) -> bool {
        match self {
            Length::Linear { percent, .. } => *percent != 0.,
            Length::Sum(parts) | Length::Min(parts) | Length::Max(parts) => {
                parts.iter().any(Length::has_percentage)
            }
            Length::Scaled(length, _) => length.has_percentage(),
        }
    }

    fn add(self, other: Length) -> Length {
        match (self, other) {
            (
                Length::Linear { pixels, percent },
                Length::Linear {
                    pixels: other_pixels,
                    percent: other_percent,
                },
            ) => Length::Linear {
                pixels: pixels + other_pixels,
                percent: percent + other_percent,
            },
            (Length::Sum(mut parts), other) => {
                parts.push(other);
                Length::Sum(parts)
            }
            (first, second) => Length::Sum(vec![first, second]),
        }
    }

    fn scale(self, factor: f32) -> Length {
        match self {
            Length::Linear { pixels, percent } => Length::Linear {
                pixels: pixels * factor,
                percent: percent * factor,
            },
            other => Length::Scaled(Box::new(other), factor),
        }
    }
}

/// A value of `calc()` and the other math functions, by its type.
#[derive(Clone, Debug, PartialEq)]
enum Numeric {
    Number(f32),
    Length(Length),
    /// An angle, in degrees.
    Angle(f32),
}

impl Numeric {
    fn add(self, other: Numeric, negate: bool) -> Option<Numeric> {
        let sign = if negate { -1. } else { 1. };
        match (self, other) {
            (Numeric::Number(first), Numeric::Number(second)) => {
                Some(Numeric::Number(first + sign * second))
            }
            (Numeric::Angle(first), Numeric::Angle(second)) => {
                Some(Numeric::Angle(first + sign * second))
            }
            (Numeric::Length(first), Numeric::Length(second)) => {
                Some(Numeric::Length(first.add(second.scale(sign))))
            }
            // `0` is a length in a sum of lengths, as in `calc(0 + 1px)`.
            (Numeric::Length(length), Numeric::Number(number))
            | (Numeric::Number(number), Numeric::Length(length))
                if number == 0. =>
            {
                Some(Numeric::Length(length))
            }
            _ => None,
        }
    }

    fn multiply(self, other: Numeric) -> Option<Numeric> {
        match (self, other) {
            (Numeric::Number(first), Numeric::Number(second)) => {
                Some(Numeric::Number(first * second))
            }
            (Numeric::Length(length), Numeric::Number(factor))
            | (Numeric::Number(factor), Numeric::Length(length)) => {
                Some(Numeric::Length(length.scale(factor)))
            }
            (Numeric::Angle(angle), Numeric::Number(factor))
            | (Numeric::Number(factor), Numeric::Angle(angle)) => {
                Some(Numeric::Angle(angle * factor))
            }
            _ => None,
        }
    }

    fn divide(self, divisor: Numeric) -> Option<Numeric> {
        let Numeric::Number(divisor) = divisor else {
            return None;
        };
        if divisor == 0. {
            return None;
        }
        self.multiply(Numeric::Number(1. / divisor))
    }
}

/// What a percentage means where a value is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Percentages {
    /// A share of a length, as in `width: 50%`.
    OfLength,
    /// A share of one, as in `opacity: 50%`.
    OfOne,
}

fn parse_numeric(
    input: &mut Parser,
    lengths: &Lengths,
    percentages: Percentages,
) -> ParseResult<Numeric> {
    let token = input.next()?.clone();
    match token {
        Token::Number { value, .. } => Ok(Numeric::Number(value)),
        Token::Percentage { unit_value, .. } => Ok(match percentages {
            Percentages::OfLength => Numeric::Length(Length::percent(unit_value * 100.)),
            Percentages::OfOne => Numeric::Number(unit_value),
        }),
        Token::Dimension { value, unit, .. } => {
            if let Some(pixels) = lengths.pixels(value, &unit) {
                Ok(Numeric::Length(Length::px(pixels)))
            } else if let Some(degrees) = degrees(value, &unit) {
                Ok(Numeric::Angle(degrees))
            } else {
                invalid()
            }
        }
        Token::Function(name) if is_math_function(&name) => {
            input.parse_nested_block(|input| math_function(&name, input, lengths, percentages))
        }
        _ => invalid(),
    }
}

fn is_math_function(name: &str) -> bool {
    [
        "calc", "min", "max", "clamp", "abs", "sign", "round", "mod", "rem",
    ]
    .iter()
    .any(|function| name.eq_ignore_ascii_case(function))
}

fn math_function(
    name: &str,
    input: &mut Parser,
    lengths: &Lengths,
    percentages: Percentages,
) -> ParseResult<Numeric> {
    let arguments = |input: &mut Parser| {
        input.parse_comma_separated(|input| calc_sum(input, lengths, percentages))
    };
    match name.to_ascii_lowercase().as_str() {
        "calc" => calc_sum(input, lengths, percentages),
        "min" | "max" => {
            let values = arguments(input)?;
            let is_min = name.eq_ignore_ascii_case("min");
            fold_comparison(values, is_min).map_or_else(invalid, Ok)
        }
        "clamp" => {
            let values = arguments(input)?;
            let [minimum, preferred, maximum] = <[Numeric; 3]>::try_from(values).map_err(|_| {
                ParseError::from_basic_kind(cssparser::BasicParseErrorKind::QualifiedRuleInvalid)
            })?;
            let upper = fold_comparison(vec![preferred, maximum], true);
            upper
                .and_then(|upper| fold_comparison(vec![minimum, upper], false))
                .map_or_else(invalid, Ok)
        }
        "abs" => match calc_sum(input, lengths, percentages)? {
            Numeric::Number(number) => Ok(Numeric::Number(number.abs())),
            Numeric::Angle(angle) => Ok(Numeric::Angle(angle.abs())),
            Numeric::Length(length) => match length.pixels() {
                Some(pixels) => Ok(Numeric::Length(Length::px(pixels.abs()))),
                None => Ok(Numeric::Length(length)),
            },
        },
        "sign" => match calc_sum(input, lengths, percentages)? {
            Numeric::Number(number) => Ok(Numeric::Number(sign(number))),
            Numeric::Angle(angle) => Ok(Numeric::Number(sign(angle))),
            Numeric::Length(length) => Ok(Numeric::Number(sign(length.resolve(0.)))),
        },
        "round" | "mod" | "rem" => {
            // `round(<strategy>?, A, B?)`: the strategy is an ident first.
            let strategy = input
                .try_parse(|input| {
                    let strategy = input.expect_ident_cloned()?;
                    input.expect_comma()?;
                    Ok::<_, ParseError<()>>(strategy.to_ascii_lowercase())
                })
                .unwrap_or_else(|_| "nearest".to_string());
            let values = arguments(input)?;
            let (value, step) = match values.as_slice() {
                [value] => (value.clone(), Numeric::Number(1.)),
                [value, step] => (value.clone(), step.clone()),
                _ => return invalid(),
            };
            let as_number = |numeric: &Numeric| match numeric {
                Numeric::Number(number) | Numeric::Angle(number) => Some(*number),
                Numeric::Length(length) => length.pixels(),
            };
            let (Some(number), Some(step_number)) = (as_number(&value), as_number(&step)) else {
                return Ok(value);
            };
            if step_number == 0. {
                return invalid();
            }
            let result = match name.to_ascii_lowercase().as_str() {
                "mod" => number - step_number * (number / step_number).floor(),
                "rem" => number % step_number,
                _ => {
                    let ratio = number / step_number;
                    let rounded = match strategy.as_str() {
                        "up" => ratio.ceil(),
                        "down" => ratio.floor(),
                        "to-zero" => ratio.trunc(),
                        _ => ratio.round(),
                    };
                    rounded * step_number
                }
            };
            Ok(match value {
                Numeric::Number(_) => Numeric::Number(result),
                Numeric::Angle(_) => Numeric::Angle(result),
                Numeric::Length(_) => Numeric::Length(Length::px(result)),
            })
        }
        _ => invalid(),
    }
}

fn sign(number: f32) -> f32 {
    if number > 0. {
        1.
    } else if number < 0. {
        -1.
    } else {
        0.
    }
}

/// `min()` or `max()` of values of one type.
fn fold_comparison(values: Vec<Numeric>, is_min: bool) -> Option<Numeric> {
    let pick = |first: f32, second: f32| {
        if is_min {
            first.min(second)
        } else {
            first.max(second)
        }
    };
    let mut values = values.into_iter();
    let first = values.next()?;
    match first {
        Numeric::Number(number) => values
            .try_fold(number, |result, value| match value {
                Numeric::Number(value) => Some(pick(result, value)),
                _ => None,
            })
            .map(Numeric::Number),
        Numeric::Angle(angle) => values
            .try_fold(angle, |result, value| match value {
                Numeric::Angle(value) => Some(pick(result, value)),
                _ => None,
            })
            .map(Numeric::Angle),
        Numeric::Length(length) => {
            let mut lengths = vec![length];
            for value in values {
                match value {
                    Numeric::Length(length) => lengths.push(length),
                    Numeric::Number(0.) => lengths.push(Length::ZERO),
                    _ => return None,
                }
            }
            // Without percentages, the comparison can be made now.
            if lengths.iter().all(|length| !length.has_percentage()) {
                let pixels = lengths
                    .iter()
                    .map(|length| length.resolve(0.))
                    .reduce(pick)?;
                return Some(Numeric::Length(Length::px(pixels)));
            }
            Some(Numeric::Length(if is_min {
                Length::Min(lengths)
            } else {
                Length::Max(lengths)
            }))
        }
    }
}

fn calc_sum(
    input: &mut Parser,
    lengths: &Lengths,
    percentages: Percentages,
) -> ParseResult<Numeric> {
    let mut sum = calc_product(input, lengths, percentages)?;
    loop {
        let state = input.state();
        let negate = match input.next() {
            Ok(Token::Delim('+')) => false,
            Ok(Token::Delim('-')) => true,
            _ => {
                input.reset(&state);
                return Ok(sum);
            }
        };
        let term = calc_product(input, lengths, percentages)?;
        sum = sum.add(term, negate).map_or_else(invalid, Ok)?;
    }
}

fn calc_product(
    input: &mut Parser,
    lengths: &Lengths,
    percentages: Percentages,
) -> ParseResult<Numeric> {
    let mut product = calc_value(input, lengths, percentages)?;
    loop {
        let state = input.state();
        let divide = match input.next() {
            Ok(Token::Delim('*')) => false,
            Ok(Token::Delim('/')) => true,
            _ => {
                input.reset(&state);
                return Ok(product);
            }
        };
        let factor = calc_value(input, lengths, percentages)?;
        product = if divide {
            product.divide(factor)
        } else {
            product.multiply(factor)
        }
        .map_or_else(invalid, Ok)?;
    }
}

fn calc_value(
    input: &mut Parser,
    lengths: &Lengths,
    percentages: Percentages,
) -> ParseResult<Numeric> {
    let state = input.state();
    match input.next()?.clone() {
        Token::ParenthesisBlock => {
            input.parse_nested_block(|input| calc_sum(input, lengths, percentages))
        }
        Token::Ident(name) => match name.to_ascii_lowercase().as_str() {
            "e" => Ok(Numeric::Number(std::f32::consts::E)),
            "pi" => Ok(Numeric::Number(std::f32::consts::PI)),
            "infinity" => Ok(Numeric::Number(f32::MAX)),
            "-infinity" => Ok(Numeric::Number(f32::MIN)),
            _ => invalid(),
        },
        _ => {
            input.reset(&state);
            parse_numeric(input, lengths, percentages)
        }
    }
}

/// A `<length-percentage>`, `calc()` and the comparison functions included.
pub(crate) fn parse_length(input: &mut Parser, lengths: &Lengths) -> ParseResult<Length> {
    match parse_numeric(input, lengths, Percentages::OfLength)? {
        Numeric::Length(length) => Ok(length),
        // A bare `0` is a length.
        Numeric::Number(0.) => Ok(Length::ZERO),
        _ => invalid(),
    }
}

/// A `<number>`, or a percentage of one where `percentages` says so.
pub(crate) fn parse_number(
    input: &mut Parser,
    lengths: &Lengths,
    percentages: Percentages,
) -> ParseResult<f32> {
    match parse_numeric(input, lengths, percentages)? {
        Numeric::Number(number) => Ok(number),
        _ => invalid(),
    }
}

/// An angle in degrees, or a number of degrees, as hues are written.
pub(crate) fn parse_hue(input: &mut Parser, lengths: &Lengths) -> ParseResult<f32> {
    if input
        .try_parse(|input| input.expect_ident_matching("none"))
        .is_ok()
    {
        return Ok(0.);
    }
    match parse_numeric(input, lengths, Percentages::OfOne)? {
        Numeric::Number(degrees) | Numeric::Angle(degrees) => Ok(degrees),
        Numeric::Length(_) => invalid(),
    }
}

fn degrees(value: f32, unit: &str) -> Option<f32> {
    match unit.to_ascii_lowercase().as_str() {
        "deg" => Some(value),
        "grad" => Some(value * 0.9),
        "rad" => Some(value.to_degrees()),
        "turn" => Some(value * 360.),
        _ => None,
    }
}

/// Parses all of `text` with `parse`, as a value of a declaration is.
pub(crate) fn parse_all<T>(
    text: &str,
    parse: impl FnOnce(&mut Parser) -> ParseResult<T>,
) -> Option<T> {
    let mut input = Parser::new(text);
    input.parse_entirely(parse).ok()
}

// Colors

/// A color as specified: one, or the element's own `color`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Color {
    Rgba(Rgba),
    CurrentColor,
}

impl Color {
    pub(crate) fn resolve(self, current: Rgba) -> Rgba {
        match self {
            Color::Rgba(rgba) => rgba,
            Color::CurrentColor => current,
        }
    }
}

pub(crate) const TRANSPARENT: Rgba = Rgba {
    r: 0.,
    g: 0.,
    b: 0.,
    a: 0.,
};

pub(crate) const BLACK: Rgba = Rgba {
    r: 0.,
    g: 0.,
    b: 0.,
    a: 1.,
};

fn hex_color(hex: u32) -> Rgba {
    Rgba {
        r: ((hex >> 16) & 0xff) as f32 / 255.,
        g: ((hex >> 8) & 0xff) as f32 / 255.,
        b: (hex & 0xff) as f32 / 255.,
        a: 1.,
    }
}

/// The system colors of CSS Color 4, in a light and a dark color scheme, as
/// Chromium draws them.
const SYSTEM_COLORS: &[(&str, u32, u32)] = &[
    ("canvas", 0xffffff, 0x121212),
    ("canvastext", 0x000000, 0xffffff),
    ("linktext", 0x0000ee, 0x9e9eff),
    ("visitedtext", 0x551a8b, 0xd0adf0),
    ("activetext", 0xff0000, 0xff9e9e),
    ("buttonface", 0xefefef, 0x6b6b6b),
    ("buttontext", 0x000000, 0xffffff),
    ("buttonborder", 0x767676, 0x6b6b6b),
    ("field", 0xffffff, 0x3b3b3b),
    ("fieldtext", 0x000000, 0xffffff),
    ("highlight", 0xb5d5ff, 0x99c8ff),
    ("highlighttext", 0x000000, 0x000000),
    ("selecteditem", 0x0075ff, 0x99c8ff),
    ("selecteditemtext", 0xffffff, 0x000000),
    ("mark", 0xffff00, 0xffff00),
    ("marktext", 0x000000, 0x000000),
    ("graytext", 0x6d6d6d, 0x8b8b8b),
    ("accentcolor", 0x0075ff, 0x99c8ff),
    ("accentcolortext", 0xffffff, 0x000000),
];

/// A `<color>`. System colors take their `dark` or light value.
pub(crate) fn parse_color(input: &mut Parser, dark: bool) -> ParseResult<Color> {
    let lengths = Lengths {
        font_size: 16.,
        root_font_size: 16.,
        viewport_width: 0.,
        viewport_height: 0.,
    };
    let token = input.next()?.clone();
    match token {
        Token::Hash(hex) | Token::IDHash(hex) => {
            hex_rgba(&hex).map(Color::Rgba).map_or_else(invalid, Ok)
        }
        Token::Ident(name) => {
            let name = name.to_ascii_lowercase();
            if name == "currentcolor" {
                return Ok(Color::CurrentColor);
            }
            if name == "transparent" {
                return Ok(Color::Rgba(TRANSPARENT));
            }
            if let Some((_, light, dark_value)) =
                SYSTEM_COLORS.iter().find(|(system, _, _)| *system == name)
            {
                return Ok(Color::Rgba(hex_color(if dark {
                    *dark_value
                } else {
                    *light
                })));
            }
            NAMED_COLORS
                .iter()
                .find(|(named, _)| *named == name)
                .map(|(_, hex)| Color::Rgba(hex_color(*hex)))
                .map_or_else(invalid, Ok)
        }
        Token::Function(name) => {
            let name = name.to_ascii_lowercase();
            input.parse_nested_block(|input| color_function(&name, input, &lengths, dark))
        }
        _ => invalid(),
    }
}

fn hex_rgba(hex: &str) -> Option<Rgba> {
    let digit = |index: usize| -> Option<f32> {
        let character = hex.chars().nth(index)?;
        Some(character.to_digit(16)? as f32)
    };
    let pair =
        |index: usize| -> Option<f32> { Some((digit(index)? * 16. + digit(index + 1)?) / 255.) };
    let single = |index: usize| -> Option<f32> { Some(digit(index)? * 17. / 255.) };
    match hex.len() {
        3 => Some(Rgba {
            r: single(0)?,
            g: single(1)?,
            b: single(2)?,
            a: 1.,
        }),
        4 => Some(Rgba {
            r: single(0)?,
            g: single(1)?,
            b: single(2)?,
            a: single(3)?,
        }),
        6 => Some(Rgba {
            r: pair(0)?,
            g: pair(2)?,
            b: pair(4)?,
            a: 1.,
        }),
        8 => Some(Rgba {
            r: pair(0)?,
            g: pair(2)?,
            b: pair(4)?,
            a: pair(6)?,
        }),
        _ => None,
    }
}

/// A channel of a color function: a number, a percentage of `percent_of`,
/// or `none`.
fn channel(input: &mut Parser, lengths: &Lengths, percent_of: f32) -> ParseResult<f32> {
    if input
        .try_parse(|input| input.expect_ident_matching("none"))
        .is_ok()
    {
        return Ok(0.);
    }
    let state = input.state();
    if let Ok(Token::Percentage { unit_value, .. }) = input.next().cloned() {
        return Ok(unit_value * percent_of);
    }
    input.reset(&state);
    parse_number(input, lengths, Percentages::OfOne)
}

/// The alpha after the `/` of a modern color function, or after the third
/// comma of a legacy one.
fn alpha(input: &mut Parser, lengths: &Lengths, legacy: bool) -> ParseResult<f32> {
    if input.is_exhausted() {
        return Ok(1.);
    }
    if legacy {
        input.expect_comma()?;
    } else {
        input.expect_delim('/')?;
    }
    Ok(channel(input, lengths, 1.)?.clamp(0., 1.))
}

/// Whether the arguments are written with commas, as `rgb(1, 2, 3)` is:
/// then a comma comes before the next one.
fn separator(input: &mut Parser, legacy: bool) -> ParseResult<()> {
    if legacy {
        input.expect_comma()?;
    }
    Ok(())
}

fn color_function(
    name: &str,
    input: &mut Parser,
    lengths: &Lengths,
    dark: bool,
) -> ParseResult<Color> {
    match name {
        "rgb" | "rgba" => {
            let red = channel(input, lengths, 255.)?;
            let legacy = input.try_parse(|input| input.expect_comma()).is_ok();
            let green = channel(input, lengths, 255.)?;
            separator(input, legacy)?;
            let blue = channel(input, lengths, 255.)?;
            let alpha = alpha(input, lengths, legacy)?;
            Ok(Color::Rgba(Rgba {
                r: (red / 255.).clamp(0., 1.),
                g: (green / 255.).clamp(0., 1.),
                b: (blue / 255.).clamp(0., 1.),
                a: alpha,
            }))
        }
        "hsl" | "hsla" => {
            let hue = parse_hue(input, lengths)?;
            let legacy = input.try_parse(|input| input.expect_comma()).is_ok();
            let saturation = channel(input, lengths, 100.)?;
            separator(input, legacy)?;
            let lightness = channel(input, lengths, 100.)?;
            let alpha = alpha(input, lengths, legacy)?;
            let [r, g, b] = hsl_to_rgb(hue, saturation / 100., lightness / 100.);
            Ok(Color::Rgba(Rgba { r, g, b, a: alpha }))
        }
        "hwb" => {
            let hue = parse_hue(input, lengths)?;
            let whiteness = channel(input, lengths, 100.)? / 100.;
            let blackness = channel(input, lengths, 100.)? / 100.;
            let alpha = alpha(input, lengths, false)?;
            let [r, g, b] = if whiteness + blackness >= 1. {
                let gray = whiteness / (whiteness + blackness);
                [gray; 3]
            } else {
                hsl_to_rgb(hue, 1., 0.5)
                    .map(|value| value * (1. - whiteness - blackness) + whiteness)
            };
            Ok(Color::Rgba(Rgba { r, g, b, a: alpha }))
        }
        "lab" | "lch" | "oklab" | "oklch" => {
            let (lightness_scale, chroma_scale) = match name {
                "lab" => (100., 125.),
                "lch" => (100., 150.),
                "oklab" => (1., 0.4),
                _ => (1., 0.4),
            };
            let lightness = channel(input, lengths, lightness_scale)?;
            let second = channel(input, lengths, chroma_scale)?;
            let third = if name.ends_with("ch") {
                parse_hue(input, lengths)?
            } else {
                channel(input, lengths, chroma_scale)?
            };
            let alpha = alpha(input, lengths, false)?;
            let (a, b) = if name.ends_with("ch") {
                let hue = third.to_radians();
                (second * hue.cos(), second * hue.sin())
            } else {
                (second, third)
            };
            let linear = if name.starts_with("ok") {
                oklab_to_linear_srgb(lightness, a, b)
            } else {
                lab_to_linear_srgb(lightness, a, b)
            };
            let [r, g, b] = linear.map(gamma_encode);
            Ok(Color::Rgba(Rgba {
                r: r.clamp(0., 1.),
                g: g.clamp(0., 1.),
                b: b.clamp(0., 1.),
                a: alpha,
            }))
        }
        "color" => {
            let space = input.expect_ident_cloned()?.to_ascii_lowercase();
            let first = channel(input, lengths, 1.)?;
            let second = channel(input, lengths, 1.)?;
            let third = channel(input, lengths, 1.)?;
            let alpha = alpha(input, lengths, false)?;
            let [r, g, b] = match space.as_str() {
                "srgb" | "display-p3" | "a98-rgb" | "prophoto-rgb" | "rec2020" => {
                    [first, second, third]
                }
                "srgb-linear" => [first, second, third].map(gamma_encode),
                _ => return invalid(),
            };
            Ok(Color::Rgba(Rgba {
                r: r.clamp(0., 1.),
                g: g.clamp(0., 1.),
                b: b.clamp(0., 1.),
                a: alpha,
            }))
        }
        "light-dark" => {
            let light = parse_color(input, dark)?;
            input.expect_comma()?;
            let dark_color = parse_color(input, dark)?;
            Ok(if dark { dark_color } else { light })
        }
        "color-mix" => color_mix(input, dark),
        _ => invalid(),
    }
}

/// `color-mix(in <space>, <color> <percentage>?, <color> <percentage>?)`.
fn color_mix(input: &mut Parser, dark: bool) -> ParseResult<Color> {
    input.expect_ident_matching("in")?;
    let space = input.expect_ident_cloned()?.to_ascii_lowercase();
    // A hue interpolation method, such as `shorter hue`, may follow.
    input
        .try_parse(|input| {
            input.expect_ident()?;
            input.expect_ident_matching("hue")
        })
        .ok();
    input.expect_comma()?;
    let part = |input: &mut Parser| -> ParseResult<(Rgba, Option<f32>)> {
        let mut share = input.try_parse(|input| input.expect_percentage()).ok();
        let color = parse_color(input, dark)?.resolve(BLACK);
        if share.is_none() {
            share = input.try_parse(|input| input.expect_percentage()).ok();
        }
        Ok((color, share))
    };
    let (first, first_share) = part(input)?;
    input.expect_comma()?;
    let (second, second_share) = part(input)?;
    let (first_share, second_share) = match (first_share, second_share) {
        (None, None) => (0.5, 0.5),
        (Some(share), None) => (share, 1. - share),
        (None, Some(share)) => (1. - share, share),
        (Some(first), Some(second)) => (first, second),
    };
    let total = first_share + second_share;
    if total <= 0. {
        return invalid();
    }
    let weight = second_share / total;
    // Above 100% in all, the shares are scaled down; below it, the mix is
    // that much transparent.
    let alpha_scale = total.min(1.);
    let mix = |first: f32, second: f32| first + (second - first) * weight;
    let premultiplied = |color: Rgba| [color.r * color.a, color.g * color.a, color.b * color.a];
    let alpha = mix(first.a, second.a);
    let [r, g, b] = match space.as_str() {
        "srgb" | "hsl" | "hwb" => {
            let (first, second) = (premultiplied(first), premultiplied(second));
            [0, 1, 2].map(|index| mix(first[index], second[index]))
        }
        "srgb-linear" => {
            let (first, second) = (
                premultiplied(first).map(gamma_decode),
                premultiplied(second).map(gamma_decode),
            );
            [0, 1, 2]
                .map(|index| mix(first[index], second[index]))
                .map(gamma_encode)
        }
        _ => {
            let to_oklab = |color: Rgba| {
                let [l, a, b] = linear_srgb_to_oklab([color.r, color.g, color.b].map(gamma_decode));
                [l * color.a, a * color.a, b * color.a]
            };
            let (first, second) = (to_oklab(first), to_oklab(second));
            let [l, a, b] = [0, 1, 2].map(|index| mix(first[index], second[index]));
            oklab_to_linear_srgb(l, a, b).map(gamma_encode)
        }
    };
    let unpremultiply = |value: f32| if alpha > 0. { value / alpha } else { 0. };
    Ok(Color::Rgba(Rgba {
        r: unpremultiply(r).clamp(0., 1.),
        g: unpremultiply(g).clamp(0., 1.),
        b: unpremultiply(b).clamp(0., 1.),
        a: (alpha * alpha_scale).clamp(0., 1.),
    }))
}

fn hsl_to_rgb(hue: f32, saturation: f32, lightness: f32) -> [f32; 3] {
    let saturation = saturation.clamp(0., 1.);
    let lightness = lightness.clamp(0., 1.);
    let hue = hue.rem_euclid(360.);
    let channel = |offset: f32| {
        let k = (offset + hue / 30.) % 12.;
        let a = saturation * lightness.min(1. - lightness);
        lightness - a * (k - 3.).min(9. - k).clamp(-1., 1.)
    };
    [channel(0.), channel(8.), channel(4.)]
}

fn gamma_encode(value: f32) -> f32 {
    if value.abs() <= 0.0031308 {
        12.92 * value
    } else {
        value.signum() * (1.055 * value.abs().powf(1. / 2.4) - 0.055)
    }
}

fn gamma_decode(value: f32) -> f32 {
    if value.abs() <= 0.04045 {
        value / 12.92
    } else {
        value.signum() * ((value.abs() + 0.055) / 1.055).powf(2.4)
    }
}

fn oklab_to_linear_srgb(lightness: f32, a: f32, b: f32) -> [f32; 3] {
    let l = (lightness + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m = (lightness - 0.105_561_35 * a - 0.063_854_17 * b).powi(3);
    let s = (lightness - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    [
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s,
        -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
    ]
}

fn linear_srgb_to_oklab([r, g, b]: [f32; 3]) -> [f32; 3] {
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

/// CIE Lab, against the D50 white CSS defines it on, in linear sRGB.
fn lab_to_linear_srgb(lightness: f32, a: f32, b: f32) -> [f32; 3] {
    const EPSILON: f32 = 216. / 24389.;
    const KAPPA: f32 = 24389. / 27.;
    let fy = (lightness + 16.) / 116.;
    let fx = fy + a / 500.;
    let fz = fy - b / 200.;
    let x = if fx.powi(3) > EPSILON {
        fx.powi(3)
    } else {
        (116. * fx - 16.) / KAPPA
    };
    let y = if lightness > KAPPA * EPSILON {
        fy.powi(3)
    } else {
        lightness / KAPPA
    };
    let z = if fz.powi(3) > EPSILON {
        fz.powi(3)
    } else {
        (116. * fz - 16.) / KAPPA
    };
    let [x, y, z] = [x * 0.964_22, y, z * 0.825_21];
    // Bradford adaptation from D50 to D65, then XYZ to linear sRGB.
    let x65 = 0.955_473_45 * x - 0.023_098_537 * y + 0.063_259_31 * z;
    let y65 = -0.028_369_706 * x + 1.009_995_5 * y + 0.021_041_399 * z;
    let z65 = 0.012_314_002 * x - 0.020_507_697 * y + 1.330_366 * z;
    [
        3.240_97 * x65 - 1.537_383_2 * y65 - 0.498_610_76 * z65,
        -0.969_243_65 * x65 + 1.875_967_5 * y65 + 0.041_555_06 * z65,
        0.055_630_08 * x65 - 0.203_976_96 * y65 + 1.056_971_5 * z65,
    ]
}

/// The named colors of CSS.
const NAMED_COLORS: &[(&str, u32)] = &[
    ("aliceblue", 0xf0f8ff),
    ("antiquewhite", 0xfaebd7),
    ("aqua", 0x00ffff),
    ("aquamarine", 0x7fffd4),
    ("azure", 0xf0ffff),
    ("beige", 0xf5f5dc),
    ("bisque", 0xffe4c4),
    ("black", 0x000000),
    ("blanchedalmond", 0xffebcd),
    ("blue", 0x0000ff),
    ("blueviolet", 0x8a2be2),
    ("brown", 0xa52a2a),
    ("burlywood", 0xdeb887),
    ("cadetblue", 0x5f9ea0),
    ("chartreuse", 0x7fff00),
    ("chocolate", 0xd2691e),
    ("coral", 0xff7f50),
    ("cornflowerblue", 0x6495ed),
    ("cornsilk", 0xfff8dc),
    ("crimson", 0xdc143c),
    ("cyan", 0x00ffff),
    ("darkblue", 0x00008b),
    ("darkcyan", 0x008b8b),
    ("darkgoldenrod", 0xb8860b),
    ("darkgray", 0xa9a9a9),
    ("darkgreen", 0x006400),
    ("darkgrey", 0xa9a9a9),
    ("darkkhaki", 0xbdb76b),
    ("darkmagenta", 0x8b008b),
    ("darkolivegreen", 0x556b2f),
    ("darkorange", 0xff8c00),
    ("darkorchid", 0x9932cc),
    ("darkred", 0x8b0000),
    ("darksalmon", 0xe9967a),
    ("darkseagreen", 0x8fbc8f),
    ("darkslateblue", 0x483d8b),
    ("darkslategray", 0x2f4f4f),
    ("darkslategrey", 0x2f4f4f),
    ("darkturquoise", 0x00ced1),
    ("darkviolet", 0x9400d3),
    ("deeppink", 0xff1493),
    ("deepskyblue", 0x00bfff),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("dodgerblue", 0x1e90ff),
    ("firebrick", 0xb22222),
    ("floralwhite", 0xfffaf0),
    ("forestgreen", 0x228b22),
    ("fuchsia", 0xff00ff),
    ("gainsboro", 0xdcdcdc),
    ("ghostwhite", 0xf8f8ff),
    ("gold", 0xffd700),
    ("goldenrod", 0xdaa520),
    ("gray", 0x808080),
    ("green", 0x008000),
    ("greenyellow", 0xadff2f),
    ("grey", 0x808080),
    ("honeydew", 0xf0fff0),
    ("hotpink", 0xff69b4),
    ("indianred", 0xcd5c5c),
    ("indigo", 0x4b0082),
    ("ivory", 0xfffff0),
    ("khaki", 0xf0e68c),
    ("lavender", 0xe6e6fa),
    ("lavenderblush", 0xfff0f5),
    ("lawngreen", 0x7cfc00),
    ("lemonchiffon", 0xfffacd),
    ("lightblue", 0xadd8e6),
    ("lightcoral", 0xf08080),
    ("lightcyan", 0xe0ffff),
    ("lightgoldenrodyellow", 0xfafad2),
    ("lightgray", 0xd3d3d3),
    ("lightgreen", 0x90ee90),
    ("lightgrey", 0xd3d3d3),
    ("lightpink", 0xffb6c1),
    ("lightsalmon", 0xffa07a),
    ("lightseagreen", 0x20b2aa),
    ("lightskyblue", 0x87cefa),
    ("lightslategray", 0x778899),
    ("lightslategrey", 0x778899),
    ("lightsteelblue", 0xb0c4de),
    ("lightyellow", 0xffffe0),
    ("lime", 0x00ff00),
    ("limegreen", 0x32cd32),
    ("linen", 0xfaf0e6),
    ("magenta", 0xff00ff),
    ("maroon", 0x800000),
    ("mediumaquamarine", 0x66cdaa),
    ("mediumblue", 0x0000cd),
    ("mediumorchid", 0xba55d3),
    ("mediumpurple", 0x9370db),
    ("mediumseagreen", 0x3cb371),
    ("mediumslateblue", 0x7b68ee),
    ("mediumspringgreen", 0x00fa9a),
    ("mediumturquoise", 0x48d1cc),
    ("mediumvioletred", 0xc71585),
    ("midnightblue", 0x191970),
    ("mintcream", 0xf5fffa),
    ("mistyrose", 0xffe4e1),
    ("moccasin", 0xffe4b5),
    ("navajowhite", 0xffdead),
    ("navy", 0x000080),
    ("oldlace", 0xfdf5e6),
    ("olive", 0x808000),
    ("olivedrab", 0x6b8e23),
    ("orange", 0xffa500),
    ("orangered", 0xff4500),
    ("orchid", 0xda70d6),
    ("palegoldenrod", 0xeee8aa),
    ("palegreen", 0x98fb98),
    ("paleturquoise", 0xafeeee),
    ("palevioletred", 0xdb7093),
    ("papayawhip", 0xffefd5),
    ("peachpuff", 0xffdab9),
    ("peru", 0xcd853f),
    ("pink", 0xffc0cb),
    ("plum", 0xdda0dd),
    ("powderblue", 0xb0e0e6),
    ("purple", 0x800080),
    ("rebeccapurple", 0x663399),
    ("red", 0xff0000),
    ("rosybrown", 0xbc8f8f),
    ("royalblue", 0x4169e1),
    ("saddlebrown", 0x8b4513),
    ("salmon", 0xfa8072),
    ("sandybrown", 0xf4a460),
    ("seagreen", 0x2e8b57),
    ("seashell", 0xfff5ee),
    ("sienna", 0xa0522d),
    ("silver", 0xc0c0c0),
    ("skyblue", 0x87ceeb),
    ("slateblue", 0x6a5acd),
    ("slategray", 0x708090),
    ("slategrey", 0x708090),
    ("snow", 0xfffafa),
    ("springgreen", 0x00ff7f),
    ("steelblue", 0x4682b4),
    ("tan", 0xd2b48c),
    ("teal", 0x008080),
    ("thistle", 0xd8bfd8),
    ("tomato", 0xff6347),
    ("turquoise", 0x40e0d0),
    ("violet", 0xee82ee),
    ("wheat", 0xf5deb3),
    ("white", 0xffffff),
    ("whitesmoke", 0xf5f5f5),
    ("yellow", 0xffff00),
    ("yellowgreen", 0x9acd32),
];

#[cfg(test)]
mod tests {
    use super::*;

    const LENGTHS: Lengths = Lengths {
        font_size: 20.,
        root_font_size: 16.,
        viewport_width: 1000.,
        viewport_height: 800.,
    };

    fn length(text: &str) -> Option<Length> {
        parse_all(text, |input| parse_length(input, &LENGTHS))
    }

    fn color(text: &str) -> Option<Rgba> {
        parse_all(text, |input| parse_color(input, false)).map(|color| color.resolve(BLACK))
    }

    fn close(first: Rgba, second: Rgba) -> bool {
        [
            (first.r, second.r),
            (first.g, second.g),
            (first.b, second.b),
            (first.a, second.a),
        ]
        .iter()
        .all(|(first, second)| (first - second).abs() < 0.01)
    }

    #[test]
    fn test_lengths() {
        assert_eq!(length("12px"), Some(Length::px(12.)));
        assert_eq!(length("2em"), Some(Length::px(40.)));
        assert_eq!(length("1.5rem"), Some(Length::px(24.)));
        assert_eq!(length("10vw"), Some(Length::px(100.)));
        assert_eq!(length("72pt"), Some(Length::px(96.)));
        assert_eq!(length("0"), Some(Length::ZERO));
        assert_eq!(length("12"), None);
        assert_eq!(
            length("calc(1rem + 10%)"),
            Some(Length::Linear {
                pixels: 16.,
                percent: 10.
            })
        );
        assert_eq!(length("calc((2px + 3px) * 2)"), Some(Length::px(10.)));
        assert_eq!(
            length("calc(100% / 4 - 2px)").map(|length| length.resolve(400.)),
            Some(98.)
        );
        assert_eq!(length("min(10px, 2rem)"), Some(Length::px(10.)));
        assert_eq!(
            length("min(45rem, 90%)"),
            Some(Length::Min(vec![Length::px(720.), Length::percent(90.)]))
        );
        assert_eq!(
            length("min(45rem, 90%)").map(|length| length.resolve(1000.)),
            Some(720.)
        );
        assert_eq!(
            length("min(45rem, 90%)").map(|length| length.resolve(500.)),
            Some(450.)
        );
        assert_eq!(length("clamp(10px, 5vw, 40px)"), Some(Length::px(40.)));
        assert_eq!(length("clamp(10px, 0.5vw, 40px)"), Some(Length::px(10.)));
        assert_eq!(length("calc(1px + 1deg)"), None);
        assert_eq!(length("round(up, 13px, 5px)"), Some(Length::px(15.)));
    }

    #[test]
    fn test_colors() {
        assert_eq!(color("#fff"), Some(hex_color(0xffffff)));
        assert_eq!(
            color("#ff000080").map(|color| (color.r, (color.a * 255.).round())),
            Some((1., 128.))
        );
        assert_eq!(color("rebeccapurple"), Some(hex_color(0x663399)));
        assert_eq!(color("rgb(255, 0, 0)"), Some(hex_color(0xff0000)));
        assert_eq!(color("rgba(255 0 0 / 50%)").map(|color| color.a), Some(0.5));
        assert!(close(
            color("hsl(120deg 100% 25%)").unwrap(),
            hex_color(0x008000)
        ));
        assert!(close(
            color("hsl(0, 100%, 50%)").unwrap(),
            hex_color(0xff0000)
        ));
        assert!(close(color("hwb(0 0% 0%)").unwrap(), hex_color(0xff0000)));
        assert!(close(
            color("oklch(62.8% 0.2577 29.23)").unwrap(),
            hex_color(0xff0000)
        ));
        assert!(close(color("oklab(1 0 0)").unwrap(), hex_color(0xffffff)));
        assert!(close(
            color("lab(54.29 80.82 69.91)").unwrap(),
            hex_color(0xff0000)
        ));
        assert!(close(
            color("color-mix(in srgb, red, blue)").unwrap(),
            Rgba {
                r: 0.5,
                g: 0.,
                b: 0.5,
                a: 1.
            }
        ));
        assert!(close(
            color("color-mix(in srgb, red 25%, transparent)").unwrap(),
            Rgba {
                r: 1.,
                g: 0.,
                b: 0.,
                a: 0.25
            }
        ));
        assert_eq!(
            parse_all("currentColor", |input| parse_color(input, false)),
            Some(Color::CurrentColor)
        );
        assert_eq!(color("Canvas"), Some(hex_color(0xffffff)));
        assert_eq!(
            parse_all("Canvas", |input| parse_color(input, true)).map(|color| color.resolve(BLACK)),
            Some(hex_color(0x121212))
        );
        assert_eq!(
            parse_all("light-dark(white, black)", |input| parse_color(input, true))
                .map(|color| color.resolve(BLACK)),
            Some(hex_color(0x000000))
        );
        assert_eq!(color("var(--accent)"), None);
        assert_eq!(color("notacolor"), None);
    }
}
