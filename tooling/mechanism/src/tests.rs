use std::{fs, path::PathBuf};

use serde_json::{Value, json};

use crate::{answer, mechanism::Mechanism};

const EMPTY: &str = r#"{ "version": 1, "has_gravity": true }"#;

struct Test {
    folder: tempfile::TempDir,
    mechanism: Option<Mechanism>,
}

impl Test {
    fn new(text: &str) -> Self {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("a.mechanism"), text).unwrap();
        let mut this = Self {
            folder,
            mechanism: None,
        };
        this.open();
        this
    }

    fn open(&mut self) {
        let folder = self.folder.path();
        let open = json!({ "path": self.file(), "recovery": folder.join("copies") });
        answer(&mut self.mechanism, "open", open).unwrap();
    }

    fn file(&self) -> PathBuf {
        self.folder.path().join("a.mechanism")
    }

    fn try_to(&mut self, method: &str, params: Value) -> Result<Value, String> {
        answer(&mut self.mechanism, method, params)
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.try_to(method, params).unwrap()
    }

    fn frame(&mut self, elapsed: u32, inputs: Value) -> Value {
        let request = json!({
            "elapsed": elapsed, "reach": 3, "grid": 1, "scope_size": [200, 100], "inputs": inputs,
        });
        self.ask("frame", request)
    }

    fn drag(&mut self, from: [f64; 2], to: [f64; 2]) -> Value {
        let inputs = json!([
            { "hover": from },
            { "press": [from[0], from[1], false] },
            { "drag": to },
            { "release": to },
        ]);
        self.frame(0, inputs)
    }

    fn click(&mut self, at: [f64; 2]) -> Value {
        self.drag(at, at)
    }

    fn take(&mut self, tool: &str) {
        self.ask("take", json!({ "tool": tool }));
    }

    fn put_back(&mut self) {
        self.ask("take", json!({ "tool": null }));
    }

    /// A crank of 30 mm at A, a coupler, and a rocker at D, drawn by hand.
    fn four_bar() -> Self {
        let mut test = Self::new(EMPTY);
        test.take("link");
        test.drag([0., 0.], [0., 30.]);
        test.drag([0.4, 30.2], [80., 60.]);
        test.drag([80., 60.], [100., 0.]);
        test.take("ground");
        test.click([100., 0.]);
        test.take("motor");
        let frame = test.click([0., 0.]);
        assert_eq!(frame["links"].as_array().unwrap().len(), 3);
        assert_eq!(frame["joints"].as_array().unwrap().len(), 4);
        assert_eq!(frame["advice"], Value::Null, "{frame}");
        test.put_back();
        test
    }

    /// The position of a joint by its name.
    fn joint(&mut self, name: &str) -> [f64; 2] {
        let frame = self.frame(0, json!([]));
        let joints = frame["joints"].as_array().unwrap();
        let joint = joints.iter().find(|joint| joint["name"] == name).unwrap();
        [0, 1].map(|axis| number(&joint["at"][axis]))
    }

    fn state(&mut self) -> Value {
        self.ask("state", json!({}))
    }

    /// The row and the text of a value of the selected item.
    fn value(&mut self, name: &str) -> (Value, String) {
        let part = self.frame(0, json!([]))["part"].clone();
        let values = part["values"].as_array().unwrap();
        let value = values.iter().find(|value| value["name"] == name);
        let value = value.unwrap_or_else(|| panic!("no {name} in {part}"));
        let text = value["text"].as_str().unwrap_or_default().to_owned();
        (json!({ "part": part["index"], "row": value["row"] }), text)
    }

    fn set(&mut self, name: &str, text: &str) -> Result<Value, String> {
        let (mut value, _) = self.value(name);
        value["text"] = json!(text);
        self.try_to("set_value", value)
    }
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap()
}

fn length([one, other]: [[f64; 2]; 2]) -> f64 {
    (other[0] - one[0]).hypot(other[1] - one[1])
}

