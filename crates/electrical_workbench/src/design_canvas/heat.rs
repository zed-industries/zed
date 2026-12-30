use engineering_heat::Flow;
use engineering_workbench::{FieldEditor, SearchChoice, editable_value};
use gpui::{linear_color_stop, linear_gradient};

use super::*;
use crate::{
    board_heat::{
        BoardModel, Component, Components, HEAT_COLORS, HeatMap, HeatPicture, HeatSetup, PartHeat,
        Stackup, WarmPart,
    },
    drawing::Scene,
};

actions!(
    electrical_workbench,
    [
        /// Shows how warm the board gets, or its usual colors again.
        ToggleHeat,
    ]
);

const LEGEND_STEP: Pixels = px(36.);

/// The values of the panel. Those of the parts follow, two for each.
const AIR: usize = 0;
const SPEED: usize = 1;
const BOX: usize = 2;
const FILM: usize = 5;
const LIMIT: usize = 6;
const PARTS: usize = 7;

const MILLIMETRES: &[(&str, f64)] = &[("mm", 1.), ("cm", 10.)];
const CELSIUS: &[(&str, f64)] = &[("°c", 1.), ("c", 1.), ("°", 1.)];
const SPEEDS: &[(&str, f64)] = &[("m/s", 1.)];
const FILMS: &[(&str, f64)] = &[("w/m²k", 1.), ("w/(m²·k)", 1.)];
const WATTS: &[(&str, f64)] = &[("w", 1.), ("mw", 1e-3)];
const RESISTANCES: &[(&str, f64)] = &[("k/w", 1.), ("°c/w", 1.)];

/// What the heat view of a board shows.
pub(super) struct HeatView {
    setup: HeatSetup,
    components: Vec<Component>,
    model: Option<Arc<BoardModel>>,
    map: Option<Arc<HeatMap>>,
    picture: Option<Arc<HeatPicture>>,
    error: Option<SharedString>,
    /// Which copper layer is shown.
    layer: usize,
    /// Where a person clicked to read the temperature.
    probe: Option<[f32; 2]>,
    editing: Option<FieldEditor>,
    is_working: bool,
    _load: Task<()>,
    _solve: Task<()>,
}

impl HeatView {
    fn new(setup: HeatSetup) -> Self {
        Self {
            setup,
            components: Vec::new(),
            model: None,
            map: None,
            picture: None,
            error: None,
            layer: 0,
            probe: None,
            editing: None,
            is_working: false,
            _load: Task::ready(()),
            _solve: Task::ready(()),
        }
    }

    pub(super) fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub(super) fn picture(&self) -> Option<Arc<HeatPicture>> {
        self.picture.clone()
    }

    /// What a click selects while the temperatures are shown.
    pub(super) fn part_ids(&self) -> BTreeSet<SharedString> {
        let parts = self.components.iter();
        parts.map(|component| component.id.clone()).collect()
    }

    pub(super) fn hint(&self) -> Option<&'static str> {
        if self.is_working {
            Some("Calculating the temperatures…")
        } else if self.map.is_none() && self.error.is_none() {
            Some("Add a part and its heat to see how warm the board gets.")
        } else {
            None
        }
    }

    fn part(&self, index: usize) -> Option<(&String, &PartHeat)> {
        self.setup.parts.iter().nth(index)
    }

    fn update_picture(&mut self) {
        let picture = self.map.as_ref().and_then(|map| map.picture(self.layer));
        self.picture = picture.map(Arc::new);
    }
}

/// Reads a number, with or without one of the units.
fn quantity(label: &str, text: &str, units: &[(&str, f64)]) -> Result<f64> {
    let text = text.trim().to_lowercase().replace(',', ".");
    let is_number = |letter: char| letter.is_ascii_digit() || "+-.".contains(letter);
    let end = text.find(|letter| !is_number(letter)).unwrap_or(text.len());
    let (number, unit) = text.split_at(end);
    let unit = unit.trim();
    let mut units = units.iter();
    let factor = if unit.is_empty() {
        Some(1.)
    } else {
        units
            .find(|(name, _)| *name == unit)
            .map(|(_, factor)| *factor)
    };
    let number: Option<f64> = number.parse().ok();
    match (number, factor) {
        (Some(number), Some(factor)) => Ok(number * factor),
        _ => anyhow::bail!("{label} has to be a number."),
    }
}

