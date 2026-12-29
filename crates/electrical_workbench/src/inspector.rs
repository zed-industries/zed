use anyhow::{Context as _, Result, bail};
use engineering_workbench::{FieldEditor, editable_value};
use gpui::{EventEmitter, FocusHandle, SharedString};
use serde::Deserialize;
use serde_json::{Value, json};
use ui::{Checkbox, ContextMenu, PopoverMenu, prelude::*};

use crate::design_canvas::ChooseFootprint;

const NIL_ID: &str = "00000000-0000-0000-0000-000000000000";
const NANOMETRES: f64 = 1_000_000.;
/// KiCad stores the lengths of a schematic in steps of this many nanometres.
const SHEET_STEP: f64 = 100.;

/// The reply to Kelvin's `item_properties` command.
#[derive(Clone, Debug, Deserialize)]
pub struct ItemProperties {
    kind: String,
    properties: Vec<Property>,
}

/// The reply to Kelvin's `item` command.
#[derive(Debug, Deserialize)]
pub struct ItemText {
    text: String,
}

const FOOTPRINT: &str = "footprint";

#[derive(Clone, Debug, Deserialize)]
struct Property {
    name: SharedString,
    #[serde(default)]
    group: SharedString,
    #[serde(default, rename = "type")]
    value_type: String,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    value: Value,
    #[serde(default)]
    writable: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct Choice {
    name: SharedString,
    value: Value,
}

impl Property {
    fn display_value(&self) -> String {
        let value = match &self.value {
            // An enum comes with the name of its value.
            Value::Object(choice) => choice.get("name").unwrap_or(&Value::Null),
            value => value,
        };
        match (value, self.unit.as_deref()) {
            (Value::Null, _) => "–".into(),
            (Value::Bool(true), _) => "Yes".into(),
            (Value::Bool(false), _) => "No".into(),
            (Value::String(text), _) => text.clone(),
            (Value::Number(number), Some("nm")) => match number.as_f64() {
                Some(nanometres) => length_text(nanometres),
                None => format!("{number} nm"),
            },
            (Value::Number(number), Some("deg")) => match number.as_f64() {
                Some(degrees) => format!("{degrees}°"),
                None => format!("{number}°"),
            },
            (value, _) => value.to_string(),
        }
    }

    fn is_shown(&self) -> bool {
        self.value.as_str() != Some(NIL_ID)
    }

    /// The text that a person edits, which [`Self::parse`] reads back.
    fn editable_text(&self) -> String {
        match &self.value {
            Value::Null => String::new(),
            Value::String(text) => text.clone(),
            _ => self.display_value().trim_end_matches('°').to_owned(),
        }
    }