#[test]
fn test_draws_runs_and_resets_a_four_bar() {
    let mut test = Test::four_bar();
    let coupler = length([test.joint("B"), test.joint("C")]);
    let frame = test.frame(500, json!([]));
    assert_eq!(frame["time"], "0.00 s");
    test.ask("run", json!({ "is_on": true }));
    // Longer than one frame may work, so in parts: a quarter turn at 60 rpm.
    for _ in 0..25 {
        test.frame(10, json!([]));
    }
    let frame = test.frame(0, json!([]));
    assert_eq!(
        (&frame["is_running"], &frame["stopped"]),
        (&json!(true), &Value::Null)
    );
    assert_eq!(frame["time"], "0.25 s");
    assert!(length([test.joint("B"), [-30., 0.]]) < 0.05);
    assert!((length([test.joint("B"), test.joint("C")]) - coupler).abs() < 0.01);
    test.ask("reset", json!({}));
    let frame = test.frame(100, json!([]));
    assert_eq!(
        (&frame["is_running"], &frame["is_at_start"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(test.joint("B"), [0., 30.]);
}

#[test]
fn test_every_edit_is_one_step_to_undo() {
    let mut test = Test::four_bar();
    // Three links, one ground, and one motor, which brings its own ground.
    assert_eq!(test.state()["undo"], 5);
    test.click([0., 30.]);
    assert_eq!(test.state()["undo"], 5);
    test.drag([0., 30.], [0.2, 40.3]);
    assert_eq!(test.joint("B"), [0., 40.]);
    assert_eq!(test.state()["undo"], 6);
    test.ask("undo", json!({}));
    assert_eq!(test.joint("B"), [0., 30.]);
    test.ask("redo", json!({}));
    assert_eq!(test.joint("B"), [0., 40.]);
    for _ in 0..6 {
        test.ask("undo", json!({}));
    }
    assert_eq!(test.state()["parts"], 0);
    assert!(test.try_to("undo", json!({})).is_err());
}

#[test]
fn test_a_length_changes_one_link_only_also_while_running() {
    let mut test = Test::four_bar();
    let sides = |test: &mut Test| {
        [["A", "B"], ["B", "C"], ["C", "D"]].map(|side| length(side.map(|name| test.joint(name))))
    };
    let before = sides(&mut test);
    test.click([40., 45.]);
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..30 {
        test.frame(10, json!([]));
    }
    test.set("Length B–C", "90 mm").unwrap();
    let after = sides(&mut test);
    assert!((after[1] - 90.).abs() < 1e-6, "{after:?}");
    assert!((after[0] - before[0]).abs() < 1e-6 && (after[2] - before[2]).abs() < 1e-6);
    let frame = test.frame(0, json!([]));
    assert_eq!(
        (&frame["is_running"], &frame["is_at_start"]),
        (&json!(true), &json!(false))
    );
    let refused = test.set("Length B–C", "900").unwrap_err();
    assert!(refused.contains("cannot be put together"), "{refused}");
    assert!(test.set("Length B–C", "long").is_err());
    assert!(test.set("Length B–C", "0").is_err());
}

#[test]
fn test_a_slider_is_one_step_and_a_joint_on_a_link_draws_a_path() {
    let mut test = Test::four_bar();
    test.take("joint");
    test.drag([40., 45.], [35., 80.]);
    test.take("trace");
    let frame = test.click([35., 80.]);
    assert_eq!(frame["paths"][0].as_array().unwrap().len(), 181);
    let ends = [0, 180].map(|index| [0, 1].map(|axis| number(&frame["paths"][0][index][axis])));
    assert!(length(ends) < 1e-6, "the path is not closed: {ends:?}");

    test.put_back();
    test.click([90., 30.]);
    let (value, text) = test.value("Length C–D");
    assert_eq!(text, "63.246 mm");
    test.ask("add_slider", value.clone());
    assert!(test.try_to("add_slider", value).is_err());
    let undo = number(&test.state()["undo"]);
    for (step, position) in [0.5, 0.55, 0.6].into_iter().enumerate() {
        let slide = json!({ "index": 0, "position": position, "is_first": step == 0 });
        test.ask("slide", slide);
    }
    assert_eq!(number(&test.state()["undo"]), undo + 1.);
    let frame = test.frame(0, json!([]));
    // Values have three digits behind the point.
    assert!((number(&frame["sliders"][0]["position"]) - 0.6).abs() < 1e-4);
    test.ask("undo", json!({}));
    assert_eq!(test.value("Length C–D").1, "63.246 mm");
}

#[test]
fn test_plots_and_readings_tell_the_motion() {
    let mut test = Test::four_bar();
    test.click([0., 0.]);
    let part = test.frame(0, json!([]))["part"].clone();
    let quantities = part["quantities"].as_array().unwrap();
    assert!(quantities.iter().any(|quantity| quantity["id"] == "torque"));
    let id = part["index"].clone();
    test.ask("add_scope", json!({ "item": id, "quantity": "torque" }));
    assert!(
        test.try_to("add_scope", json!({ "item": id, "quantity": "length" }))
            .is_err()
    );
    test.click([0., 30.]);
    let id = test.frame(0, json!([]))["part"]["index"].clone();
    test.ask("add_scope", json!({ "item": id, "quantity": "speed" }));
    test.ask("scale_scope", json!({ "index": 1, "is_longer": false }));
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..100 {
        test.frame(10, json!([]));
    }
    let frame = test.frame(0, json!([]));
    let speed = &frame["scopes"][1];
    assert_eq!(speed["title"], "Joint B: Speed");
    // 30 mm at one turn a second.
    let columns = speed["plots"][0]["columns"].as_array().unwrap();
    assert_eq!(columns.len(), 200);
    for column in columns {
        assert!((number(&column[1]) - 0.188_496).abs() < 1e-4, "{column}");
    }
    let torque = &frame["scopes"][0]["plots"][0];
    assert_ne!(torque["highest"], torque["lowest"]);
    assert!(
        frame["part"]["readings"]
            .to_string()
            .contains("Speed = 188.5 mm/s")
    );
    // The values that are left belong to the plot that is left.
    test.ask("remove_scope", json!({ "index": 0 }));
    let frame = test.frame(0, json!([]));
    assert!((number(&frame["scopes"][0]["plots"][0]["columns"][199][1]) - 0.1885).abs() < 1e-3);
}

#[test]
fn test_a_hand_moves_and_pulls_without_a_change() {
    let mut test = Test::four_bar();
    let undo = test.state()["undo"].clone();
    test.take("hand");
    test.drag([0., 30.], [-60., 0.]);
    assert!(length([test.joint("B"), [-30., 0.]]) < 0.5);
    assert_eq!(test.state()["undo"], undo);
    // Motors go on from there.
    test.ask("run", json!({ "is_on": true }));
    test.frame(10, json!([]));
    assert!(length([test.joint("B"), [-30., 0.]]) < 3.);

    // A pendulum follows the mouse while it swings.
    let mut test = Test::new(EMPTY);
    test.take("link");
    test.drag([0., 0.], [0., -50.]);
    test.take("ground");
    test.click([0., 0.]);
    test.put_back();
    test.ask("run", json!({ "is_on": true }));
    test.frame(10, json!([]));
    test.frame(
        10,
        json!([{ "press": [0., -50., false] }, { "drag": [50., 0.] }]),
    );
    for _ in 0..60 {
        test.frame(10, json!([]));
    }
    let end = test.joint("B");
    assert!(length([end, [50., 0.]]) < 8., "{end:?}");
    test.frame(10, json!([{ "release": [50., 0.] }]));
    for _ in 0..10 {
        test.frame(10, json!([]));
    }
    assert!(test.joint("B")[1] < -5.);
}

#[test]
fn test_tells_what_is_wrong_with_a_mechanism() {
    let mut test = Test::new(EMPTY);
    test.take("link");
    let frame = test.drag([0., 0.], [0., 30.]);
    assert!(
        frame["advice"]
            .as_str()
            .unwrap()
            .contains("fixed to the ground")
    );
    test.take("ground");
    test.click([0., 0.]);
    let frame = test.click([0., 30.]);
    assert!(
        frame["advice"]
            .as_str()
            .unwrap()
            .contains("nothing can move")
    );

    // The crank is longer than the other links allow.
    let mut test = Test::four_bar();
    test.click([0., 15.]);
    test.set("Length A–B", "60").unwrap();
    let frame = test.frame(0, json!([]));
    assert!(
        frame["advice"]
            .as_str()
            .unwrap()
            .contains("cannot go all the way"),
        "{frame}"
    );
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..110 {
        test.frame(10, json!([]));
    }
    let frame = test.frame(0, json!([]));
    assert!(
        frame["stopped"].as_str().unwrap().contains("lock"),
        "{frame}"
    );
    assert_eq!(frame["is_running"], false);
}

#[test]
fn test_deleting_takes_what_cannot_be_alone() {
    let mut test = Test::four_bar();
    test.take("spring");
    test.drag([0., 0.], [80., 60.]);
    test.put_back();
    test.click([80., 60.]);
    test.ask("delete", json!({}));
    let frame = test.frame(0, json!([]));
    assert_eq!(frame["links"].as_array().unwrap().len(), 1);
    assert_eq!(frame["springs"], json!([]));
    // D stays, because it is fixed to the ground.
    assert_eq!(frame["joints"].as_array().unwrap().len(), 3);
    test.ask("select_all", json!({}));
    test.ask("delete", json!({}));
    assert_eq!(test.state()["parts"], 0);
}

#[test]
fn test_saves_whole_files_and_keeps_unsaved_work() {
    let mut test = Test::four_bar();
    test.ask("save", json!({}));
    assert_eq!(test.state()["is_modified"], false);
    let saved = fs::read_to_string(test.file()).unwrap();
    test.open();
    assert_eq!(test.joint("B"), [0., 30.]);
    test.ask("save", json!({}));
    assert_eq!(fs::read_to_string(test.file()).unwrap(), saved);

    test.drag([0., 30.], [0., 35.]);
    test.mechanism.as_mut().unwrap().keep_copy(true).unwrap();
    test.open();
    assert_eq!(test.state()["has_recovery"], true);
    assert!(
        test.try_to("undo", json!({}))
            .unwrap_err()
            .contains("recovered")
    );
    test.ask("recover", json!({ "is_on": true }));
    assert_eq!(test.joint("B"), [0., 35.]);

    fs::write(test.file(), "someone else's").unwrap();
    assert_eq!(test.state()["is_changed_on_disk"], true);
    assert!(test.try_to("save", json!({})).is_err());
    assert_eq!(fs::read_to_string(test.file()).unwrap(), "someone else's");
}

#[test]
fn test_refuses_files_that_it_would_damage() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("a.mechanism");
    let joint = |id: u32| json!({ "id": id, "name": "A", "at": [id, 0] });
    for (design, reason) in [
        (json!({ "version": 2, "has_gravity": true }), "version 2"),
        (
            json!({ "version": 1, "has_gravity": true, "belts": [] }),
            "belts",
        ),
        (
            json!({ "version": 1, "has_gravity": true, "joints": [joint(1), joint(1)] }),
            "number 1",
        ),
        (
            json!({ "version": 1, "has_gravity": true, "joints": [joint(1)],
                    "links": [{ "id": 2, "name": "Bar", "joints": [1, 9] }] }),
            "Bar",
        ),
    ] {
        fs::write(&file, design.to_string()).unwrap();
        let open = json!({ "path": file, "recovery": folder.path() });
        let error = answer(&mut None, "open", open).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn test_a_typed_length_defines_a_link() {
    let mut test = Test::new(EMPTY);
    test.take("link");
    // The button is still pressed when the length is typed.
    test.frame(
        0,
        json!([{ "press": [0., 0., false] }, { "drag": [30., 40.] }]),
    );
    test.ask("set_typed_length", json!({ "text": "100" }));
    let frame = test.frame(0, json!([{ "release": [30., 40.] }]));
    assert_eq!(frame["links"].as_array().unwrap().len(), 1);
    assert_eq!(frame["links"][0]["lengths"][0]["text"], "100 mm");
    assert!(length([test.joint("B"), [60., 80.]]) < 1e-9);
    assert_eq!(test.state()["undo"], 1);

    // The link that was just drawn is still selected.
    test.ask("set_typed_length", json!({ "text": "50 mm" }));
    assert_eq!(test.joint("A"), [0., 0.]);
    assert!(length([test.joint("B"), [30., 40.]]) < 1e-6);
    let mut refuse = |text: &str| {
        let typed = json!({ "text": text });
        test.try_to("set_typed_length", typed).unwrap_err()
    };
    assert!(refuse("0").contains("more than zero"));
    refuse("long");
    test.ask("select", json!([]));
    let typed = json!({ "text": "20" });
    assert!(test.try_to("set_typed_length", typed).is_err());
}

#[test]
fn test_a_thicker_link_is_heavier() {
    let mut test = Test::four_bar();
    test.click([0., 15.]);
    assert_eq!(test.value("Thickness").1, "4 mm");
    let mass = test.value("Mass").1;
    assert_eq!(mass, "4.536 g");
    test.set("Thickness", "8").unwrap();
    assert_eq!(test.value("Mass").1, "9.072 g");
    assert_eq!(
        test.ask("solid_source", json!({}))["thicknesses"],
        json!([8., 4., 4.])
    );
    assert!(test.set("Thickness", "0").is_err());
    test.ask("save", json!({}));
    let text = fs::read_to_string(test.file()).unwrap();
    assert_eq!(text.matches("thickness").count(), 1, "{text}");
    test.open();
    test.click([0., 15.]);
    assert_eq!(test.value("Thickness").1, "8 mm");
    // A mass that a person gave stays.
    test.set("Mass", "20").unwrap();
    test.set("Thickness", "2").unwrap();
    assert_eq!(test.value("Mass").1, "20 g");
}

#[test]
fn test_limits_of_joints_hold_and_tell_what_they_block() {
    let mut test = Test::four_bar();
    test.click([0., 0.]);
    let switch = |test: &mut Test, is_on: &str| test.set("Limit Angle", is_on).unwrap();
    switch(&mut test, "1");
    assert_eq!(test.value("Lowest Angle").1, "45°");
    assert_eq!(test.value("Highest Angle").1, "135°");
    test.set("Lowest Angle", "60").unwrap();
    assert!(test.set("Highest Angle", "50").is_err());
    assert!(test.set("Highest Angle", "430").is_err());
    let source = test.ask("solid_source", json!({}));
    let limits = [0, 1].map(|side| number(&source["limits"][0][side]));
    assert!((limits[0] + 30.).abs() < 1e-9 && (limits[1] - 45.).abs() < 1e-9);
    let range = [0, 1].map(|side| number(&source["motor_range"][side]));
    assert!((range[0] + 30.).abs() < 1e-9 && (range[1] - 45.).abs() < 1e-9);
    let frame = test.frame(0, json!([]));
    assert_eq!(frame["advice"], Value::Null);
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..100 {
        let frame = test.frame(10, json!([]));
        let angle = number(&frame["joints"][0]["limits"]["angle"]);
        assert!((59.9..=135.1).contains(&angle), "{angle}");
        assert_eq!(frame["stopped"], Value::Null);
    }
    test.ask("save", json!({}));
    test.open();
    test.click([0., 0.]);
    assert_eq!(test.value("Lowest Angle").1, "60°");
    // Without its own limits, the motor runs until the rocker is at its limit.
    switch(&mut test, "0");
    test.click([100., 0.]);
    switch(&mut test, "1");
    let angle = number(&test.frame(0, json!([]))["joints"][3]["limits"]["angle"]);
    test.set("Lowest Angle", &(angle - 5.).to_string()).unwrap();
    test.set("Highest Angle", &(angle + 5.).to_string())
        .unwrap();
    let frame = test.frame(0, json!([]));
    let advice = frame["advice"].as_str().unwrap();
    assert!(advice.contains("cannot go all the way"), "{advice}");
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..100 {
        test.frame(10, json!([]));
    }
    let stopped = test.frame(0, json!([]))["stopped"].clone();
    assert!(stopped.to_string().contains("Joint D"), "{stopped}");

    // A hand cannot push it past the limit either.
    test.ask("reset", json!({}));
    test.take("hand");
    let mut inputs = vec![json!({ "press": [0., 30., false] })];
    for degrees in (0..=90).step_by(2) {
        let (sine, cosine) = f64::from(90 + degrees).to_radians().sin_cos();
        inputs.push(json!({ "drag": [30. * cosine, 30. * sine] }));
    }
    let frame = test.frame(0, Value::Array(inputs));
    let shown = &frame["joints"][3]["limits"];
    let excess = (number(&shown["angle"]) - angle).abs();
    assert!((3. ..=5.01).contains(&excess), "{excess}");

    // A joint outside its limits does not start.
    test.ask("reset", json!({}));
    test.put_back();
    test.click([100., 0.]);
    test.set("Highest Angle", &(angle - 1.).to_string())
        .unwrap();
    let frame = test.frame(0, json!([]));
    assert!(frame["advice"].as_str().unwrap().contains("does not start"));
}

#[test]
fn test_a_person_shapes_the_motion_of_a_limited_motor() {
    let mut test = Test::four_bar();
    test.click([0., 0.]);
    let id = test.frame(0, json!([]))["part"]["index"].clone();
    let smooth = json!({ "joint": id, "preset": "smooth" });
    assert!(test.try_to("choose_curve", smooth.clone()).is_err());
    test.set("Limit Angle", "1").unwrap();
    test.ask("choose_curve", smooth);
    let motion = test.frame(0, json!([]))["part"]["motion"].clone();
    assert_eq!(motion["points"].as_array().unwrap().len(), 5);
    assert_eq!(motion["speeds"].as_array().unwrap().len(), 61);

    let undo = number(&test.state()["undo"]);
    for (step, speed) in [0.4, 0.5, 0.6].into_iter().enumerate() {
        let points = json!([[0., 0.], [0.5, speed], [1., 0.]]);
        let curve = json!({ "item": id, "points": points, "is_first": step == 0 });
        test.ask("set_curve", curve);
    }
    assert_eq!(number(&test.state()["undo"]), undo + 1.);
    for wrong in [
        json!([[0., 0.5], [1., 0.]]),
        json!([[0., 0.], [0.5, 1.5], [1., 0.]]),
        json!([[0., 0.], [0.5, 0.01], [1., 0.]]),
        json!([[0., 0.], [0.5, 0.5], [0.501, 0.5], [1., 0.]]),
    ] {
        let curve = json!({ "item": id, "points": wrong, "is_first": true });
        assert!(test.try_to("set_curve", curve).is_err());
    }

    let speed = |test: &mut Test| {
        let motion = test.frame(0, json!([]))["part"]["motion"].clone();
        motion["facts"][0].as_str().unwrap().to_owned()
    };
    assert_eq!(speed(&mut test), "Top speed = 36.0 rpm");
    test.set("Max. Acceleration", "100°/s²").unwrap();
    assert_ne!(speed(&mut test), "Top speed = 36.0 rpm");
    test.set("Max. Acceleration", "").unwrap();
    assert_eq!(speed(&mut test), "Top speed = 36.0 rpm");

    let angles = test.ask("solid_source", json!({}))["motor_angles"].clone();
    let angles: Vec<_> = angles.as_array().unwrap().iter().map(number).collect();
    assert_eq!(angles.len(), 73);
    assert!(angles[0].abs() < 1e-6 && angles[72].abs() < 1e-6);
    let highest = angles.iter().copied().fold(0., f64::max);
    assert!((44. ..=45.001).contains(&highest), "{highest}");

    test.set("Max. Torque", "0.001").unwrap();
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..50 {
        test.frame(10, json!([]));
    }
    let frame = test.frame(0, json!([]));
    assert!(
        frame["overload"].as_str().unwrap().contains("motor at A"),
        "{frame}"
    );
    assert!(frame["part"]["motion"]["now"].is_number());
    test.set("Max. Torque", "10000").unwrap();
    assert_eq!(test.frame(10, json!([]))["overload"], Value::Null);
    test.ask("save", json!({}));
    test.open();
}

#[test]
fn test_draws_gears_and_a_cam_that_run() {
    let mut test = Test::new(EMPTY);
    test.take("gears");
    let frame = test.drag([0., 0.], [60., 0.]);
    // Both wheels get a link, so that a motor or another link can use them.
    assert_eq!(frame["links"].as_array().unwrap().len(), 2, "{frame}");
    assert_eq!(frame["wheels"].as_array().unwrap().len(), 2);
    let gears = frame["part"]["index"].clone();
    assert_eq!(frame["part"]["name"], "Gears 1");
    let set = |test: &mut Test, item: &Value, row: usize, text: &str| {
        test.try_to(
            "set_value",
            json!({ "part": item, "row": row, "text": text }),
        )
    };
    set(&mut test, &gears, 24, "48").unwrap();
    let frame = test.frame(0, json!([]));
    assert_eq!(frame["part"]["readings"][0], "Ratio = 2 : 1, opposite ways");
    assert!(
        set(&mut test, &gears, 24, "3")
            .unwrap_err()
            .contains("teeth")
    );

    // A third wheel gets teeth of the same size, and meshes with the second.
    let frame = test.drag([60., 0.], [120., 0.]);
    assert_eq!(frame["wheels"].as_array().unwrap().len(), 3, "{frame}");
    test.take("motor");
    test.click([0., 0.]);
    test.put_back();
    let start = test.frame(0, json!([]));
    assert_eq!(start["advice"], Value::Null, "{start}");
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..25 {
        test.frame(20, json!([]));
    }
    let frame = test.frame(0, json!([]));
    assert_eq!(frame["stopped"], Value::Null, "{frame}");
    assert_ne!(frame["wheels"][2], start["wheels"][2]);
    let source = test.ask("solid_source", json!({}));
    assert_eq!(source["wheels"].as_array().unwrap().len(), 3);
    assert!(
        number(&source["motor_range"][1]) >= 720.,
        "{}",
        source["motor_range"]
    );

    let mut test = Test::new(EMPTY);
    test.take("cam");
    let frame = test.drag([0., 0.], [0., 40.]);
    assert_eq!(frame["part"]["name"], "Cam 1", "{frame}");
    assert_eq!(frame["links"].as_array().unwrap().len(), 2);
    let cam = frame["part"]["index"].clone();
    assert!(set(&mut test, &cam, 30, "300").unwrap_err().contains("360"));
    set(&mut test, &cam, 30, "10").unwrap();
    let frame = test.frame(0, json!([]));
    assert!(
        frame["advice"].as_str().unwrap().contains("too sharp"),
        "{frame}"
    );
    // The cam goes with the link that turns it.
    let shaft = frame["links"][0]["id"].clone();
    test.ask("select", json!([shaft]));
    test.ask("delete", json!({}));
    let frame = test.frame(0, json!([]));
    assert_eq!(frame["wheels"], json!([]));
}

#[test]
fn test_draws_a_rack_that_goes_back_and_forth() {
    let mut test = Test::new(EMPTY);
    test.take("rack");
    let frame = test.drag([0., 0.], [0., -20.]);
    assert_eq!(frame["part"]["name"], "Rack 1", "{frame}");
    assert_eq!(
        frame["part"]["readings"][0],
        "One turn moves it by 125.664 mm"
    );
    assert_eq!(frame["wheels"].as_array().unwrap().len(), 2);
    test.take("motor");
    test.click([0., 0.]);
    test.put_back();
    let frame = test.frame(0, json!([]));
    let advice = frame["advice"].as_str().unwrap();
    assert!(advice.contains("-180° or 180°"), "{advice}");
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..60 {
        test.frame(20, json!([]));
    }
    let frame = test.frame(0, json!([]));
    assert!(
        frame["stopped"].as_str().unwrap().contains("end of Rack 1"),
        "{frame}"
    );
    test.ask("reset", json!({}));
    test.click([0., 0.]);
    test.set("Limit Angle", "1").unwrap();
    test.set("Friction Coefficient", "0.2").unwrap();
    test.set("Pin Diameter", "8 mm").unwrap();
    let frame = test.frame(0, json!([]));
    assert_eq!(frame["advice"], Value::Null, "{frame}");
    test.ask("run", json!({ "is_on": true }));
    for _ in 0..60 {
        test.frame(20, json!([]));
    }
    assert_eq!(test.frame(0, json!([]))["stopped"], Value::Null);
    let source = test.ask("solid_source", json!({}));
    assert_eq!(source["racks"].as_array().unwrap().len(), 1);
    test.ask("save", json!({}));
    test.open();

    // A bar that no longer slides past its wheel loses its teeth.
    test.take("ground");
    test.click([-62.83185307179586, -20.]);
    let frame = test.frame(0, json!([]));
    assert_eq!(frame["wheels"], json!([]), "{frame}");
}

#[test]
fn test_a_person_draws_the_profile_of_a_cam() {
    let mut test = Test::new(EMPTY);
    test.take("cam");
    let frame = test.drag([0., 0.], [0., 40.]);
    let id = frame["part"]["index"].clone();
    let lift = &frame["part"]["motion"];
    assert_eq!(lift["kind"], "lift");
    assert_eq!(lift["points"].as_array().unwrap().len(), 5, "{lift}");
    let points = json!([[0., 0.], [0.3, 0.5], [0.6, 1.], [1., 0.]]);
    let curve = json!({ "item": id, "points": points, "is_first": true });
    test.ask("set_curve", curve);
    let frame = test.frame(0, json!([]));
    assert_eq!(frame["part"]["motion"]["points"], points);
    let has_angles = |frame: &Value| frame["part"]["values"].to_string().contains("Rises For");
    assert!(!has_angles(&frame));
    let wrong = json!({ "item": id, "points": [[0., 0.2], [1., 0.]], "is_first": true });
    assert!(test.try_to("set_curve", wrong).is_err());
    test.ask("choose_curve", json!({ "cam": id, "preset": "twice" }));
    test.ask("save", json!({}));
    test.open();
    test.ask("select", json!([id]));
    test.ask("choose_curve", json!({ "cam": id, "preset": "angles" }));
    assert!(has_angles(&test.frame(0, json!([]))));
}