/// A number with as many decimals as say something.
fn number(value: f64) -> String {
    let rounded = (value * 1e4).round() / 1e4;
    format!("{rounded}")
}

fn degrees(value: f64) -> String {
    format!("{value:.1} °C")
}

fn field_text(setup: &HeatSetup, field: usize) -> String {
    let around = &setup.around;
    match field {
        AIR => format!("{} °C", number(around.temperature)),
        SPEED => format!("{} m/s", number(around.speed)),
        FILM => format!("{} W/m²K", number(around.film)),
        LIMIT => format!("{} °C", number(setup.limit)),
        PARTS.. => {
            let part = setup.parts.values().nth((field - PARTS) / 2);
            let Some(part) = part else {
                return String::new();
            };
            if (field - PARTS).is_multiple_of(2) {
                return format!("{} W", number(part.heat));
            }
            let resistance = part.junction_to_board;
            resistance.map_or_else(String::new, |it| format!("{} K/W", number(it)))
        }
        _ => {
            let side = around.enclosure.get(field - BOX);
            side.map_or_else(String::new, |side| format!("{} mm", number(*side)))
        }
    }
}

/// Takes over what a person typed.
fn set_field(setup: &mut HeatSetup, field: usize, text: &str) -> Result<()> {
    let positive = |label: &str, units| -> Result<f64> {
        let value = quantity(label, text, units)?;
        anyhow::ensure!(value > 0., "{label} has to be more than 0.");
        Ok(value)
    };
    let temperature = |label: &str| -> Result<f64> {
        let value = quantity(label, text, CELSIUS)?;
        let is_likely = (-100. ..=500.).contains(&value);
        anyhow::ensure!(is_likely, "{label} has to be from -100 to 500 °C.");
        Ok(value)
    };
    let around = &mut setup.around;
    match field {
        AIR => around.temperature = temperature("The air temperature")?,
        SPEED => around.speed = positive("The air speed", SPEEDS)?,
        FILM => around.film = positive("The cooling rate", FILMS)?,
        LIMIT => setup.limit = temperature("The limit")?,
        PARTS.. => {
            let part = setup.parts.values_mut().nth((field - PARTS) / 2);
            let Some(part) = part else {
                return Ok(());
            };
            if (field - PARTS).is_multiple_of(2) {
                let heat = quantity("The heat", text, WATTS)?;
                anyhow::ensure!(heat >= 0., "The heat cannot be negative.");
                part.heat = heat;
            } else if text.trim().is_empty() {
                part.junction_to_board = None;
            } else {
                let resistance = positive("The resistance inside the part", RESISTANCES)?;
                part.junction_to_board = Some(resistance);
            }
        }
        _ => {
            let size = positive("The size of the box", MILLIMETRES)?;
            if let Some(side) = around.enclosure.get_mut(field - BOX) {
                *side = size;
            }
        }
    }
    Ok(())
}

fn part_choices(text: &str, components: &[Component], setup: &HeatSetup) -> Vec<SearchChoice> {
    let text = text.trim().to_lowercase();
    let free = components.iter().filter(|component| {
        let is_named = !component.reference.is_empty();
        is_named && !setup.parts.contains_key(&component.reference)
    });
    let matching = free.filter(|component| {
        let words = [&component.reference, &component.value];
        words.iter().any(|word| word.to_lowercase().contains(&text))
    });
    let mut choices: Vec<_> = matching
        .map(|component| SearchChoice {
            id: component.reference.clone().into(),
            label: component.reference.clone().into(),
            detail: component.value.clone().into(),
        })
        .collect();
    choices.sort_by_cached_key(|choice| {
        let digits = choice.label.find(|letter: char| letter.is_ascii_digit());
        let (letters, number) = choice.label.split_at(digits.unwrap_or(choice.label.len()));
        (
            letters.to_owned(),
            number.parse::<u32>().unwrap_or_default(),
        )
    });
    choices
}

