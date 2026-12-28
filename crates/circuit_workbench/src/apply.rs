//! Shows what a circuit becomes as a KiCad schematic, and creates it.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, bail, ensure};
use engineering_engine::{Connection, EngineAdapter as _, SaveMode, kelvin::Kelvin};
use engineering_workbench::open_files;
use gpui::{BackgroundExecutor, Task, Window};
use serde_json::{Value, json};
use ui::prelude::*;
use workspace::{WorkbenchKind, Workspace};

use crate::{
    CircuitCanvas,
    circuit_canvas::ApplyToSchematic,
    schematic::{CircuitPart, Plan, plan},
};

/// The endings of the files that make up a KiCad project.
const PROJECT_FILES: [&str; 3] = ["kicad_pro", "kicad_sch", "kicad_pcb"];

/// A schematic that a person looks at before it is created.
pub struct Preview {
    pub plan: Arc<Plan>,
    pub is_creating: bool,
}

/// Creates a project in a new folder and returns its board and schematic. The
/// folder appears only after the schematic was compared with the circuit.
pub async fn create(
    kelvin: Kelvin,
    plan: Arc<Plan>,
    folder: PathBuf,
    executor: BackgroundExecutor,
) -> Result<Vec<PathBuf>> {
    ensure!(!folder.exists(), "{} already exists.", folder.display());
    let name = folder.file_name().context("the schematic has no name")?;
    let draft = tempfile::tempdir()?;
    let draft_folder = draft.path().canonicalize()?.join(name);
    let project = kelvin.create_project(&draft_folder, &executor).await?;
    let connection = kelvin.connect(&executor)?;
    kelvin.open(&connection, &project).await?;
    draw(&kelvin, &connection, &plan).await?;
    let netlist = kelvin
        .run(&connection, "schematic_kicad_netlist", json!({}))
        .await?;
    let netlist = netlist["text"].as_str().context("Kelvin sent no netlist")?;
    compare(&plan, &connected_pins(netlist))?;
    kelvin.save(&connection, SaveMode::Unfinished).await?;
    drop(connection);

    // Fails if something took the name in the meantime.
    std::fs::create_dir(&folder)
        .with_context(|| format!("could not create {}", folder.display()))?;
    let mut files = Vec::new();
    for kind in PROJECT_FILES {
        let from = project.with_extension(kind);
        let to = folder.join(from.file_name().context("the draft has no name")?);
        std::fs::copy(&from, &to).with_context(|| format!("could not write {}", to.display()))?;
        files.push(to);
    }
    // The last one is shown, and a design starts in its schematic.
    Ok(vec![files.remove(2), files.remove(1)])
}

async fn draw(kelvin: &Kelvin, connection: &Connection, plan: &Plan) -> Result<()> {
    let run = async |command: &str, arguments: Value| {
        kelvin
            .run(connection, command, arguments)
            .await
            .with_context(|| format!("Kelvin refused {command}"))
    };
    for symbol in &plan.symbols {
        let mirror = if symbol.orientation.is_mirrored {
            "y"
        } else {
            "none"
        };
        let mut arguments = json!({
            "lib_id": symbol.library_id,
            "reference": symbol.reference,
            "at": symbol.at,
            "angle": symbol.orientation.angle,
            "mirror": mirror,
        });
        if let Some(value) = &symbol.value {
            arguments["value"] = json!(value);
        }
        run("symbol_place", arguments).await?;
    }
    for symbol in &plan.power {
        let library_id = format!("power:{}", symbol.name);
        let arguments = json!({ "lib_id": library_id, "at": symbol.at, "angle": symbol.angle });
        run("symbol_place", arguments).await?;
    }
    for wire in &plan.wires {
        run("wire_add", json!({ "points": wire })).await?;
    }
    for label in &plan.labels {
        let arguments = json!({ "text": label.text, "at": label.at });
        run("label_add", arguments).await?;
    }
    Ok(())
}

/// Numbers the nets of a KiCad netlist, by the references and pins on them.
fn connected_pins(netlist: &str) -> HashMap<(String, String), usize> {
    let mut pins = HashMap::new();
    let nets = netlist.split_once("(nets").map_or("", |(_, nets)| nets);
    for (number, net) in nets.split("(net\n").enumerate() {
        for node in net.split("(node").skip(1) {
            let text = |name: &str| {
                let (_, rest) = node.split_once(&format!("({name} \""))?;
                Some(rest.split_once('"')?.0.to_owned())
            };
            if let (Some(reference), Some(pin)) = (text("ref"), text("pin")) {
                pins.insert((reference, pin), number);
            }
        }
    }
    pins
}

