use std::fs;

use serde_json::{Value, json};

use super::{cases::reaches, *};
use crate::{answer, document::Study};

fn is_near(value: f64, wanted: f64, share: f64) {
    assert!(
        (value - wanted).abs() <= share * wanted.abs(),
        "{value} is not {wanted}"
    );
}

fn typed(film: f64, temperature: f64) -> Surroundings {
    Surroundings {
        flow: Flow::Typed,
        film,
        temperature,
        ..Surroundings::default()
    }
}

fn material(conductivity: f64) -> Substance {
    Substance::new("Test", conductivity, 1000., 1000.)
}

#[test]
fn test_a_heat_sink_agrees_with_a_finite_element_program() {
    // FieldCraft gave 67.7 to 68.5 °C for this heat sink, on which 10 W enter
    // all of the back.
    let sink = Sink {
        width: 40.,
        count: 8,
        height: 20.,
        thickness: 2.,
        ..Sink::default()
    };
    let state = sink.state(&typed(10., 25.), 10., 1.);
    assert!((67.7..=68.5).contains(&state.base), "{}", state.base);
}

#[test]
fn test_a_heat_sink_in_still_air_is_as_in_catalogues() {
    // Extruded heat sinks of this size are sold with 5 to 8 K/W at 50 K.
    let state = Sink::default().state(&Surroundings::default(), 8., 1.);
    let resistance = (state.base - 25.) / 8.;
    assert!((4.5..=8.5).contains(&resistance), "{resistance}");
}

#[test]
fn test_the_way_of_the_heat_adds_up() {
    let design = Design::default();
    let (chip, sink, around) = (&design.chip, &design.sink, &design.around);
    let path = chip.path(sink, around, 10., 1.);
    let total: f64 = path.iter().map(|place| place.resistance).sum();
    is_near(path[0].temperature, 25. + 10. * total, 1e-6);
    assert!(
        path.windows(2)
            .all(|pair| pair[0].temperature > pair[1].temperature)
    );
    // 0.2 mm of 1.5 W/(m·K) under 150 mm².
    is_near(path[1].resistance, 0.889, 1e-3);

    let most = chip.most_heat(sink, around, 1.).unwrap();
    is_near(chip.junction(sink, around, most, 1.), chip.limit, 1e-4);
    // The data sheet value alone: 62 K/W.
    is_near(chip.path_alone(around, 1., 1.)[0].temperature, 87., 1e-6);
}

#[test]
fn test_heat_spreads_in_the_base() {
    let mut sink = Sink::default();
    // A contact as large as the base leaves only the way through the base.
    let area = 0.06 * 0.05;
    is_near(sink.spreading(area, 5.), 0.005 / (167. * area), 0.01);
    // A small source on a thick block is nearly one on a half space, whose mean
    // temperature gives 8 / (3 π² k a).
    (sink.length, sink.width, sink.base) = (1000., 1000., 500.);
    let radius: f64 = 0.005;
    let half_space = 8. / (3. * std::f64::consts::PI.powi(2) * 167. * radius);
    is_near(
        sink.spreading(std::f64::consts::PI * radius * radius, 0.01),
        half_space,
        0.06,
    );
}

#[test]
fn test_a_wall_is_as_in_the_textbook() {
    // Two layers between two films, by hand: 1/10 + 0.02/0.5 + 0.1/0.04 + 1/25.
    let layer = |conductivity, thickness| Layer {
        material: material(conductivity),
        thickness,
    };
    let wall = Wall {
        area: 2.,
        inside: 20.,
        outside: -10.,
        inside_film: 10.,
        outside_film: 25.,
        count: 2,
        layers: vec![layer(0.5, 20.), layer(0.04, 100.)],
    };
    is_near(wall.flux(), 30. / 2.68, 1e-9);
    let profile = wall.profile();
    assert_eq!(profile.len(), 3);
    is_near(profile[0][1], 20. - 3. / 2.68, 1e-9);
    is_near(profile[2][1], -10. + 30. / 2.68 / 25., 1e-9);
}

