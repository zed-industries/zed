//! Designs wings and propellers: fast methods for the numbers, and a small wind
//! tunnel to see the flow.

mod aerofoil;
mod fluid;
mod marine;
mod propeller;
mod section;
mod space;
mod study;
#[cfg(test)]
mod tests;
mod tunnel;
mod wing;

pub use propeller::Propeller;
pub use wing::Wing;

use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    Result,
    document::Subject,
    fields::{Field, rounded},
};

/// Commands for the engine of Mechanical CAD that build a part, and what a
/// person should know about it.
#[derive(Serialize)]
pub(crate) struct Solid {
    pub commands: Vec<Value>,
    /// The one body that is left at the end.
    pub body: &'static str,
    pub notes: Vec<String>,
    pub options: Vec<SolidOption>,
}

#[derive(Serialize)]
pub(crate) struct SolidOption {
    id: &'static str,
    name: &'static str,
    text: String,
}

impl SolidOption {
    pub fn new(id: &'static str, name: &'static str, value: f64) -> Self {
        Self {
            id,
            name,
            text: rounded(value),
        }
    }
}

pub(crate) fn command(name: &str, parameters: Value) -> Value {
    json!({ "command": name, "params": parameters })
}

/// A closed sketch of a section. The trailing edge is a short straight line,
/// because no real edge is infinitely thin.
fn sketch_section(
    name: &str,
    plane: Value,
    offset: f64,
    points: &[[f64; 2]],
) -> Result<Vec<Value>> {
    let ends = (points.first(), points.last());
    let (Some(first), Some(last)) = ends else {
        return Err("The section has no points.".into());
    };
    Ok(vec![
        command(
            "sketch.create",
            json!({ "plane": plane, "offset": offset, "name": name }),
        ),
        command(
            "sketch.spline.fit_tolerance",
            json!({ "points": points, "tolerance": 0.005 }),
        ),
        command("sketch.line", json!({ "points": [last, first] })),
        command("sketch.finish", json!({})),
    ])
}

/// A typed option of an export, or what is suggested.
pub(crate) fn option(params: &Value, id: &str, suggested: f64, allowed: [f64; 2]) -> Result<f64> {
    let Some(text) = params["options"][id].as_str() else {
        return Ok(suggested);
    };
    let value = crate::fields::parse(text)?;
    if (allowed[0]..=allowed[1]).contains(&value) {
        return Ok(value);
    }
    let [lowest, highest] = allowed.map(rounded);
    Err(format!(
        "The value has to be between {lowest} and {highest}."
    ))
}

/// A new design that begins with what this one has.
#[derive(Serialize)]
struct Transferred {
    files: [Value; 1],
    notes: Vec<String>,
    options: Vec<SolidOption>,
}

impl Transferred {
    fn new<S: Subject>(
        design: &S,
        extension: &str,
        params: &Value,
        notes: Vec<String>,
        options: Vec<SolidOption>,
    ) -> Result<Self> {
        design.check()?;
        let name = params["name"].as_str().unwrap_or("design");
        let text = serde_json::to_string_pretty(design).map_err(|error| error.to_string())?;
        Ok(Self {
            files: [json!({ "name": format!("{name}.{extension}"), "text": text + "\n" })],
            notes,
            options,
        })
    }
}

/// The value as a person would type it.
pub(crate) fn tidy(value: f64) -> f64 {
    rounded(value).parse().unwrap_or(value)
}

/// Refuses values from a file that a person could not type.
pub(crate) fn check_fields(fields: Vec<Field<'_>>) -> Result<()> {
    fields.into_iter().try_for_each(Field::check)
}
