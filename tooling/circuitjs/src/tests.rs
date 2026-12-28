use std::{fs, path::Path};

use serde_json::{Value, json};

use crate::{answer, catalogue, circuit::Circuit};

const EMPTY: &str = "$ 1 0.000005 10.20027730826997 50 5 50 5e-11\n";
/// 10 V over two resistors of 1 kΩ, with a scope on the second one and a slider
/// for it.
const DIVIDER: &str = "\
$ 1 0.000005 10.20027730826997 50 5 50 5e-11
v 96 256 96 96 0 0 40 10 0 0 0.5
w 96 96 256 96 0
r 256 96 256 176 0 1000
r 256 176 256 256 0 1000
w 256 256 96 256 0
g 96 256 96 288 0 0
o 3 64 0 4098 10 0.1 0 1
38 3 0 100 10000 Load
";

struct Test {
    folder: tempfile::TempDir,
    circuit: Option<Circuit>,
}

impl Test {
    fn new(text: &str) -> Self {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("a.circuit"), text).unwrap();
        let mut this = Self {
            folder,
            circuit: None,
        };
        this.open();
        this
    }

    fn open(&mut self) {
        let folder = self.folder.path();
        let open = json!({ "path": folder.join("a.circuit"), "recovery": folder.join("copies") });
        answer(&mut self.circuit, "open", open).unwrap();
    }

    fn file(&self) -> std::path::PathBuf {
        self.folder.path().join("a.circuit")
    }

    fn copies(&self) -> usize {
        fs::read_dir(self.folder.path().join("copies")).map_or(0, |copies| copies.count())
    }

    fn try_to(&mut self, method: &str, params: Value) -> Result<Value, String> {
        answer(&mut self.circuit, method, params)
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.try_to(method, params).unwrap()
    }

    fn frame(&mut self, inputs: Value) -> Value {
        let size = [800, 600];
        let request =
            json!({ "elapsed": 16, "size": size, "scope_size": [200, 101], "inputs": inputs });
        self.ask("frame", request)
    }

    /// Where a point of the circuit is on the canvas.
    fn on_screen(&mut self, x: f64, y: f64) -> [f64; 2] {
        let view = self.frame(json!([]))["view"].clone();
        let view = [0, 1, 2, 3, 4, 5].map(|index| view[index].as_f64().unwrap());
        [view[0] * x + view[4], view[3] * y + view[5]]
    }

    fn drag(&mut self, from: [f64; 2], to: [f64; 2]) -> Value {
        self.frame(json!([
            { "hover": from },
            { "press": [from[0], from[1], 0] },
            { "drag": to },
            { "release": to },
        ]))
    }

    fn parts(&mut self) -> Vec<Value> {
        self.ask("netlist", json!({})).as_array().unwrap().clone()
    }
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap()
}

#[test]
fn test_every_part_of_the_catalogue_can_be_placed_with_a_click() {
    let mut wrong = Vec::new();
    for entry in catalogue::entries() {
        let mut test = Test::new(EMPTY);
        if test
            .try_to("place", json!({ "class": entry.class }))
            .is_err()
        {
            wrong.push((entry.class, "is unknown"));
            continue;
        }
        let at = [400., 300.];
        test.drag(at, at);
        let expected = usize::from(entry.class != "WireElm");
        if test.parts().len() != expected {
            wrong.push((entry.class, "was not placed"));
        }
        if test.ask("state", json!({}))["undo"] != expected {
            wrong.push((entry.class, "is not one step"));
        }
    }
    assert_eq!(wrong, []);
}

#[test]
fn test_draws_runs_and_measures_a_circuit() {
    let mut test = Test::new(DIVIDER);
    let mut frame = test.frame(json!([]));
    for _ in 0..200 {
        frame = test.frame(json!([]));
    }
    assert!(frame["drawing"].as_array().unwrap().len() > 100);
    assert_eq!(frame["stopped"], Value::Null);
    let plots = frame["scopes"][0]["plots"].as_array().unwrap();
    let last = |plot: &Value| {
        let columns = plot["columns"].as_array().unwrap();
        let seen = columns.iter().rev().find(|column| !column[1].is_null());
        number(&seen.unwrap()[1])
    };
    assert_eq!(plots[0]["unit"], "V");
    assert!((last(&plots[0]) - 5.).abs() < 1e-3);
}

#[test]
fn test_edits_are_steps_that_can_be_undone() {
    let mut test = Test::new(DIVIDER);
    assert_eq!(test.ask("state", json!({}))["is_modified"], false);
    test.ask("set_value", json!({ "part": 3, "row": 0, "text": "4.7k" }));
    assert_eq!(test.parts()[3]["values"][0]["value"], 4700.);
    let refused = test.try_to("set_value", json!({ "part": 3, "row": 0, "text": "many" }));
    assert!(refused.unwrap_err().contains("many"));
    let state = test.ask("state", json!({}));
    assert_eq!(
        (&state["undo"], &state["is_modified"]),
        (&json!(1), &json!(true))
    );

    // A click on a part only selects it, but a drag moves it.
    let from = test.on_screen(256., 216.);
    let frame = test.drag(from, from);
    assert_eq!(frame["selected"], json!([3]));
    assert_eq!(test.ask("state", json!({}))["undo"], 1);
    let to = test.on_screen(320., 216.);
    test.drag(from, to);
    assert_eq!(test.parts()[3]["start"], json!([320, 176]));

    test.ask("undo", json!({}));
    test.ask("undo", json!({}));
    let part = &test.parts()[3];
    assert_eq!(
        (&part["start"], &part["values"][0]["value"]),
        (&json!([256, 176]), &json!(1000.))
    );
    test.ask("redo", json!({}));
    assert_eq!(test.parts()[3]["values"][0]["value"], 4700.);
}

