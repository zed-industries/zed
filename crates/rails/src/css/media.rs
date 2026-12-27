//! Conditional rules: media queries (Media Queries 5) and `@supports`
//! (CSS Conditional 3), evaluated for the canvas the view is drawn on.

use cssparser::{ParseError, Parser, Token};

use super::{
    selectors::parse_selector_list,
    values::{Lengths, ParseResult, Percentages, parse_length, parse_number},
};

fn invalid<T>() -> ParseResult<T> {
    Err(ParseError::from_basic_kind(
        cssparser::BasicParseErrorKind::QualifiedRuleInvalid,
    ))
}

/// What media queries ask about: the canvas the view is drawn on, and how
/// the user's system is set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Environment {
    pub(crate) viewport_width: f32,
    pub(crate) viewport_height: f32,
    /// Whether the user prefers dark colors, as Zed's theme does.
    pub(crate) dark: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Length(f32),
    Number(f32),
    Ident(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Comparison {
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Equal,
}

#[derive(Clone, Debug, PartialEq)]
enum Feature {
    Boolean(String),
    /// `(name: value)`, with `min-` and `max-` prefixes kept on the name.
    Plain(String, Value),
    /// `(name < value)` and `(value < name < value)`, each comparison read
    /// as `name <op> value`.
    Range(String, Vec<(Comparison, Value)>),
}

#[derive(Clone, Debug, PartialEq)]
enum Condition {
    Not(Box<Condition>),
    And(Vec<Condition>),
    Or(Vec<Condition>),
    Feature(Feature),
    /// `(declaration)` and `selector(…)` of `@supports`.
    Supports(bool),
    /// Something the grammar allows but no feature has, which is false.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
struct MediaQuery {
    negated: bool,
    media_type: Option<String>,
    condition: Option<Condition>,
}

/// A media query list, such as the prelude of `@media` or the `media`
/// attribute of a `<link>`. An empty one matches all media.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct MediaList(Vec<MediaQuery>);

impl MediaList {
    pub(crate) fn parse(input: &mut Parser) -> MediaList {
        if input.is_exhausted() {
            return MediaList::default();
        }
        // A query that can't be read becomes `not all`.
        let queries = input
            .parse_comma_separated::<_, _, ()>(|input| {
                Ok(input
                    .parse_entirely(parse_media_query)
                    .unwrap_or(MediaQuery {
                        negated: true,
                        media_type: Some("all".to_string()),
                        condition: None,
                    }))
            })
            .unwrap_or_default();
        MediaList(queries)
    }

    pub(crate) fn parse_text(text: &str) -> MediaList {
        let mut input = Parser::new(text);
        MediaList::parse(&mut input)
    }

    pub(crate) fn matches(&self, environment: &Environment) -> bool {
        self.0.is_empty()
            || self.0.iter().any(|query| {
                let type_matches = query
                    .media_type
                    .as_deref()
                    .is_none_or(|media_type| matches!(media_type, "all" | "screen"));
                let condition_matches = query
                    .condition
                    .as_ref()
                    .is_none_or(|condition| condition.evaluate(environment));
                (type_matches && condition_matches) != query.negated
            })
    }
}

fn parse_media_query(input: &mut Parser) -> ParseResult<MediaQuery> {
    if let Ok(condition) = input.try_parse(|input| parse_condition(input, false)) {
        return Ok(MediaQuery {
            negated: false,
            media_type: None,
            condition: Some(condition),
        });
    }
    let mut negated = false;
    let mut media_type = input.expect_ident_cloned()?.to_ascii_lowercase();
    if media_type == "not" || media_type == "only" {
        negated = media_type == "not";
        media_type = input.expect_ident_cloned()?.to_ascii_lowercase();
    }
    if matches!(media_type.as_str(), "and" | "or" | "not" | "only" | "layer") {
        return invalid();
    }
    let condition = if input
        .try_parse(|input| input.expect_ident_matching("and"))
        .is_ok()
    {
        Some(parse_condition(input, true)?)
    } else {
        None
    };
    Ok(MediaQuery {
        negated,
        media_type: Some(media_type),
        condition,
    })
}

/// `not <in-parens>`, or `<in-parens>` joined by `and`, or by `or` unless
/// `without_or`.
fn parse_condition(input: &mut Parser, without_or: bool) -> ParseResult<Condition> {
    if input
        .try_parse(|input| input.expect_ident_matching("not"))
        .is_ok()
    {
        return Ok(Condition::Not(Box::new(parse_in_parens(input)?)));
    }
    let first = parse_in_parens(input)?;
    let mut joined = vec![first];
    let mut joiner: Option<String> = None;
    loop {
        let state = input.state();
        let Ok(word) = input.expect_ident_cloned() else {
            input.reset(&state);
            break;
        };
        let word = word.to_ascii_lowercase();
        if !matches!(word.as_str(), "and" | "or") {
            input.reset(&state);
            break;
        }
        // `and` and `or` can't be mixed without parentheses.
        if (word == "or" && without_or) || joiner.as_ref().is_some_and(|joiner| *joiner != word) {
            return invalid();
        }
        joiner = Some(word);
        joined.push(parse_in_parens(input)?);
    }
    Ok(match joiner.as_deref() {
        Some("and") => Condition::And(joined),
        Some(_) => Condition::Or(joined),
        None => joined.remove(0),
    })
}

fn parse_in_parens(input: &mut Parser) -> ParseResult<Condition> {
    match input.next()?.clone() {
        Token::ParenthesisBlock => input.parse_nested_block(|input| {
            if let Ok(condition) = input.try_parse(|input| {
                let condition = parse_condition(input, false)?;
                input.expect_exhausted()?;
                Ok::<_, ParseError<()>>(condition)
            }) {
                return Ok(condition);
            }
            if let Ok(feature) = input.try_parse(parse_feature) {
                return Ok(Condition::Feature(feature));
            }
            while input.next().is_ok() {}
            Ok(Condition::Unknown)
        }),
        Token::Function(_) => {
            input.parse_nested_block(|input| {
                while input.next().is_ok() {}
                Ok::<_, ParseError<()>>(())
            })?;
            Ok(Condition::Unknown)
        }
        _ => invalid(),
    }
}

fn parse_value(input: &mut Parser) -> ParseResult<Value> {
    let lengths = Lengths {
        font_size: 16.,
        root_font_size: 16.,
        viewport_width: 0.,
        viewport_height: 0.,
    };
    if let Ok(ratio) = input.try_parse(|input| {
        let first = parse_number(input, &lengths, Percentages::OfOne)?;
        input.expect_delim('/')?;
        let second = parse_number(input, &lengths, Percentages::OfOne)?;
        Ok::<_, ParseError<()>>(if second == 0. {
            f32::INFINITY
        } else {
            first / second
        })
    }) {
        return Ok(Value::Number(ratio));
    }
    if let Ok(length) = input.try_parse(|input| parse_length(input, &lengths)) {
        // Viewport units in a query are relative to the viewport asked
        // about, so they're kept out: only absolute and font units remain.
        if let Some(pixels) = length.pixels() {
            return Ok(Value::Length(pixels));
        }
        return invalid();
    }
    if let Ok(number) = input.try_parse(|input| parse_number(input, &lengths, Percentages::OfOne)) {
        return Ok(Value::Number(number));
    }
    let state = input.state();
    if let Ok(Token::Dimension { value, unit, .. }) = input.next().cloned() {
        // Resolutions, as `2dppx` or `192dpi`.
        let dppx = match unit.to_ascii_lowercase().as_str() {
            "dppx" | "x" => value,
            "dpi" => value / 96.,
            "dpcm" => value * 2.54 / 96.,
            _ => return invalid(),
        };
        return Ok(Value::Number(dppx));
    }
    input.reset(&state);
    Ok(Value::Ident(
        input.expect_ident_cloned()?.to_ascii_lowercase(),
    ))
}

fn parse_comparison(input: &mut Parser) -> ParseResult<Comparison> {
    let comparison = match input.next()?.clone() {
        Token::Delim('<') => Comparison::Less,
        Token::Delim('>') => Comparison::Greater,
        Token::Delim('=') => return Ok(Comparison::Equal),
        _ => return invalid(),
    };
    let state = input.state();
    if let Ok(Token::Delim('=')) = input.next_including_whitespace().cloned() {
        return Ok(match comparison {
            Comparison::Less => Comparison::LessOrEqual,
            _ => Comparison::GreaterOrEqual,
        });
    }
    input.reset(&state);
    Ok(comparison)
}

fn flipped(comparison: Comparison) -> Comparison {
    match comparison {
        Comparison::Less => Comparison::Greater,
        Comparison::LessOrEqual => Comparison::GreaterOrEqual,
        Comparison::Greater => Comparison::Less,
        Comparison::GreaterOrEqual => Comparison::LessOrEqual,
        Comparison::Equal => Comparison::Equal,
    }
}

fn parse_feature(input: &mut Parser) -> ParseResult<Feature> {
    // `name: value`, or `name`.
    if let Ok(feature) = input.try_parse(|input| {
        let name = input.expect_ident_cloned()?.to_ascii_lowercase();
        if input.is_exhausted() {
            return Ok(Feature::Boolean(name));
        }
        input.expect_colon()?;
        let value = parse_value(input)?;
        input.expect_exhausted()?;
        Ok::<_, ParseError<()>>(Feature::Plain(name, value))
    }) {
        return Ok(feature);
    }
    // `name <op> value`
    if let Ok(feature) = input.try_parse(|input| {
        let name = input.expect_ident_cloned()?.to_ascii_lowercase();
        let comparison = parse_comparison(input)?;
        let value = parse_value(input)?;
        input.expect_exhausted()?;
        Ok::<_, ParseError<()>>(Feature::Range(name, vec![(comparison, value)]))
    }) {
        return Ok(feature);
    }
    // `value <op> name`, or `value <op> name <op> value`.
    let value = parse_value(input)?;
    let comparison = parse_comparison(input)?;
    let name = input.expect_ident_cloned()?.to_ascii_lowercase();
    let mut comparisons = vec![(flipped(comparison), value)];
    if !input.is_exhausted() {
        let comparison = parse_comparison(input)?;
        let value = parse_value(input)?;
        comparisons.push((comparison, value));
    }
    input.expect_exhausted()?;
    Ok(Feature::Range(name, comparisons))
}

impl Condition {
    fn evaluate(&self, environment: &Environment) -> bool {
        match self {
            Condition::Not(condition) => !condition.evaluate(environment),
            Condition::And(conditions) => conditions
                .iter()
                .all(|condition| condition.evaluate(environment)),
            Condition::Or(conditions) => conditions
                .iter()
                .any(|condition| condition.evaluate(environment)),
            Condition::Feature(feature) => feature.evaluate(environment),
            Condition::Supports(supported) => *supported,
            Condition::Unknown => false,
        }
    }
}

/// A feature's value on the canvas: a number (lengths in pixels) or a
/// keyword.
fn feature_value(name: &str, environment: &Environment) -> Option<Value> {
    let width = environment.viewport_width;
    let height = environment.viewport_height;
    Some(match name {
        "width" | "device-width" => Value::Length(width),
        "height" | "device-height" => Value::Length(height),
        "aspect-ratio" | "device-aspect-ratio" => {
            Value::Number(if height > 0. { width / height } else { 1. })
        }
        "orientation" => Value::Ident(
            if height >= width {
                "portrait"
            } else {
                "landscape"
            }
            .into(),
        ),
        "prefers-color-scheme" => {
            Value::Ident(if environment.dark { "dark" } else { "light" }.into())
        }
        "prefers-reduced-motion"
        | "prefers-reduced-transparency"
        | "prefers-reduced-data"
        | "prefers-contrast" => Value::Ident("no-preference".into()),
        "forced-colors" | "inverted-colors" => Value::Ident("none".into()),
        "hover" | "any-hover" => Value::Ident("hover".into()),
        "pointer" | "any-pointer" => Value::Ident("fine".into()),
        "scripting" => Value::Ident("enabled".into()),
        "update" => Value::Ident("fast".into()),
        "display-mode" => Value::Ident("browser".into()),
        "color-gamut" => Value::Ident("srgb".into()),
        "dynamic-range" | "video-dynamic-range" => Value::Ident("standard".into()),
        "overflow-block" => Value::Ident("scroll".into()),
        "overflow-inline" => Value::Ident("scroll".into()),
        "color" => Value::Number(8.),
        "color-index" | "monochrome" | "grid" => Value::Number(0.),
        "resolution" => Value::Number(1.),
        _ => return None,
    })
}

fn number(value: &Value) -> Option<f32> {
    match value {
        Value::Length(number) | Value::Number(number) => Some(*number),
        Value::Ident(_) => None,
    }
}

fn compare(actual: f32, comparison: Comparison, expected: f32) -> bool {
    match comparison {
        Comparison::Less => actual < expected,
        Comparison::LessOrEqual => actual <= expected,
        Comparison::Greater => actual > expected,
        Comparison::GreaterOrEqual => actual >= expected,
        Comparison::Equal => (actual - expected).abs() < 0.001,
    }
}

impl Feature {
    fn evaluate(&self, environment: &Environment) -> bool {
        match self {
            Feature::Boolean(name) => match feature_value(name, environment) {
                Some(Value::Number(number) | Value::Length(number)) => number != 0.,
                Some(Value::Ident(ident)) => !matches!(ident.as_str(), "none" | "no-preference"),
                None => false,
            },
            Feature::Plain(name, expected) => {
                let (bare, comparison) = if let Some(bare) = name.strip_prefix("min-") {
                    (bare, Comparison::GreaterOrEqual)
                } else if let Some(bare) = name.strip_prefix("max-") {
                    (bare, Comparison::LessOrEqual)
                } else {
                    (name.as_str(), Comparison::Equal)
                };
                let Some(actual) = feature_value(bare, environment) else {
                    return false;
                };
                match (&actual, expected) {
                    (Value::Ident(actual), Value::Ident(expected)) => {
                        comparison == Comparison::Equal && actual == expected
                    }
                    _ => match (number(&actual), number(expected)) {
                        (Some(actual), Some(expected)) => compare(actual, comparison, expected),
                        _ => false,
                    },
                }
            }
            Feature::Range(name, comparisons) => {
                let Some(actual) = feature_value(name, environment).as_ref().and_then(number)
                else {
                    return false;
                };
                comparisons.iter().all(|(comparison, expected)| {
                    number(expected).is_some_and(|expected| compare(actual, *comparison, expected))
                })
            }
        }
    }
}

/// The condition of an `@supports` rule.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Supports(Condition);

impl Supports {
    /// Reads the condition, asking `supported(name, value)` of each
    /// declaration in it.
    pub(crate) fn parse(
        input: &mut Parser,
        supported: &dyn Fn(&str, &str) -> bool,
    ) -> ParseResult<Supports> {
        parse_supports_condition(input, supported).map(Supports)
    }

    pub(crate) fn holds(&self) -> bool {
        self.0.evaluate(&Environment {
            viewport_width: 0.,
            viewport_height: 0.,
            dark: false,
        })
    }
}

fn parse_supports_condition(
    input: &mut Parser,
    supported: &dyn Fn(&str, &str) -> bool,
) -> ParseResult<Condition> {
    if input
        .try_parse(|input| input.expect_ident_matching("not"))
        .is_ok()
    {
        return Ok(Condition::Not(Box::new(parse_supports_in_parens(
            input, supported,
        )?)));
    }
    let mut joined = vec![parse_supports_in_parens(input, supported)?];
    let mut joiner: Option<String> = None;
    while let Ok(word) = input.try_parse(|input| {
        let word = input.expect_ident_cloned()?.to_ascii_lowercase();
        if matches!(word.as_str(), "and" | "or") {
            Ok(word)
        } else {
            invalid()
        }
    }) {
        if joiner.as_ref().is_some_and(|joiner| *joiner != word) {
            return invalid();
        }
        joiner = Some(word);
        joined.push(parse_supports_in_parens(input, supported)?);
    }
    Ok(match joiner.as_deref() {
        Some("and") => Condition::And(joined),
        Some(_) => Condition::Or(joined),
        None => joined.remove(0),
    })
}

fn parse_supports_in_parens(
    input: &mut Parser,
    supported: &dyn Fn(&str, &str) -> bool,
) -> ParseResult<Condition> {
    match input.next()?.clone() {
        Token::ParenthesisBlock => input.parse_nested_block(|input| {
            if let Ok(condition) = input.try_parse(|input| {
                let condition = parse_supports_condition(input, supported)?;
                input.expect_exhausted()?;
                Ok::<_, ParseError<()>>(condition)
            }) {
                return Ok(condition);
            }
            if let Ok(holds) = input.try_parse(|input| {
                let name = input.expect_ident_cloned()?.to_ascii_lowercase();
                input.expect_colon()?;
                let start = input.position();
                while input.next().is_ok() {}
                let value = input.slice_from(start).trim().to_string();
                Ok::<_, ParseError<()>>(supported(&name, &value))
            }) {
                return Ok(Condition::Supports(holds));
            }
            while input.next().is_ok() {}
            Ok(Condition::Unknown)
        }),
        Token::Function(name) if name.eq_ignore_ascii_case("selector") => {
            let holds = input.parse_nested_block(|input| {
                Ok::<_, ParseError<()>>(parse_selector_list(input).is_ok())
            })?;
            Ok(Condition::Supports(holds))
        }
        Token::Function(_) => {
            input.parse_nested_block(|input| {
                while input.next().is_ok() {}
                Ok::<_, ParseError<()>>(())
            })?;
            Ok(Condition::Unknown)
        }
        _ => invalid(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIGHT: Environment = Environment {
        viewport_width: 800.,
        viewport_height: 600.,
        dark: false,
    };

    fn matches(query: &str, environment: &Environment) -> bool {
        MediaList::parse_text(query).matches(environment)
    }

    #[test]
    fn test_media_queries() {
        let dark = Environment {
            dark: true,
            ..LIGHT
        };
        assert!(matches("", &LIGHT));
        assert!(matches("screen", &LIGHT));
        assert!(matches("all and (min-width: 600px)", &LIGHT));
        assert!(!matches("print", &LIGHT));
        assert!(matches("not print", &LIGHT));
        assert!(matches("only screen and (max-width: 50em)", &LIGHT));
        assert!(!matches("only screen and (max-width: 720px)", &LIGHT));
        assert!(matches("(width >= 40em)", &LIGHT));
        assert!(!matches("(width < 40em)", &LIGHT));
        assert!(matches("(400px <= width <= 900px)", &LIGHT));
        assert!(!matches("(900px < width)", &LIGHT));
        assert!(matches("(orientation: landscape)", &LIGHT));
        assert!(matches("(min-aspect-ratio: 4/3)", &LIGHT));
        assert!(!matches("(prefers-color-scheme: dark)", &LIGHT));
        assert!(matches("(prefers-color-scheme: dark)", &dark));
        assert!(matches("(prefers-color-scheme: light) or (hover)", &dark));
        assert!(matches("not (prefers-color-scheme: dark)", &LIGHT));
        assert!(matches("(hover) and (pointer: fine)", &LIGHT));
        assert!(!matches("(prefers-reduced-motion: reduce)", &LIGHT));
        assert!(!matches("(unknown-feature)", &LIGHT));
        assert!(matches("print, (min-width: 10px)", &LIGHT));
        assert!(!matches("garbage(", &LIGHT));
    }

    #[test]
    fn test_supports() {
        let supported = |name: &str, _: &str| name == "display" || name.starts_with("--");
        let holds = |text: &str| {
            let mut input = Parser::new(text);
            input
                .parse_entirely(|input| Supports::parse(input, &supported))
                .map(|supports| supports.holds())
                .ok()
        };
        assert_eq!(holds("(display: grid)"), Some(true));
        assert_eq!(holds("(mask-type: alpha)"), Some(false));
        assert_eq!(holds("not (mask-type: alpha)"), Some(true));
        assert_eq!(holds("(display: grid) and (--x: 1)"), Some(true));
        assert_eq!(holds("(mask: x) or (display: flex)"), Some(true));
        assert_eq!(holds("selector(a > b)"), Some(true));
        assert_eq!(holds("selector(a:unknown-thing)"), Some(false));
    }
}