impl DesignCanvas {
    pub(super) fn heat_tool(&self) -> Tool {
        let is_shown = self.heat.is_some();
        Tool::Button(ToolButton::new("heat", IconName::Flame, "Heat", ToggleHeat).active(is_shown))
    }

    pub(super) fn toggle_heat(&mut self, _: &ToggleHeat, _: &mut Window, cx: &mut Context<Self>) {
        if !self.is_board(cx) || self.drawing.is_none() {
            return;
        }
        if self.heat.take().is_none() {
            match HeatSetup::read(self.design.read(cx).abs_path()) {
                Ok(setup) => {
                    self.heat = Some(HeatView::new(setup));
                    self.load_heat(cx);
                }
                Err(error) => self
                    .design
                    .update(cx, |design, cx| design.show_error(&error, cx)),
            }
        }
        cx.notify();
    }

    /// Reads the copper and the parts of the board as they are now.
    pub(super) fn load_heat(&mut self, cx: &mut Context<Self>) {
        let (Some(session), Some(heat)) = (self.session(cx), &mut self.heat) else {
            return;
        };
        let (scene, stackup, components) = session.update(cx, |session, cx| {
            (
                session.query_as::<Scene>("scene", json!({ "view": "board" }), cx),
                session.query_as::<Stackup>("board_stackup_report", json!({}), cx),
                session.query_as::<Components>("components", json!({}), cx),
            )
        });
        heat.is_working = true;
        let model = cx.background_spawn(async move {
            let (scene, stackup, components) =
                futures::future::try_join3(scene, stackup, components).await?;
            anyhow::Ok((BoardModel::new(&scene, &stackup)?, components.footprints))
        });
        heat._load = cx.spawn(async move |this, cx| {
            let model = model.await;
            let shown = this.update(cx, |this, cx| {
                let Some(heat) = &mut this.heat else {
                    return;
                };
                match model {
                    Ok((model, components)) => {
                        heat.model = Some(Arc::new(model));
                        heat.components = components;
                        this.solve_heat(cx);
                    }
                    Err(error) => heat.fail(&error),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the board closed before its copper was read: {error}");
            }
        });
        cx.notify();
    }

    fn solve_heat(&mut self, cx: &mut Context<Self>) {
        let Some(heat) = &mut self.heat else {
            return;
        };
        let Some(model) = heat.model.clone() else {
            return;
        };
        heat.is_working = true;
        let (setup, components) = (heat.setup.clone(), heat.components.clone());
        let last = heat.map.clone();
        let map = cx.background_spawn(async move {
            HeatMap::new(model, &setup, &components, last.as_deref())
        });
        heat._solve = cx.spawn(async move |this, cx| {
            let map = map.await;
            let shown = this.update(cx, |this, cx| {
                let Some(heat) = &mut this.heat else {
                    return;
                };
                match map {
                    Ok(map) => {
                        heat.is_working = false;
                        heat.error = None;
                        heat.map = map.map(Arc::new);
                        let count = heat.map.as_ref().map_or(1, |map| map.layers().len());
                        heat.layer = heat.layer.min(count.saturating_sub(1));
                        heat.update_picture();
                    }
                    Err(error) => heat.fail(&error),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the board closed before its temperatures were known: {error}");
            }
        });
        cx.notify();
    }

    /// Changes what a person says about the heat, and keeps it with the board.
    fn change_heat(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut HeatSetup)) {
        let Some(heat) = &mut self.heat else {
            return;
        };
        let mut setup = heat.setup.clone();
        change(&mut setup);
        if setup == heat.setup {
            return;
        }
        heat.setup = setup;
        let written = heat.setup.write(self.design.read(cx).abs_path());
        if let Err(error) = written {
            self.design
                .update(cx, |design, cx| design.show_error(&error, cx));
        }
        self.solve_heat(cx);
    }

    pub(super) fn add_heated_part(
        &mut self,
        reference: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.change_heat(cx, |setup| {
            setup.parts.entry(reference.clone()).or_default();
        });
        let parts = self.heat.as_ref().map(|heat| heat.setup.parts.keys());
        let index = parts.and_then(|mut parts| parts.position(|part| *part == reference));
        if let Some(index) = index {
            self.edit_heat(PARTS + index * 2, window, cx);
        }
    }

    fn search_heated_part(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(heat) = &self.heat else {
            return;
        };
        let (components, setup) = (heat.components.clone(), heat.setup.clone());
        let handle = window.window_handle();
        self.open_search(
            "Search parts of this board…",
            move |_, text, _| Task::ready(Ok(part_choices(&text, &components, &setup))),
            move |_, choice, cx| {
                let this = cx.weak_entity();
                // The search still has the focus, and gives it back when it closes.
                cx.defer(move |cx| {
                    let added = handle.update(cx, |_, window, _| {
                        window.on_next_frame(move |window, cx| {
                            let added = this.update(cx, |this, cx| {
                                this.add_heated_part(choice.id.to_string(), window, cx)
                            });
                            if let Err(error) = added {
                                log::debug!("the board closed before the choice: {error}");
                            }
                        });
                        window.refresh();
                    });
                    if let Err(error) = added {
                        log::debug!("the window closed before the choice: {error}");
                    }
                });
            },
            window,
            cx,
        );
    }

    fn edit_heat(&mut self, field: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_heat(cx);
        let Some(heat) = &mut self.heat else {
            return;
        };
        let text = field_text(&heat.setup, field);
        let editing = FieldEditor::open(field, text, window, cx, Self::commit_heat);
        heat.editing = Some(editing);
        cx.notify();
    }

    fn commit_heat(&mut self, cx: &mut Context<Self>) {
        let Some(heat) = &mut self.heat else {
            return;
        };
        let Some(editing) = heat.editing.take() else {
            return;
        };
        cx.notify();
        let text = editing.text(cx);
        if text == field_text(&heat.setup, editing.index) {
            return;
        }
        let mut setup = heat.setup.clone();
        match set_field(&mut setup, editing.index, &text) {
            Ok(()) => self.change_heat(cx, |current| *current = setup),
            Err(error) => self
                .design
                .update(cx, |design, cx| design.show_error(&error, cx)),
        }
    }

    fn cancel_heat(&mut self, cx: &mut Context<Self>) {
        if let Some(heat) = &mut self.heat {
            heat.editing = None;
            cx.notify();
        }
    }

    pub(super) fn probe_heat(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let (Some(heat), Some(viewport)) = (&mut self.heat, self.viewport) else {
            return;
        };
        let bounds = self.canvas_bounds;
        heat.probe = Some(viewport.position_at(position - bounds.origin, bounds.size));
        cx.notify();
    }

    fn render_heat_field(&self, field: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(heat) = &self.heat else {
            return div().into_any_element();
        };
        let editing = heat.editing.as_ref().filter(|it| it.index == field);
        if let Some(editing) = editing {
            return editing.render(cx, Self::commit_heat, Self::cancel_heat);
        }
        let text = field_text(&heat.setup, field);
        let is_missing = text.is_empty();
        let label = Label::new(if is_missing { "Add…".into() } else { text })
            .size(LabelSize::Small)
            .when(is_missing, |label| label.color(Color::Muted));
        let id = SharedString::from(format!("heat-value-{field}"));
        let selector = id.to_string();
        div()
            .debug_selector(move || selector)
            .child(editable_value(id, label, cx).on_click(
                cx.listener(move |this, _, window, cx| this.edit_heat(field, window, cx)),
            ))
            .into_any_element()
    }

    /// The panel of the heat view, in place of what is for the layout.
    pub(super) fn render_heat(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let heat = self.heat.as_ref()?;
        let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
        let title = |text: &'static str| div().pt_3().child(Label::new(text));
        let around = &heat.setup.around;
        let row = |label: &'static str, value: AnyElement| {
            let label = Label::new(label).size(LabelSize::Small);
            h_flex()
                .w_full()
                .gap_2()
                .child(div().w_1_2().child(label))
                .child(div().w_1_2().min_w_0().child(value))
        };
        let line = |label: &'static str, field, cx: &mut Context<Self>| {
            row(label, self.render_heat_field(field, cx))
        };
        let toggle = |id: SharedString, label: SharedString, is_on: bool| {
            Button::new(id, label)
                .label_size(LabelSize::Small)
                .toggle_state(is_on)
        };

        let flows = Flow::ALL.map(|flow| {
            let name = flow.name();
            toggle(
                format!("heat-{name}").into(),
                name.into(),
                around.flow == flow,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.change_heat(cx, |setup| setup.around.flow = flow)
            }))
        });
        let sides = [("Lying", false), ("Standing", true)].map(|(name, is_upright)| {
            let is_on = heat.setup.is_upright == is_upright;
            toggle(format!("heat-{name}").into(), name.into(), is_on).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.change_heat(cx, |setup| setup.is_upright = is_upright);
                },
            ))
        });
        let mut panel = v_flex()
            .debug_selector(|| "board-heat".into())
            .w_full()
            .gap_1()
            .pb_3()
            .child(Label::new("Heat"))
            .child(h_flex().w_full().flex_wrap().gap_1().children(flows))
            .child(line("Air", AIR, cx));
        match around.flow {
            Flow::Still => {}
            Flow::Moving => panel = panel.child(line("Air Speed", SPEED, cx)),
            Flow::ClosedBox => {
                for (side, label) in ["Box Length", "Box Width", "Box Height"].iter().enumerate() {
                    panel = panel.child(line(label, BOX + side, cx));
                }
            }
            Flow::Typed => panel = panel.child(line("Cooling Rate", FILM, cx)),
        }
        panel = panel.child(line("Warn Above", LIMIT, cx)).child(row(
            "Board",
            h_flex().gap_1().children(sides).into_any_element(),
        ));

        if let Some(error) = &heat.error {
            panel = panel.child(small(error.clone()).color(Color::Error));
        }
        if let Some(map) = &heat.map {
            let layers = map.layers().iter().enumerate().map(|(index, name)| {
                toggle(
                    format!("heat-{name}").into(),
                    name.clone(),
                    index == heat.layer,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(heat) = &mut this.heat {
                        heat.layer = index;
                        heat.update_picture();
                        cx.notify();
                    }
                }))
            });
            let [low, high] = map.range;
            let result = |label: &'static str, text: String| {
                row(label, small(text.into()).into_any_element())
            };
            panel = panel
                .child(title("Temperatures"))
                .child(h_flex().w_full().flex_wrap().gap_1().children(layers))
                .child(result("All Heat", format!("{} W", number(map.heat))))
                .child(result("Board", format!("{low:.0} to {high:.0} °C")))
                .child(result("Board at Worst", format!("{:.0} °C", map.worst)));
            if around.flow == Flow::ClosedBox {
                panel = panel.child(result("Air in Box", format!("{:.0} °C", map.air)));
            }
            let too_warm = map.parts.iter();
            let too_warm: Vec<&str> = too_warm
                .filter(|part| part.warmest()[1] > heat.setup.limit)
                .map(|part| part.reference.as_str())
                .collect();
            if !too_warm.is_empty() {
                let limit = degrees(heat.setup.limit);
                let text = format!("Could get warmer than {limit}: {}", too_warm.join(", "));
                panel = panel.child(small(text.into()).color(Color::Warning));
            }
            let about = "An estimate. “At Worst” is with the least cooling that is likely.";
            panel = panel.child(small(about.into()).color(Color::Muted));
        }

        let add = IconButton::new("add-heated-part", IconName::Plus)
            .icon_size(IconSize::Small)
            .disabled(heat.components.is_empty())
            .tooltip(ui::Tooltip::text("Add a Part That Gets Warm"))
            .on_click(cx.listener(|this, _, window, cx| this.search_heated_part(window, cx)));
        panel = panel.child(
            h_flex()
                .justify_between()
                .child(title("Warm Parts"))
                .child(add),
        );
        let selected = heat.components.iter().find(|component| {
            self.selection.as_slice() == [component.id.clone()]
                && !component.reference.is_empty()
                && !heat.setup.parts.contains_key(&component.reference)
        });
        if let Some(component) = selected {
            let reference = component.reference.clone();
            panel = panel.child(
                Button::new("add-selected-part", format!("Add {reference}"))
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.add_heated_part(reference.clone(), window, cx)
                    })),
            );
        }
        for index in 0..heat.setup.parts.len() {
            let Some((reference, part)) = heat.part(index) else {
                continue;
            };
            let warm = heat.map.as_ref().and_then(|map| {
                let mut parts = map.parts.iter();
                parts.find(|part| part.reference == *reference)
            });
            let is_known = heat.components.is_empty()
                || heat.components.iter().any(|it| it.reference == *reference);
            let removed = reference.clone();
            let remove = IconButton::new(("remove-heated-part", index), IconName::Trash)
                .icon_size(IconSize::Small)
                .tooltip(ui::Tooltip::text("Remove Part"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change_heat(cx, |setup| {
                        setup.parts.remove(&removed);
                    });
                }));
            let state = match warm {
                Some(warm) => small(degrees(warm.warmest()[0]).into())
                    .color(warmth_color(warm, heat.setup.limit)),
                None if !is_known => small("Not on the board".into()).color(Color::Warning),
                None if part.heat == 0. => small("No heat yet".into()).color(Color::Muted),
                None => small("…".into()).color(Color::Muted),
            };
            let field = PARTS + index * 2;
            panel = panel
                .child(
                    h_flex()
                        .pt_1()
                        .justify_between()
                        .child(small(reference.clone().into()))
                        .child(h_flex().gap_1().child(state).child(remove)),
                )
                .child(line("Heat", field, cx))
                .child(line("Junction to Board", field + 1, cx));
        }
        Some(panel.into_any_element())
    }

    /// The scale of the colors, and the temperatures at the parts.
    pub(super) fn render_heat_labels(&self, cx: &App) -> Vec<AnyElement> {
        let (Some(heat), Some(viewport)) = (&self.heat, self.viewport) else {
            return Vec::new();
        };
        let Some(map) = &heat.map else {
            return Vec::new();
        };
        let size = self.canvas_bounds.size;
        let [left, top] = viewport.origin(size);
        let label = |[x, y]: [f32; 2], text: String, color: Color| {
            let [x, y] = [x - left, y - top].map(|side| px(side * viewport.scale()));
            let is_inside = x >= px(0.) && y >= px(0.) && x < size.width && y < size.height;
            is_inside.then(|| {
                div()
                    .absolute()
                    .left(x)
                    .top(y)
                    .px_1()
                    .elevation_1(cx)
                    .child(Label::new(text).size(LabelSize::XSmall).color(color))
                    .into_any_element()
            })
        };
        let parts = map.parts.iter().filter_map(|part| {
            let text = format!("{} {}", part.reference, degrees(part.warmest()[0]));
            label(part.place, text, warmth_color(part, heat.setup.limit))
        });
        let probe = heat.probe.and_then(|place| {
            let text = degrees(map.at(heat.layer, place)?);
            label(place, text, Color::Default)
        });
        let mut labels: Vec<_> = parts.chain(probe).collect();

        let [low, high] = map.range;
        let steps = HEAT_COLORS.len() - 1;
        let numbers = (0..=steps).rev().map(|step| {
            let warmth = low + (high - low) * step as f64 / steps as f64;
            Label::new(degrees(warmth)).size(LabelSize::XSmall)
        });
        let color = |[r, g, b, a]: [f32; 4]| Rgba { r, g, b, a };
        let bands = HEAT_COLORS.windows(2).rev().filter_map(|pair| {
            let &[cool, warm] = pair else {
                return None;
            };
            let gradient = linear_gradient(
                180.,
                linear_color_stop(color(warm), 0.),
                linear_color_stop(color(cool), 1.),
            );
            Some(div().w_3().h(LEGEND_STEP).bg(gradient))
        });
        let height = LEGEND_STEP * steps as f32;
        labels.push(
            h_flex()
                .debug_selector(|| "heat-legend".into())
                .absolute()
                .top_2()
                .right_2()
                .p_2()
                .gap_1()
                .elevation_2(cx)
                .child(v_flex().py_2().children(bands))
                .child(
                    v_flex()
                        .h(height + px(16.))
                        .justify_between()
                        .children(numbers),
                )
                .into_any_element(),
        );
        labels
    }
}

