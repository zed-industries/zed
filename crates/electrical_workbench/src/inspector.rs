use gpui::SharedString;
use serde::Deserialize;
use serde_json::Value;
use ui::prelude::*;

const NIL_ID: &str = "00000000-0000-0000-0000-000000000000";

/// The reply to Kelvin's `item_properties` command.
#[derive(Clone, Debug, Deserialize)]
pub struct ItemProperties {
    kind: String,
    properties: Vec<Property>,
}

#[derive(Clone, Debug, Deserialize)]
struct Property {
    name: SharedString,
    #[serde(default)]
    group: SharedString,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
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
                // `f64` prints the fewest digits that name the same number.
                Some(nanometres) => format!("{} mm", nanometres / 1_000_000.),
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
}

impl ItemProperties {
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

    pub fn render(&self, cx: &App) -> impl IntoElement + use<> {
        let mut rows = v_flex().w_full().gap_0p5();
        let mut group: Option<&SharedString> = None;
        for property in self
            .properties
            .iter()
            .filter(|property| property.is_shown())
        {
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
                        div().w_1_2().min_w_0().child(
                            Label::new(property.name.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    )
                    .child(
                        div()
                            .w_1_2()
                            .min_w_0()
                            .child(Label::new(property.display_value()).size(LabelSize::Small)),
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