    fn parse(&self, text: &str, is_on_sheet: bool) -> Result<Value> {
        if self.value_type == "string" {
            return Ok(json!(text));
        }
        let text = text.trim();
        if text.is_empty() {
            if self.value_type.ends_with("or null") {
                return Ok(Value::Null);
            }
            bail!("{} needs a value.", self.name);
        }
        if self.unit.as_deref() == Some("nm") {
            let length = parse_length(&self.name, text)?;
            let step = if is_on_sheet && self.value_type.starts_with("integer") {
                SHEET_STEP
            } else {
                1.
            };
            return Ok(json!(((length as f64 / step).round() * step) as i64));
        }
        let (number, unit) = number_and_unit(text)?;
        match unit {
            "" => {}
            "°" | "deg" if self.unit.as_deref() == Some("deg") => {}
            _ => bail!("“{unit}” is not a unit of {}.", self.name),
        }
        if self.value_type.starts_with("integer") {
            return Ok(json!(number.round() as i64));
        }
        Ok(json!(number))
    }
}

fn number_and_unit(text: &str) -> Result<(f64, &str)> {
    let digits = text.trim_end_matches(|letter: char| {
        letter.is_alphabetic() || letter.is_whitespace() || matches!(letter, '°' | '"')
    });
    let number: f64 = digits
        .replace(',', ".")
        .parse()
        .ok()
        .filter(|number: &f64| number.is_finite())
        .with_context(|| format!("“{text}” is not a number."))?;
    let unit = text.get(digits.len()..).unwrap_or_default().trim();
    Ok((number, unit))
}

/// Reads a typed length, in nanometres. Without a unit it is in millimetres.
pub(crate) fn parse_length(name: &str, text: &str) -> Result<i64> {
    let (number, unit) = number_and_unit(text.trim())?;
    let nanometres = match unit {
        "" | "mm" => number * NANOMETRES,
        "um" | "µm" | "μm" => number * 1_000.,
        "mil" | "mils" => number * 25_400.,
        "in" | "\"" => number * 25_400_000.,
        _ => bail!("“{unit}” is not a unit of {name}."),
    };
    Ok(nanometres.round() as i64)
}

/// A length in nanometres as a person reads it.
pub(crate) fn length_text(nanometres: f64) -> String {
    // `f64` prints the fewest digits that name the same number.
    format!("{} mm", nanometres / NANOMETRES)
}

impl ItemProperties {
    /// Kelvin lists no footprint among the properties of a symbol, because
    /// KiCad edits it in a dialog.
    pub fn add_footprint(&mut self, item: &ItemText) {
        if self.part_reference().is_none() {
            return;
        }
        let field = item.text.split_once("(property \"Footprint\" \"");
        let Some((footprint, _)) = field.and_then(|(_, rest)| rest.split_once('"')) else {
            return;
        };
        let after = self
            .properties
            .iter()
            .position(|property| property.name == "Value")
            .map_or(self.properties.len(), |index| index + 1);
        self.properties.insert(
            after,
            Property {
                name: "Footprint".into(),
                group: "Fields".into(),
                value_type: FOOTPRINT.into(),
                unit: None,
                choices: Vec::new(),
                value: json!(footprint),
                writable: true,
            },
        );
    }

    /// The reference of a symbol that stands for a real part.
    fn part_reference(&self) -> Option<SharedString> {
        let reference = self
            .properties
            .iter()
            .find(|property| property.name == "Reference")?;
        let reference = reference.value.as_str()?;
        // Power symbols have references that start with a hash.
        (self.kind == "symbol" && !reference.starts_with('#')).then(|| SharedString::new(reference))
    }

    /// The kind of the item with what tells it from others, such as `Pad 1 · VCC`.
    pub fn title(&self) -> String {
        let text = |name: &str| {
            let property = self
                .properties
                .iter()
                .find(|property| property.name == name)?;
            property.value.as_str().filter(|text| !text.is_empty())
        };
        let kind = match self.kind.as_str() {
            "segment" => "Track".to_owned(),
            kind => {
                let kind = kind
                    .trim_start_matches("gr_")
                    .trim_start_matches("fp_")
                    .replace('_', " ");
                let mut letters = kind.chars();
                let first = letters.next().into_iter().flat_map(char::to_uppercase);
                first.chain(letters).collect()
            }
        };
        let label = ["Pad Number", "Reference", "Text"]
            .into_iter()
            .find_map(text);
        let name = match label {
            Some(label) => format!("{kind} {label}"),
            None => kind,
        };
        match text("NetName") {
            Some(net) => format!("{name} · {net}"),
            None => name,
        }
    }
}

/// Shows the properties of the selected item, and edits those that the engine
/// lets a person set.
pub struct Inspector {
    item: ItemProperties,
    is_on_sheet: bool,
    editing: Option<FieldEditor>,
    /// The canvas, which handles the actions of the panel.
    focus_handle: FocusHandle,
}

pub enum InspectorEvent {
    Set {
        property: SharedString,
        value: Value,
    },
    Refused(SharedString),
    FinishedEditing,
}

impl EventEmitter<InspectorEvent> for Inspector {}

impl Inspector {
    pub fn new(item: ItemProperties, is_on_sheet: bool, focus_handle: FocusHandle) -> Self {
        Self {
            item,
            is_on_sheet,
            editing: None,
            focus_handle,
        }
    }