/// Makes sure that the same pins are connected as in the circuit.
fn compare(plan: &Plan, drawn: &HashMap<(String, String), usize>) -> Result<()> {
    let mut drawn_of = BTreeMap::new();
    let mut planned_of = BTreeMap::new();
    for symbol in &plan.symbols {
        for (pin, net) in &symbol.pins {
            let key = (symbol.reference.clone(), pin.to_string());
            let Some(actual) = drawn.get(&key) else {
                bail!("Pin {pin} of {} is missing.", symbol.reference);
            };
            let is_same = *drawn_of.entry(*net).or_insert(*actual) == *actual
                && *planned_of.entry(*actual).or_insert(*net) == *net;
            ensure!(
                is_same,
                "The schematic would connect pin {pin} of {} differently from the circuit, so \
                 it was not created.",
                symbol.reference
            );
        }
    }
    Ok(())
}

impl CircuitCanvas {
    pub(crate) fn preview_schematic(
        &mut self,
        _: &ApplyToSchematic,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preview.take().is_some() {
            cx.notify();
            return;
        }
        let Some(session) = self.session(cx) else {
            return;
        };
        let parts = session.update(cx, |session, cx| {
            session.query_as::<Vec<CircuitPart>>("netlist", json!({}), cx)
        });
        cx.spawn(async move |this, cx| {
            let parts = parts.await;
            let shown = this.update(cx, |this, cx| {
                match parts {
                    Ok(parts) => {
                        this.preview = Some(Preview {
                            plan: Arc::new(plan(&parts)),
                            is_creating: false,
                        });
                    }
                    Err(error) => this.show_error(&error, cx),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the circuit closed before its schematic was shown: {error}");
            }
        })
        .detach();
    }

    fn create_schematic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let circuit = self.design.read(cx).abs_path().clone();
        let folder = circuit.parent().unwrap_or(Path::new("/"));
        let name = circuit.file_stem().unwrap_or_default().to_string_lossy();
        let chosen = cx.prompt_for_new_path(folder, Some(&name));
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let workspace = workspace.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let created = async {
                let Some(chosen) = chosen.await?? else {
                    return Ok(None);
                };
                let creating = this.update(cx, |this, cx| {
                    this.create_schematic_in(chosen.with_extension(""), cx)
                })?;
                creating.await.map(Some)
            }
            .await;
            let opened = match created {
                Ok(Some(files)) => {
                    open_files(&workspace, WorkbenchKind::ElectricalCad, files, cx).await
                }
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = opened {
                let shown = this.update(cx, |this, cx| this.show_error(&error, cx));
                if let Err(closed) = shown {
                    log::debug!("the circuit closed before {error:#}: {closed}");
                }
            }
        })
        .detach();
    }

