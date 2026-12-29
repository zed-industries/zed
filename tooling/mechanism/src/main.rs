//! Simulates planar mechanisms for Zee, as a process without a window.
//!
//! It reads JSON-RPC requests from its input, one in each line, and answers
//! them in order. Zee asks for each frame, so a mechanism stands still while
//! nobody looks at it.

mod design;
mod hinge;
mod mechanism;
mod mesh;
mod motion;
#[cfg(test)]
mod physics_tests;
mod simulation;
mod solver;
#[cfg(test)]
mod tests;
mod values;

use std::{
    io::{self, BufRead as _, Write as _},
    path::PathBuf,
};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use design::{Quantity, Result};
use mechanism::{FrameRequest, Mechanism, Tool};
use motion::{CurvePoint, LiftPreset, Preset};

#[derive(Deserialize)]
struct Request {
    id: Option<u64>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct Open {
    path: PathBuf,
    recovery: PathBuf,
}

#[derive(Deserialize)]
struct Take {
    tool: Option<Tool>,
}

#[derive(Deserialize)]
struct Row {
    part: u32,
    row: usize,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct Curve {
    item: u32,
    points: Vec<CurvePoint>,
    is_first: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Chosen {
    Motion { joint: u32, preset: Preset },
    Lift { cam: u32, preset: LiftPreset },
}

#[derive(Deserialize)]
struct Typed {
    text: String,
}

#[derive(Deserialize)]
struct Slide {
    index: usize,
    position: f64,
    is_first: bool,
}

#[derive(Deserialize)]
struct Numbered {
    index: usize,
    #[serde(default)]
    is_longer: bool,
}

#[derive(Deserialize)]
struct Scope {
    item: u32,
    quantity: Quantity,
}

#[derive(Deserialize)]
struct Speed {
    speed: f64,
}

#[derive(Deserialize)]
struct Flag {
    is_on: bool,
}

fn read<T: DeserializeOwned>(params: Value) -> Result<T> {
    serde_json::from_value(params).map_err(|error| format!("the request is wrong: {error}"))
}

fn write(reply: impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(reply).map_err(|error| error.to_string())
}

pub(crate) fn answer(
    mechanism: &mut Option<Mechanism>,
    method: &str,
    params: Value,
) -> Result<Value> {
    if method == "open" {
        let Open { path, recovery } = read(params)?;
        return write(mechanism.insert(Mechanism::open(path, &recovery)?).state());
    }
    if method == "catalogue" {
        // Everything that can be drawn is a tool.
        return Ok(json!([]));
    }
    let mechanism = mechanism.as_mut().ok_or("No mechanism is open.")?;
    match method {
        "state" => return write(mechanism.state()),
        "frame" => return write(mechanism.frame(read::<FrameRequest>(params)?)?),
        "solid_source" => return write(mechanism.solid_source()),
        "save" => mechanism.save()?,
        "reopen" => mechanism.reopen(read::<Flag>(params)?.is_on)?,
        "recover" => mechanism.recover(read::<Flag>(params)?.is_on)?,
        "run" => mechanism.set_running(read::<Flag>(params)?.is_on),
        "reset" => mechanism.reset(),
        "undo" => mechanism.undo()?,
        "redo" => mechanism.redo()?,
        "take" => mechanism.set_tool(read::<Take>(params)?.tool),
        "select" => mechanism.select(&read::<Vec<u32>>(params)?),
        "select_all" => mechanism.select_all(),
        "delete" => mechanism.delete()?,
        "set_speed" => mechanism.set_speed(read::<Speed>(params)?.speed)?,
        "set_gravity" => mechanism.set_gravity(read::<Flag>(params)?.is_on)?,
        "set_value" => {
            let Row { part, row, text } = read(params)?;
            mechanism.set_value(part, row, &text)?;
        }
        "set_curve" => {
            let Curve {
                item,
                points,
                is_first,
            } = read(params)?;
            mechanism.set_curve(item, points, is_first)?;
        }
        "choose_curve" => {
            let (item, points) = match read(params)? {
                Chosen::Motion { joint, preset } => (joint, preset.points()),
                Chosen::Lift { cam, preset } => (cam, preset.points()),
            };
            mechanism.set_curve(item, points, true)?;
        }
        "set_typed_length" => {
            mechanism.set_typed_length(&read::<Typed>(params)?.text)?;
        }
        "add_slider" => {
            let Row { part, row, .. } = read(params)?;
            mechanism.add_slider(part, row)?;
        }
        "remove_slider" => mechanism.remove_slider(read::<Numbered>(params)?.index)?,
        "slide" => {
            let Slide {
                index,
                position,
                is_first,
            } = read(params)?;
            mechanism.slide(index, position, is_first)?;
        }
        "add_scope" => {
            let Scope { item, quantity } = read(params)?;
            mechanism.add_scope(item, quantity)?;
        }
        "remove_scope" => mechanism.remove_scope(read::<Numbered>(params)?.index)?,
        "scale_scope" => {
            let Numbered { index, is_longer } = read(params)?;
            mechanism.scale_scope(index, is_longer)?;
        }
        _ => return Err(format!("There is no command named {method}.")),
    }
    Ok(json!({}))
}

fn main() -> io::Result<()> {
    let mut mechanism = None;
    let mut output = io::BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let Request { id, method, params } = match serde_json::from_str(&line?) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("a line is not a request: {error}");
                continue;
            }
        };
        let reply = answer(&mut mechanism, &method, params);
        if let Some(id) = id {
            let reply = match reply {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err(message) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": message },
                }),
            };
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        keep_copy(&mut mechanism, false);
    }
    // The input ends when Zee closes the mechanism, and also when Zee crashes.
    keep_copy(&mut mechanism, true);
    Ok(())
}

fn keep_copy(mechanism: &mut Option<Mechanism>, is_last: bool) {
    if let Some(Err(error)) = mechanism
        .as_mut()
        .map(|mechanism| mechanism.keep_copy(is_last))
    {
        eprintln!("{error}");
    }
}