#[test]
fn test_a_rod_is_as_in_the_textbook() {
    // Incropera, example 3.9: a very long copper rod of 5 mm at 100 °C, in air
    // of 25 °C with 100 W/(m²·K), loses 8.3 W.
    let rod = Fin {
        shape: Shape::Round,
        material: material(398.),
        root: 100.,
        length: 1000.,
        width: 1.,
        thickness: 5.,
    };
    let state = rod.state(&typed(100., 25.), 1.);
    is_near(state.heat, 8.3, 0.01);
    is_near(state.profile[60][1], 25., 0.01);
    is_near(state.profile[0][1], 100., 1e-9);

    // A short fin loses what its surface can.
    let short = Fin { length: 5., ..rod };
    let state = short.state(&typed(1., 25.), 1.);
    is_near(state.efficiency, 1., 0.001);
    let area = std::f64::consts::PI * (0.005 * 0.005 + 0.0025 * 0.0025);
    is_near(state.heat, area * 75., 0.001);
}

#[test]
fn test_a_block_warms_up_as_an_exponential() {
    let block = Block {
        material: material(500.),
        start: 20.,
        heat: 10.,
        target: None,
        duration: Some(100.),
        ..Block::default()
    };
    let state = block.state(&typed(20., 20.), 1.);
    // 120 g, and 184 cm² of surface.
    let area = 0.0184;
    is_near(state.mass, 0.12, 1e-9);
    is_near(state.settled, 20. + 10. / (20. * area), 1e-6);
    let constant = 120. / (20. * area);
    is_near(state.time_constant, constant, 1e-6);
    for [time, warm] in state.course.iter().step_by(50) {
        let exact = 20. + 10. / (20. * area) * (1. - (-time / constant).exp());
        is_near(*warm, exact, 1e-4);
    }
    let half = 20. + 5. / (20. * area);
    let reached = reaches(&state.course, half).unwrap();
    is_near(reached, constant * 2_f64.ln(), 0.001);
    assert!(reaches(&state.course, 300.).is_none());
}

struct Test {
    _folder: tempfile::TempDir,
    study: Option<Box<dyn Study>>,
}