fn warmth_color(part: &WarmPart, limit: f64) -> Color {
    let [expected, worst] = part.warmest();
    if expected > limit {
        Color::Error
    } else if worst > limit {
        Color::Warning
    } else {
        Color::Default
    }
}

impl HeatView {
    fn fail(&mut self, error: &anyhow::Error) {
        self.is_working = false;
        self.error = Some(format!("{error:#}").into());
        self.map = None;
        self.picture = None;
    }

    #[cfg(test)]
    pub(super) fn warm_parts(&self) -> Option<&[WarmPart]> {
        let map = self.map.as_ref().filter(|_| !self.is_working)?;
        Some(&map.parts)
    }

    #[cfg(test)]
    pub(super) fn model_address(&self) -> Option<*const BoardModel> {
        self.model.as_ref().map(Arc::as_ptr)
    }

    #[cfg(test)]
    pub(super) fn probed(&self) -> Option<f64> {
        self.map.as_ref()?.at(self.layer, self.probe?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_typed_values_can_have_units() {
        let mut setup = HeatSetup::default();
        setup.parts.insert("U1".into(), PartHeat::default());
        set_field(&mut setup, PARTS, "250 mW").unwrap();
        assert_eq!(field_text(&setup, PARTS), "0.25 W");
        set_field(&mut setup, PARTS + 1, "12,5").unwrap();
        assert_eq!(field_text(&setup, PARTS + 1), "12.5 K/W");
        set_field(&mut setup, PARTS + 1, " ").unwrap();
        assert_eq!(field_text(&setup, PARTS + 1), "");
        set_field(&mut setup, BOX + 2, "8 cm").unwrap();
        assert_eq!(field_text(&setup, BOX + 2), "80 mm");
        set_field(&mut setup, AIR, "-10 °C").unwrap();
        assert_eq!(setup.around.temperature, -10.);
        for field in [AIR, SPEED, BOX, FILM, LIMIT, PARTS] {
            let text = field_text(&setup, field);
            set_field(&mut setup, field, &text).unwrap();
            assert_eq!(field_text(&setup, field), text);
        }
        assert!(set_field(&mut setup, PARTS, "-1").is_err());
        assert!(set_field(&mut setup, PARTS, "2 V").is_err());
        assert!(set_field(&mut setup, SPEED, "0").is_err());
        assert!(set_field(&mut setup, AIR, "warm").is_err());
    }

    #[test]
    fn test_parts_are_offered_once_and_in_order() {
        let part = |reference: &str, value: &str| -> Component {
            let part =
                json!({ "id": reference, "reference": reference, "value": value, "x": 0, "y": 0 });
            serde_json::from_value(part).unwrap()
        };
        let parts = [
            part("R10", "1k"),
            part("R2", "10k"),
            part("U1", "LM7805"),
            part("", "Logo"),
        ];
        let mut setup = HeatSetup::default();
        let found = |text: &str, setup: &HeatSetup| -> Vec<SharedString> {
            let choices = part_choices(text, &parts, setup);
            choices.into_iter().map(|choice| choice.id).collect()
        };
        assert_eq!(found("", &setup), ["R2", "R10", "U1"]);
        assert_eq!(found("lm78", &setup), ["U1"]);
        setup.parts.insert("U1".into(), PartHeat::default());
        assert!(found("u1", &setup).is_empty());
    }
}
