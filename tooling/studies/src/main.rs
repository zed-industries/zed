//! Calculates controllers, wings, propellers, and heat for Zee, as a process
//! without a window.
//!
//! It reads JSON-RPC requests from its input, one in each line, and answers
//! them in order. The kind of study follows from the extension of its file.

mod chart;
mod control;
mod document;
mod fields;
mod flow;
mod heat;
mod numbers;
#[cfg(test)]
mod tests;

use std::{
    io::{self, BufRead as _, Write as _},
    path::PathBuf,
};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use document::{Document, Study};

pub type Result<T> = std::result::Result<T, String>;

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
    /// The file with the materials that a person defined.
    #[serde(default)]
    materials: Option<PathBuf>,
}

pub fn read<T: DeserializeOwned>(params: Value) -> Result<T> {
    serde_json::from_value(params).map_err(|error| format!("the request is wrong: {error}"))
}

pub fn write(reply: impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(reply).map_err(|error| error.to_string())
}

fn open(params: Value) -> Result<Box<dyn Study>> {
    let Open {
        path,
        recovery,
        materials,
    } = read(params)?;
    heat::use_materials(materials);
    let extension = path.extension().and_then(|extension| extension.to_str());
    Ok(match extension.unwrap_or_default() {
        "control" => Box::new(Document::<control::Design>::open(path, &recovery)?),
        "wing" => Box::new(Document::<flow::Wing>::open(path, &recovery)?),
        "propeller" => Box::new(Document::<flow::Propeller>::open(path, &recovery)?),
        "heat" => Box::new(Document::<heat::Design>::open(path, &recovery)?),
        _ => return Err(format!("{} is not a study.", path.display())),
    })
}

fn answer(study: &mut Option<Box<dyn Study>>, method: &str, params: Value) -> Result<Value> {
    if method == "open" {
        return study.insert(open(params)?).answer("state", Value::Null);
    }
    if method == "catalogue" {
        // A study has values instead of parts that can be placed.
        return Ok(json!([]));
    }
    let study = study.as_mut().ok_or("No study is open.")?;
    study.answer(method, params)
}

fn main() -> io::Result<()> {
    let mut study = None;
    let mut output = io::BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let Request { id, method, params } = match serde_json::from_str(&line?) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("a line is not a request: {error}");
                continue;
            }
        };
        let reply = answer(&mut study, &method, params);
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
        keep_copy(&mut study, false);
    }
    // The input ends when Zee closes the study, and also when Zee crashes.
    keep_copy(&mut study, true);
    Ok(())
}

fn keep_copy(study: &mut Option<Box<dyn Study>>, is_last: bool) {
    if let Some(Err(error)) = study.as_mut().map(|study| study.keep_copy(is_last)) {
        eprintln!("{error}");
    }
}