    pub fn title(&self) -> String {
        self.item.title()
    }

    pub fn part_reference(&self) -> Option<SharedString> {
        self.item.part_reference()
    }

    #[cfg(test)]
    pub fn footprint(&self) -> Option<&str> {
        let mut properties = self.item.properties.iter();
        properties
            .find(|property| property.value_type == FOOTPRINT)?
            .value
            .as_str()
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    fn edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        let Some(property) = self.item.properties.get(index) else {
            return;
        };
        let text = property.editable_text();
        self.editing = Some(FieldEditor::open(index, text, window, cx, Self::commit));
        cx.notify();
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        cx.notify();
        cx.emit(InspectorEvent::FinishedEditing);
        let Some(property) = self.item.properties.get(editing.index) else {
            return;
        };
        let text = editing.text(cx);
        if text == property.editable_text() {
            return;
        }
        match property.parse(&text, self.is_on_sheet) {
            Ok(value) => cx.emit(InspectorEvent::Set {
                property: property.name.clone(),
                value,
            }),
            Err(error) => cx.emit(InspectorEvent::Refused(error.to_string().into())),
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            cx.emit(InspectorEvent::FinishedEditing);
            cx.notify();
        }
    }

    fn render_value(
        &self,
        index: usize,
        property: &Property,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(editing) = self
            .editing
            .as_ref()
            .filter(|editing| editing.index == index)
        {
            return editing.render(cx, Self::commit, Self::cancel);
        }
        let value = property.display_value();
        let label = Label::new(value.clone()).size(LabelSize::Small);
        let id = SharedString::from(format!("property-{index}"));
        if !property.writable {
            return label.color(Color::Muted).into_any_element();
        }
        let name = property.name.clone();
        match property.value_type.as_str() {
            "enum" => {
                let choices = property.choices.clone();
                let this = cx.weak_entity();
                PopoverMenu::new(id.clone())
                    .trigger(
                        Button::new((id, 0usize), value)
                            .label_size(LabelSize::Small)
                            .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                    )
                    .menu(move |window, cx| {
                        let (choices, this, name) = (choices.clone(), this.clone(), name.clone());
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            choices.into_iter().fold(menu, |menu, choice| {
                                let (this, name) = (this.clone(), name.clone());
                                menu.entry(choice.name, None, move |_, cx| {
                                    let (property, value) = (name.clone(), choice.value.clone());
                                    let set = this.update(cx, |_, cx| {
                                        cx.emit(InspectorEvent::Set { property, value });
                                    });
                                    if let Err(error) = set {
                                        log::debug!("the selection closed: {error}");
                                    }
                                })
                            })
                        }))
                    })
                    .into_any_element()
            }
            FOOTPRINT => {
                let is_missing = value.is_empty();
                let label = Label::new(if is_missing {
                    "Choose…".into()
                } else {
                    value
                })
                .size(LabelSize::Small)
                .when(is_missing, |label| label.color(Color::Accent));
                div()
                    .debug_selector(|| "part-footprint".into())
                    .child(editable_value(id, label, cx).on_click(cx.listener(
                        |this, _, window, cx| {
                            let focus_handle = this.focus_handle.clone();
                            // The canvas reads this panel to find the symbol.
                            window.defer(cx, move |window, cx| {
                                focus_handle.dispatch_action(&ChooseFootprint, window, cx)
                            });
                        },
                    )))
                    .into_any_element()
            }
            "boolean" => {
                let value = json!(property.value != json!(true));
                Checkbox::new(id, (property.value == json!(true)).into())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(InspectorEvent::Set {
                            property: name.clone(),
                            value: value.clone(),
                        });
                    }))
                    .into_any_element()
            }
            "string" | "integer" | "number" | "integer or null" | "number or null" => {
                editable_value(id, label, cx)
                    .on_click(cx.listener(move |this, _, window, cx| this.edit(index, window, cx)))
                    .into_any_element()
            }
            _ => label.color(Color::Muted).into_any_element(),
        }
    }
}