impl Test {
    fn new(text: &str) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.heat");
        fs::write(&file, text).unwrap();
        let mut study = None;
        let recovery = folder.path().join("copies");
        let open = json!({ "path": file, "recovery": recovery });
        answer(&mut study, "open", open).unwrap();
        Self {
            _folder: folder,
            study,
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> Result<Value> {
        answer(&mut self.study, method, params)
    }

    fn section(&mut self, name: &str) -> Value {
        let frame = self.ask("frame", json!({})).unwrap();
        let sections = frame["sections"].as_array().unwrap();
        let section = sections.iter().find(|section| section["name"] == name);
        section.unwrap_or_else(|| panic!("no {name}")).clone()
    }

    fn value(&mut self, section: &str, name: &str) -> Value {
        let section = self.section(section);
        let values = section["values"].as_array().unwrap();
        let value = values.iter().find(|value| value["name"] == name);
        value.unwrap_or_else(|| panic!("no {name}")).clone()
    }

    fn set(&mut self, section: &str, name: &str, text: &str) -> Result<()> {
        let part = self.section(section)["index"].clone();
        let mut text = text.to_owned();
        let value = self.value(section, name);
        if let Some(choices) = value["choices"].as_array() {
            let index = choices.iter().position(|choice| *choice == *text);
            text = index.unwrap().to_string();
        }
        let row = value["row"].clone();
        self.ask(
            "set_value",
            json!({ "part": part, "row": row, "text": text }),
        )?;
        Ok(())
    }

    fn reads(&mut self, section: &str) -> String {
        self.section(section)["readings"].to_string()
    }
}

#[test]
fn test_every_case_can_be_chosen() {
    let mut test = Test::new(r#"{ "version": 1 }"#);
    assert!(test.reads("Chip").contains("it needs one"));
    for (name, section, chart) in [
        ("Heat Through a Wall", "Wall", "path"),
        ("One Fin or Rod", "Fin", "path"),
        ("Warming Up or Cooling Down", "Block", "time"),
        ("Chip and Heat Sink", "Chip", "path"),
    ] {
        test.set("Estimate", "What", name).unwrap();
        assert!(test.reads(section).contains("="), "{name}");
        let frame = test.ask("frame", json!({})).unwrap();
        assert_eq!(frame["charts"][0]["id"], chart);
        let text = frame.to_string();
        assert!(
            !text.contains("NaN") && !text.contains("null,null"),
            "{text}"
        );
    }
    test.set("Estimate", "What", "Heat Through a Wall").unwrap();
    test.set("Wall", "Layers", "4").unwrap();
    test.set("Wall", "Layer 4", "Alumina 96%").unwrap();
    let points = test.ask("frame", json!({})).unwrap();
    assert_eq!(
        points["charts"][0]["lines"][0]["points"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    test.set("Wall", "Layers", "1").unwrap();
}

#[test]
fn test_impossible_values_are_refused() {
    let mut test = Test::new(r#"{ "version": 1 }"#);
    assert!(test.set("Heat Sink", "Fins", "40").is_err());
    assert!(test.set("Chip", "Contact Length", "70").is_err());
    assert!(test.set("Chip", "Heat", "-1").is_err());
    test.set("Cooling", "Medium", "Water").unwrap();
    assert!(test.set("Cooling", "Water Temperature", "120").is_err());
    let choices = test.value("Cooling", "Cooled By")["choices"].to_string();
    assert!(!choices.contains("Closed Box"));
    test.set("Estimate", "What", "One Fin or Rod").unwrap();
    assert!(test.set("Fin", "Temperature at Root", "25").is_err());
}

#[test]
fn test_every_cooling_works_for_every_case() {
    let mut test = Test::new(r#"{ "version": 1 }"#);
    for case in [
        "Chip and Heat Sink",
        "One Fin or Rod",
        "Warming Up or Cooling Down",
    ] {
        test.set("Estimate", "What", case).unwrap();
        for cooling in ["Fan", "Closed Box", "Known Cooling Rate", "Still Air"] {
            test.set("Cooling", "Cooled By", cooling).unwrap();
            let text = test.ask("frame", json!({})).unwrap().to_string();
            assert!(!text.contains("NaN") && !text.contains("inf"), "{text}");
        }
    }
}

#[test]
fn test_a_heat_sink_and_a_fan_are_fitted() {
    let mut test = Test::new(r#"{ "version": 1 }"#);
    test.set("Chip", "Heat", "15").unwrap();
    test.ask("tune", json!({ "style": "sink" })).unwrap();
    let design = |test: &mut Test| {
        let height = test.value("Heat Sink", "Fin Height")["text"].clone();
        let height = height.as_str().unwrap().trim_end_matches(" mm");
        height.parse::<f64>().unwrap()
    };
    let height = design(&mut test);
    assert!(
        !test.section("Chip")["readings"]
            .to_string()
            .contains("Too warm")
    );
    // A fin less high is not enough.
    let frame = test.ask("frame", json!({})).unwrap();
    assert!(!frame["warnings"].to_string().contains("can pass its limit"));
    test.set("Heat Sink", "Fin Height", &(height * 0.7).to_string())
        .unwrap();
    let frame = test.ask("frame", json!({})).unwrap();
    assert!(frame["warnings"].to_string().contains("limit"));
    test.ask("tune", json!({ "style": "fan" })).unwrap();
    let frame = test.ask("frame", json!({})).unwrap();
    assert!(!frame["warnings"].to_string().contains("limit"));
    assert_eq!(frame["charts"].as_array().unwrap().len(), 4);

    test.set("Chip", "Heat", "2000").unwrap();
    let error = test.ask("tune", json!({ "style": "sink" })).unwrap_err();
    assert!(error.contains("No heat sink"), "{error}");
}

#[test]
fn test_a_heat_sink_becomes_a_part() {
    let mut test = Test::new(r#"{ "version": 1 }"#);
    let made = test.ask("solid", json!({})).unwrap();
    let commands = made["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 8);
    assert_eq!(commands[6]["params"]["corner"], json!([0., 48.5, 5.]));
    assert_eq!(commands[7]["params"]["tools"].as_array().unwrap().len(), 6);
    test.set("Chip", "Heat Sink", "0").unwrap();
    assert!(test.ask("solid", json!({})).is_err());
}

#[test]
fn test_own_materials_are_offered() {
    let folder = tempfile::tempdir().unwrap();
    let own = folder.path().join("materials.json");
    let mut library = Library::supplied_only().unwrap();
    let name = library.add(None).unwrap();
    let mut material = library.find(&name).unwrap().clone();
    material.set(Property::Conductivity, Some(42.)).unwrap();
    library
        .edit(&name, |it| {
            *it = material.clone();
            Ok(())
        })
        .unwrap();
    library.write(&own).unwrap();
    let read = Library::read(&own).unwrap();
    let substance = Substance::of(read.find(&name).unwrap()).unwrap();
    assert_eq!(substance.conductivity, 42.);
    assert!(!substance.can_store_heat());
}
