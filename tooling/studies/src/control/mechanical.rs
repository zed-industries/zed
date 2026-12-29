//! Turns a controller into a spring and a damper, where physics allows it.
//!
//! A spring pushes in proportion to the error, and a damper in proportion to
//! the speed. That is a PD controller for a mass that moves in a line.

use serde_json::json;

use super::{Design, ExportRequest, Exported, ExportedFile, Kind, plant::PlantKind};
use crate::{Result, fields::with_unit};

pub fn problem(design: &Design) -> Option<String> {
    let controller = &design.controller;
    let reason = if controller.kind == Kind::Mpc {
        "Prediction needs a computer. Springs and dampers only act on what is there now."
    } else if controller.kind == Kind::Compensator {
        "Free poles and zeros have no simple match in springs and dampers. Choose a PID without an integral."
    } else if design.is_discrete() {
        "Springs and dampers act all the time, not in steps. Choose continuous time."
    } else if design.plant.kind != PlantKind::Mass {
        "Springs and dampers push with a force, so the plant has to be a mass with a spring and a damper."
    } else if controller.integral != 0. {
        "An integral pushes harder for as long as the error lasts. Springs and dampers cannot: they only give back the energy that was put in. Set Integral to 0 to build the rest."
    } else if controller.proportional <= 0. || controller.derivative < 0. {
        "A spring with a stiffness of zero or less, or a damper below zero, cannot be built without a source of energy."
    } else if design.plant.delay > 0. {
        "Springs and dampers act at once, so they cannot be compared with a plant that answers later."
    } else {
        return None;
    };
    Some(reason.into())
}

/// Millimetres in a metre, and grams in a kilogram.
const THOUSAND: f64 = 1e3;

pub fn export(design: &Design, request: &ExportRequest) -> Result<Exported> {
    let (plant, controller) = (&design.plant, &design.controller);
    let wanted = design.test.reference * THOUSAND;
    // The springs keep some length at the largest movement.
    let room = 3. * wanted.abs() + 60.;
    let width = (wanted.abs() / 2.).max(40.);
    let slider = json!({ "slider": { "angle": 0.0 } });
    let joint = |id: u32, name: &str, x: f64, ground: serde_json::Value| json!({ "id": id, "name": name, "at": [x, 0.0], "ground": ground, "is_traced": false });
    let spring =
        |id: u32, name: &str, joints: [u32; 2], stiffness: f64, damping: f64, rest: f64| {
            json!({
                "id": id, "name": name, "joints": joints, "rest_length": rest,
                "stiffness": stiffness / THOUSAND, "damping": damping / THOUSAND,
            })
        };
    let mut springs = Vec::new();
    if plant.stiffness > 0. || plant.damping > 0. {
        let (stiffness, damping) = (plant.stiffness, plant.damping);
        springs.push(spring(6, "Plant", [1, 2], stiffness, damping, room));
    }
    let rest = room - wanted;
    let (stiffness, damping) = (controller.proportional, controller.derivative);
    springs.push(spring(7, "Controller", [3, 4], stiffness, damping, rest));
    let mechanism = json!({
        "version": 1,
        "has_gravity": false,
        "joints": [
            joint(1, "Wall", -room, json!("fixed")),
            joint(2, "Left", 0., slider.clone()),
            joint(3, "Right", width, slider),
            joint(4, "Anchor", width + room, json!("fixed")),
        ],
        "links": [
            { "id": 5, "name": "Mass", "joints": [2, 3], "mass": plant.mass * THOUSAND },
        ],
        "springs": springs,
        "plots": [{ "item": 2, "quantity": "x", "seconds": design.shown_duration().clamp(0.05, 60.) }],
        "sliders": [],
    });
    let text = serde_json::to_string_pretty(&mechanism).map_err(|error| error.to_string())?;
    let mut notes = vec![
        format!("The proportional part is a spring with {}.", with_unit(stiffness, "N/m")),
        format!("The derivative is a damper with {}.", with_unit(damping, "N·s/m")),
        "To change the wanted value, move the anchor. For the first step, the spring starts stretched.".into(),
        "The filter of the derivative is left out. A real damper has a little of it by itself.".into(),
    ];
    let pull = controller.proportional / (controller.proportional + plant.stiffness);
    if plant.stiffness > 0. {
        notes.push(format!(
            "The spring of the plant pulls back, so it stops at {:.0}% of the wanted value.",
            pull * 100.
        ));
    }
    if design.has_limits() {
        notes.push("A spring has no limits, so the limits of the output are left out.".into());
    }
    Ok(Exported {
        files: vec![ExportedFile {
            name: format!("{}.mechanism", request.name),
            text: text + "\n",
        }],
        notes,
        options: Vec::new(),
    })
}
