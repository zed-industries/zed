//! Runs CircuitJS1 for Zee, as a process without a window.
//!
//! It reads JSON-RPC requests from its input, one in each line, and answers
//! them in order. Zee asks for each frame, so the simulation stands still
//! while nobody looks at it.

mod catalogue;
mod circuit;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    io::{self, BufRead as _, Write as _},
    path::PathBuf,
};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use circuit::{Circuit, FrameRequest, Result};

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
struct Place {
    class: Option<String>,
}

#[derive(Deserialize)]
struct Row {
    part: usize,
    row: usize,
    #[serde(default)]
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
struct SetOption {
    name: String,
    value: f64,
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

pub(crate) fn answer(circuit: &mut Option<Circuit>, method: &str, params: Value) -> Result<Value> {
    if method == "open" {
        let Open { path, recovery } = read(params)?;
        return write(circuit.insert(Circuit::open(path, &recovery)?).state());
    }
    if method == "catalogue" {
        return write(catalogue::entries().collect::<Vec<_>>());
    }
    let circuit = circuit.as_mut().ok_or("No circuit is open.")?;
    match method {
        "state" => return write(circuit.state()),
        "frame" => return write(circuit.frame(read::<FrameRequest>(params)?)?),
        "netlist" => return write(circuit.netlist()),
        "widths" => circuit.set_widths(read::<BTreeMap<char, f64>>(params)?),
        "save" => circuit.save()?,
        "reopen" => circuit.reopen(read::<Flag>(params)?.is_on)?,
        "recover" => circuit.recover(read::<Flag>(params)?.is_on)?,
        "run" => circuit.set_running(read::<Flag>(params)?.is_on),
        "reset" => circuit.reset(),
        "undo" => circuit.undo()?,
        "redo" => circuit.redo()?,
        "place" => circuit.place(read::<Place>(params)?.class.as_deref())?,
        "select" => circuit.select(&read::<Vec<usize>>(params)?),
        "select_all" => circuit.select_all(),
        "delete" => circuit.delete()?,
        "duplicate" => circuit.duplicate()?,
        "set_value" => {
            let Row { part, row, text } = read(params)?;
            circuit.set_value(part, row, &text)?;
        }
        "add_slider" => {
            let Row { part, row, .. } = read(params)?;
            circuit.add_slider(part, row)?;
        }
        "remove_slider" => circuit.remove_slider(read::<Numbered>(params)?.index)?,
        "slide" => {
            let Slide {
                index,
                position,
                is_first,
            } = read(params)?;
            circuit.slide(index, position, is_first)?;
        }
        "add_scope" => circuit.add_scope(read::<Numbered>(params)?.index)?,
        "remove_scope" => circuit.remove_scope(read::<Numbered>(params)?.index)?,
        "scale_scope" => {
            let Numbered { index, is_longer } = read(params)?;
            circuit.scale_scope(index, is_longer)?;
        }
        "set_option" => {
            let SetOption { name, value } = read(params)?;
            circuit.set_option(&name, value)?;
        }
        _ => return Err(format!("There is no command named {method}.")),
    }
    Ok(json!({}))
}

fn main() -> io::Result<()> {
    let mut circuit = None;
    let mut output = io::BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let Request { id, method, params } = match serde_json::from_str(&line?) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("a line is not a request: {error}");
                continue;
            }
        };
        let reply = answer(&mut circuit, &method, params);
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
        keep_copy(&mut circuit, false);
    }
    // The input ends when Zee closes the circuit, and also when Zee crashes.
    keep_copy(&mut circuit, true);
    Ok(())
}

fn keep_copy(circuit: &mut Option<Circuit>, is_last: bool) {
    if let Some(Err(error)) = circuit.as_mut().map(|circuit| circuit.keep_copy(is_last)) {
        eprintln!("{error}");
    }
}