    /// Creates what the preview shows, and closes the preview.
    pub(crate) fn create_schematic_in(
        &mut self,
        folder: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<PathBuf>>> {
        let Some(preview) = &mut self.preview else {
            return Task::ready(Err(anyhow::anyhow!("There is no schematic to create.")));
        };
        preview.is_creating = true;
        cx.notify();
        let executor = cx.background_executor().clone();
        let created = cx.background_spawn(create(
            Kelvin::locate(),
            preview.plan.clone(),
            folder,
            executor,
        ));
        cx.spawn(async move |this, cx| {
            let created = created.await;
            this.update(cx, |this, cx| {
                match &created {
                    Ok(_) => this.preview = None,
                    Err(_) => {
                        if let Some(preview) = &mut this.preview {
                            preview.is_creating = false;
                        }
                    }
                }
                cx.notify();
            })?;
            created
        })
    }

    pub(crate) fn render_preview(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let preview = self.preview.as_ref()?;
        let plan = &preview.plan;
        let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
        let line = |name: SharedString, detail: SharedString| {
            h_flex()
                .w_full()
                .gap_2()
                .items_start()
                .child(div().w_1_3().flex_none().child(small(name)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(small(detail).color(Color::Muted)),
                )
        };
        let mut list = v_flex()
            .id("schematic-preview")
            .w_full()
            .max_h(px(360.))
            .overflow_y_scroll()
            .gap_0p5();
        list = list.child(Label::new(match plan.symbols.len() {
            0 => "No parts for the schematic".to_owned(),
            1 => "1 part".to_owned(),
            count => format!("{count} parts"),
        }));
        for symbol in &plan.symbols {
            let name = match &symbol.value {
                Some(value) => format!("{}  {value}", symbol.reference),
                None => symbol.reference.clone(),
            };
            list = list.child(line(name.into(), symbol.name.clone()));
        }
        if !plan.left_out.is_empty() {
            list = list.child(Label::new("Left out").mt_2());
        }
        for left_out in &plan.left_out {
            list = list.child(line(left_out.name.clone(), left_out.reason.clone()));
        }
        let label = if preview.is_creating {
            "Creating…"
        } else {
            "Create Schematic…"
        };
        Some(
            v_flex()
                .w(px(420.))
                .p_3()
                .gap_2()
                .occlude()
                .elevation_3(cx)
                .child(Headline::new("Apply to Schematic").size(HeadlineSize::Small))
                .child(
                    small("This creates a new KiCad project. No existing file changes.".into())
                        .color(Color::Muted),
                )
                .child(list)
                .child(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("cancel-schematic", "Cancel")
                                .disabled(preview.is_creating)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.preview = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("create-schematic", label)
                                .style(ButtonStyle::Filled)
                                .disabled(preview.is_creating || plan.symbols.is_empty())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.create_schematic(window, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use engineering_engine::circuitjs::CircuitJs;
    use gpui::TestAppContext;

    use super::*;

    const KICAD_SYMBOLS: &str =
        "/Applications/KiCad/KiCad.app/Contents/SharedSupport/symbols/Device.kicad_sym";
    /// An amplifier with a transistor: supplies, a signal, and a loose switch.
    const AMPLIFIER: &str = "\
$ 1 0.000005 10.20027730826997 50 5 50 5e-11
t 256 192 320 192 0 1 0 0 100 default
r 320 176 320 80 0 4700
R 320 80 320 48 0 0 40 5 0 0 0.5
r 320 208 320 304 0 470
g 320 304 320 336 0 0
c 176 192 256 192 0 0.00001 0 0
v 176 288 176 192 0 1 40 0.1 0 0 0.5
g 176 288 176 320 0 0
r 256 192 256 80 0 47000
w 256 80 320 80 0
s 320 176 400 176 0 1 false
O 400 176 464 176 0 0
";

    #[test]
    fn test_reads_the_pins_of_a_netlist() {
        let netlist = "(export\n\t(nets\n\t\t(net\n\t\t\t(code \"1\")\n\t\t\t(node\n\t\t\t\t\
            (ref \"R1\")\n\t\t\t\t(pin \"1\"))\n\t\t\t(node\n\t\t\t\t(ref \"C1\")\n\t\t\t\t\
            (pin \"2\")))\n\t\t(net\n\t\t\t(node\n\t\t\t\t(ref \"R1\")\n\t\t\t\t(pin \"2\")))))";
        let pins = connected_pins(netlist);
        let at = |reference: &str, pin: &str| pins[&(reference.to_owned(), pin.to_owned())];
        assert_eq!(pins.len(), 3);
        assert_eq!(at("R1", "1"), at("C1", "2"));
        assert_ne!(at("R1", "1"), at("R1", "2"));
    }

    async fn read_plan(circuit: &Path, copies: &Path, executor: &BackgroundExecutor) -> Plan {
        let program = std::env::var_os("ZEE_CIRCUITJS").unwrap();
        let engine = CircuitJs::new(program.into(), circuit.to_owned(), copies.to_owned());
        let connection = engine.connect(executor).unwrap();
        engine.open(&connection, circuit).await.unwrap();
        let parts = engine.run_raw(&connection, "netlist", json!({})).await;
        plan(&serde_json::from_str::<Vec<CircuitPart>>(&parts.unwrap()).unwrap())
    }

    fn has_engines() -> bool {
        let is_set = |name| std::env::var_os(name).is_some();
        let has_all =
            is_set("ZEE_CIRCUITJS") && is_set("ZEE_KELVIN") && Path::new(KICAD_SYMBOLS).is_file();
        if !has_all {
            eprintln!("skipped: needs ZEE_CIRCUITJS, ZEE_KELVIN, and KiCad's symbols");
        }
        has_all
    }

    #[gpui::test]
    async fn test_creates_a_schematic_with_the_same_connections(cx: &mut TestAppContext) {
        if !has_engines() {
            return;
        }
        cx.executor().allow_parking();
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let circuit = root.join("amplifier.circuit");
        std::fs::write(&circuit, AMPLIFIER).unwrap();
        let plan = Arc::new(read_plan(&circuit, &root.join("copies"), &cx.executor()).await);
        let references: Vec<_> = plan
            .symbols
            .iter()
            .map(|symbol| &symbol.reference)
            .collect();
        assert_eq!(references, ["Q1", "R1", "R2", "C1", "R3", "SW1"]);
        assert_eq!(plan.left_out.len(), 3);

        let target = root.join("amplifier");
        let create = |plan| create(Kelvin::locate(), plan, target.clone(), cx.executor());
        let files = create(plan.clone()).await.unwrap();
        assert_eq!(files[1], target.join("amplifier.kicad_sch"));
        let text = std::fs::read_to_string(&files[1]).unwrap();
        for expected in [
            "Device:Q_NPN",
            "\"4.7k\"",
            "\"10u\"",
            "power:GND",
            "power:+5V",
            "\"V1+\"",
        ] {
            assert!(text.contains(expected), "no {expected}");
        }
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 3);

        // What is there already stays as it is.
        std::fs::write(&files[1], "work").unwrap();
        assert!(create(plan).await.is_err());
        assert_eq!(std::fs::read_to_string(&files[1]).unwrap(), "work");
    }
}