#[test]
fn test_running_does_not_change_the_circuit() {
    let mut test = Test::new(DIVIDER);
    test.ask("select", json!([2]));
    let before = test.ask("state", json!({}));
    for _ in 0..20 {
        test.frame(json!([{ "hover": [100, 100] }, { "pan": [5, 5] }, { "zoom": [1.1, 50, 50] }]));
    }
    assert_eq!(test.ask("state", json!({})), before);
}

#[test]
fn test_scopes_and_sliders_stay_with_their_parts() {
    let mut test = Test::new(DIVIDER);
    test.ask("add_scope", json!({ "index": 2 }));
    test.ask("add_slider", json!({ "part": 2, "row": 0 }));
    assert_eq!(test.frame(json!([]))["scopes"].as_array().unwrap().len(), 2);

    test.ask("select", json!([1]));
    test.ask("delete", json!({}));
    let frame = test.frame(json!([]));
    assert_eq!(frame["scopes"].as_array().unwrap().len(), 2);
    test.ask(
        "slide",
        json!({ "index": 0, "position": 1, "is_first": true }),
    );
    assert_eq!(test.parts()[2]["values"][0]["value"], 10_000.);

    test.ask("select", json!([2]));
    test.ask("delete", json!({}));
    let frame = test.frame(json!([]));
    assert_eq!(frame["scopes"].as_array().unwrap().len(), 1);
    assert_eq!(frame["sliders"].as_array().unwrap().len(), 1);
    test.ask("undo", json!({}));
    assert_eq!(test.frame(json!([]))["scopes"].as_array().unwrap().len(), 2);
}

#[test]
fn test_a_slider_moves_in_one_step() {
    let mut test = Test::new(DIVIDER);
    for (position, value) in [(0., 100.), (0.5, 1000.), (1., 10_000.)] {
        let slide = json!({ "index": 0, "position": position, "is_first": position == 0. });
        test.ask("slide", slide);
        assert_eq!(test.parts()[3]["values"][0]["value"], value);
        let shown = number(&test.frame(json!([]))["sliders"][0]["position"]);
        assert!((shown - position).abs() < 1e-9);
    }
    assert_eq!(test.ask("state", json!({}))["undo"], 1);
    test.ask("undo", json!({}));
    assert_eq!(test.parts()[3]["values"][0]["value"], 1000.);
}

#[test]
fn test_saves_and_reads_the_same_circuit() {
    let mut test = Test::new(DIVIDER);
    test.ask("add_scope", json!({ "index": 2 }));
    let parts = test.parts();
    test.ask("save", json!({}));
    assert_eq!(test.ask("state", json!({}))["is_modified"], false);
    test.circuit = None;
    test.open();
    assert_eq!(test.parts(), parts);
    let frame = test.frame(json!([]));
    assert_eq!(frame["scopes"].as_array().unwrap().len(), 2);
    assert_eq!(frame["sliders"].as_array().unwrap().len(), 1);
}

#[test]
fn test_does_not_write_over_the_changes_of_others() {
    let mut test = Test::new(DIVIDER);
    test.ask("set_value", json!({ "part": 3, "row": 0, "text": "2k" }));
    let theirs = DIVIDER.replace("1000", "150000");
    fs::write(test.file(), &theirs).unwrap();
    assert_eq!(test.ask("state", json!({}))["is_changed_on_disk"], true);
    assert!(test.try_to("save", json!({})).is_err());
    assert!(test.try_to("reopen", json!({ "is_on": false })).is_err());
    assert_eq!(fs::read_to_string(test.file()).unwrap(), theirs);
    test.ask("reopen", json!({ "is_on": true }));
    assert_eq!(test.parts()[3]["values"][0]["value"], 150_000.);
}

#[test]
fn test_unsaved_work_outlives_the_process() {
    let mut test = Test::new(DIVIDER);
    test.ask("set_value", json!({ "part": 3, "row": 0, "text": "2k" }));
    test.circuit.as_mut().unwrap().keep_copy(true).unwrap();
    test.circuit = None;
    test.open();
    assert_eq!(test.ask("state", json!({}))["has_recovery"], true);
    let refused = test.try_to("set_value", json!({ "part": 3, "row": 0, "text": "3k" }));
    assert!(refused.is_err());
    test.ask("recover", json!({ "is_on": true }));
    assert_eq!(test.parts()[3]["values"][0]["value"], 2000.);
    assert_eq!(test.ask("state", json!({}))["is_modified"], true);
    test.ask("save", json!({}));
    assert_eq!(test.copies(), 0);
}

#[test]
fn test_refuses_a_circuit_that_it_would_damage() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("a.circuit");
    fs::write(&file, format!("{DIVIDER}99999 0 0 16 16 0\n")).unwrap();
    assert!(Circuit::open(file, Path::new("/nowhere")).is_err());
}