impl Render for Inspector {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rows = v_flex().w_full().gap_0p5();
        let properties = self.item.properties.clone();
        let mut group: Option<&SharedString> = None;
        for (index, property) in properties.iter().enumerate() {
            if !property.is_shown() {
                continue;
            }
            if group != Some(&property.group) && !property.group.is_empty() {
                rows = rows.child(
                    div().pt_2().child(
                        Label::new(property.group.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                );
            }
            group = Some(&property.group);
            rows = rows.child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .py_0p5()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        div()
                            .w_1_2()
                            .min_w_0()
                            .child(Label::new(property.name.clone()).size(LabelSize::Small)),
                    )
                    .child(
                        div()
                            .w_1_2()
                            .min_w_0()
                            .child(self.render_value(index, property, cx)),
                    ),
            );
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_edited_values_go_back_in_the_units_of_the_engine() {
        let property = |value_type: &str, unit: Option<&str>, value: Value| Property {
            name: "Width".into(),
            group: SharedString::default(),
            value_type: value_type.into(),
            unit: unit.map(Into::into),
            choices: Vec::new(),
            value,
            writable: true,
        };
        let width = property("integer", Some("nm"), json!(800_000));
        assert_eq!(width.editable_text(), "0.8 mm");
        for (text, nanometres) in [
            ("0.8 mm", 800_000),
            ("0,25", 250_000),
            ("10mil", 254_000),
            ("0.1 in", 2_540_000),
            ("-3 um", -3_000),
        ] {
            assert_eq!(
                width.parse(text, false).unwrap(),
                json!(nanometres),
                "{text}"
            );
        }
        assert_eq!(width.parse("1.23456 mm", true).unwrap(), json!(1_234_600));
        for text in ["", "wide", "3 kg", "3 deg"] {
            assert!(width.parse(text, false).is_err(), "{text}");
        }
        let clearance = property("integer or null", Some("nm"), Value::Null);
        assert_eq!(clearance.editable_text(), "");
        assert_eq!(clearance.parse("", false).unwrap(), Value::Null);
        let angle = property("number", Some("deg"), json!(180.0));
        assert_eq!(angle.editable_text(), "180");
        assert_eq!(angle.parse("45°", false).unwrap(), json!(45.0));
        let text = property("string", None, json!("R1"));
        assert_eq!(text.parse(" 10 k ", false).unwrap(), json!(" 10 k "));
    }

    #[test]
    fn test_titles_tell_items_apart() {
        let title = |kind: &str, properties: &[(&str, &str)]| {
            let properties: Vec<_> = properties
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect();
            let item = json!({ "kind": kind, "properties": properties });
            serde_json::from_value::<ItemProperties>(item)
                .unwrap()
                .title()
        };
        assert_eq!(
            title("pad", &[("NetName", "VCC"), ("Pad Number", "1")]),
            "Pad 1 · VCC"
        );
        assert_eq!(title("footprint", &[("Reference", "C1")]), "Footprint C1");
        assert_eq!(title("segment", &[("NetName", "")]), "Track");
        assert_eq!(title("fp_line", &[]), "Line");
    }

    #[test]
    fn test_values_are_shown_in_the_units_of_the_drawing() {
        let shown = |property: Value| {
            serde_json::from_value::<Property>(property)
                .unwrap()
                .display_value()
        };
        assert_eq!(
            shown(json!({ "name": "Width", "unit": "nm", "value": 800000 })),
            "0.8 mm"
        );
        assert_eq!(
            shown(json!({ "name": "Orientation", "unit": "deg", "value": 180.0 })),
            "180°"
        );
        assert_eq!(
            shown(json!({ "name": "Layer", "value": { "name": "F.Cu", "value": 0 } })),
            "F.Cu"
        );
        assert_eq!(shown(json!({ "name": "Locked", "value": false })), "No");
        assert_eq!(
            shown(json!({ "name": "Clearance", "unit": "nm", "value": null })),
            "–"
        );
    }
}
