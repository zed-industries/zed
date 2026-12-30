//! Variants of a part: a table in which each row has its own sizes and leaves
//! out its own steps. The engine calls them configurations.

use std::collections::HashMap;

use anyhow::Result;
use engineering_workbench::{FieldEditor, editable_value};
use gpui::{Task, Window};
use serde::Deserialize;
use serde_json::json;
use ui::{Checkbox, ToggleState, Tooltip, prelude::*};

use crate::{PartCanvas, step_inspector::row};

const PARAMETER: &str = "param:";
const STEP: &str = "suppress:";

/// The reply to SolidCraft's `config.table`.
#[derive(Clone, Debug, Default, Deserialize)]
struct Table {
    active: Option<SharedString>,
    /// Whether the part is as the active row says.
    #[serde(default)]
    matches: bool,
    #[serde(default)]
    columns: Vec<SharedString>,
    #[serde(default)]
    rows: Vec<Variant>,
}

#[derive(Clone, Debug, Deserialize)]
struct Variant {
    name: SharedString,
    #[serde(default)]
    values: HashMap<SharedString, SharedString>,
}

/// The reply to SolidCraft's `parameters.list`.
#[derive(Deserialize)]
pub struct Parameters {
    pub parameters: Vec<NamedSize>,
}

/// A size of a step, such as the length of a box.
#[derive(Clone, Debug, Deserialize)]
pub struct NamedSize {
    pub name: SharedString,
    feature: Option<SharedString>,
    input: Option<SharedString>,
}

impl NamedSize {
    pub fn title(&self) -> SharedString {
        match (&self.feature, &self.input) {
            (Some(step), Some(input)) => format!("{step} {input}").into(),
            _ => self.name.clone(),
        }
    }
}

#[derive(Default)]
pub struct Variants {
    table: Table,
    sizes: Vec<NamedSize>,
    editing: Option<FieldEditor>,
    _load: Option<Task<()>>,
}

impl Variants {
    pub fn is_typing(&self) -> bool {
        self.editing.is_some()
    }

    fn active(&self) -> Option<&Variant> {
        let active = self.table.active.as_ref()?;
        self.table.rows.iter().find(|row| row.name == *active)
    }

    fn title(&self, column: &str) -> SharedString {
        if let Some(name) = column.strip_prefix(PARAMETER) {
            let size = self.sizes.iter().find(|size| size.name == name);
            return size.map_or_else(|| SharedString::new(name), NamedSize::title);
        }
        SharedString::new(column.split_once(':').map_or(column, |(_, name)| name))
    }

    /// A name that no variant has yet.
    fn next_name(&self) -> String {
        let is_free = |name: &String| self.table.rows.iter().all(|row| row.name != *name);
        let mut names = (self.table.rows.len() + 1..).map(|number| format!("Variant {number}"));
        names.find(is_free).unwrap_or_default()
    }
}

impl PartCanvas {
    pub(crate) fn load_variants(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            self.variants = Variants::default();
            return;
        };
        let (table, sizes) = session.update(cx, |session, cx| {
            (
                session.query_as::<Table>("config.table", json!({}), cx),
                session.query_as::<Parameters>("parameters.list", json!({}), cx),
            )
        });
        self.variants._load = Some(cx.spawn(async move |this, cx| {
            let read: Result<_> = async { Ok((table.await?, sizes.await?)) }.await;
            let shown = this.update(cx, |this, cx| {
                match read {
                    Ok((table, sizes)) => {
                        this.variants.table = table;
                        this.variants.sizes = sizes.parameters;
                    }
                    Err(error) => {
                        log::warn!("could not read the variants: {error:#}");
                        this.variants.table = Table::default();
                    }
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its variants were read: {error}");
            }
        }));
    }

    /// Changes a cell of the active variant and the part with it, in one step
    /// to undo.
    fn set_cell(&mut self, column: SharedString, value: String, cx: &mut Context<Self>) {
        let Some(active) = self.variants.active() else {
            return;
        };
        if active.values.get(&column).is_some_and(|it| *it == value) {
            return;
        }
        let name = active.name.to_string();
        let values = json!({ column.as_ref(): value });
        let commands = json!([
            { "command": "config.row", "params": { "name": name, "values": values } },
            { "command": "config.activate", "params": { "row": name } },
        ]);
        self.change("batch", json!({ "commands": commands }), cx);
    }

    pub(crate) fn edit_cell(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let column = self.variants.table.columns.get(index);
        let active = self.variants.active();
        let text = active.zip(column).and_then(|(row, it)| row.values.get(it));
        let text = text.map(ToString::to_string).unwrap_or_default();
        let editing = FieldEditor::open(index, text, window, cx, Self::commit_cell);
        self.variants.editing = Some(editing);
        cx.notify();
    }

    fn commit_cell(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.variants.editing.take() else {
            return;
        };
        let text = editing.text(cx).trim().to_owned();
        let column = self.variants.table.columns.get(editing.index).cloned();
        if let Some(column) = column.filter(|_| !text.is_empty()) {
            self.set_cell(column, text, cx);
        }
        cx.notify();
    }

    fn cancel_cell(&mut self, cx: &mut Context<Self>) {
        self.variants.editing = None;
        cx.notify();
    }

    fn add_variant(&mut self, cx: &mut Context<Self>) {
        let name = self.variants.next_name();
        let commands = json!([
            { "command": "config.row", "params": { "name": name } },
            { "command": "config.activate", "params": { "row": name } },
        ]);
        self.change("batch", json!({ "commands": commands }), cx);
    }

    fn render_cell(
        &self,
        index: usize,
        column: &SharedString,
        value: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let editing = self.variants.editing.as_ref();
        if let Some(editing) = editing.filter(|editing| editing.index == index) {
            return editing.render(cx, Self::commit_cell, Self::cancel_cell);
        }
        if column.starts_with(STEP) {
            let is_in = value != "true";
            let column = column.clone();
            return Checkbox::new(("variant-step", index), ToggleState::from(is_in))
                .on_click(cx.listener(move |this, state: &ToggleState, _, cx| {
                    let is_left_out = !state.selected();
                    this.set_cell(column.clone(), is_left_out.to_string(), cx);
                }))
                .into_any_element();
        }
        let value = Label::new(value).size(LabelSize::Small);
        if !column.starts_with(PARAMETER) {
            return value.into_any_element();
        }
        editable_value(("variant-size", index), value, cx)
            .on_click(cx.listener(move |this, _, window, cx| this.edit_cell(index, window, cx)))
            .into_any_element()
    }

    pub(crate) fn render_variants(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let table = &self.variants.table;
        if table.rows.is_empty() || self.active_plane().is_some() {
            return None;
        }
        let names = table.rows.iter().enumerate().map(|(index, variant)| {
            let is_active = table.active.as_ref() == Some(&variant.name);
            let (shown, removed) = (variant.name.clone(), variant.name.clone());
            h_flex()
                .w_full()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .debug_selector(|| format!("variant-{index}"))
                        .child(
                            Button::new(("variant", index), variant.name.clone())
                                .full_width()
                                .label_size(LabelSize::Small)
                                .toggle_state(is_active)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let row = json!({ "row": shown.as_ref() });
                                    this.change("config.activate", row, cx);
                                })),
                        ),
                )
                .when(!is_active, |line| {
                    line.child(
                        IconButton::new(("variant-remove", index), IconName::Trash)
                            .icon_size(IconSize::XSmall)
                            .tooltip(Tooltip::text("Delete Variant"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let row = json!({ "name": removed.as_ref(), "delete": true });
                                this.change("config.row", row, cx);
                            })),
                    )
                })
        });
        let names: Vec<_> = names.collect();
        let mut panel = v_flex()
            .w_full()
            .gap_1()
            .child(ui::Divider::horizontal())
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(Label::new("Variants"))
                    .child(
                        div().debug_selector(|| "variant-add".into()).child(
                            IconButton::new("variant-add", IconName::Plus)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Add a Variant Like This One"))
                                .on_click(cx.listener(|this, _, _, cx| this.add_variant(cx))),
                        ),
                    ),
            )
            .children(names);
        if let Some(active) = self.variants.active().cloned() {
            for (index, column) in table.columns.iter().enumerate() {
                let value = active.values.get(column).cloned().unwrap_or_default();
                let cell = self.render_cell(index, column, value, cx);
                panel = panel.child(row(self.variants.title(column), cell, cx));
            }
            if !table.matches {
                let name = active.name;
                panel = panel.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Label::new("The part was changed since this variant was chosen.")
                                .size(LabelSize::Small)
                                .color(Color::Warning),
                        )
                        .child(
                            Button::new("variant-keep", "Keep the Changes in It")
                                .label_size(LabelSize::Small)
                                .style(ButtonStyle::Outlined)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let row = json!({ "row": name.as_ref() });
                                    this.change("config.update_from_design", row, cx);
                                })),
                        ),
                );
            }
        }
        Some(panel.into_any_element())
    }

    #[cfg(test)]
    pub(crate) fn variant_names(&self) -> (Vec<String>, Option<String>) {
        let names = self
            .variants
            .table
            .rows
            .iter()
            .map(|row| row.name.to_string());
        let active = self.variants.table.active.as_ref().map(ToString::to_string);
        (names.collect(), active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_columns_have_the_names_that_a_person_knows() {
        let variants = Variants {
            table: serde_json::from_value(json!({
                "active": "Long",
                "columns": ["param:d1", "param:width", "suppress:Hole1"],
                "rows": [{ "name": "Long", "values": { "param:d1": "90" } }, { "name": "Variant 3" }],
            }))
            .unwrap(),
            sizes: serde_json::from_value(json!([
                { "name": "d1", "feature": "Box1", "input": "Length" },
                { "name": "width", "feature": null, "input": null },
            ]))
            .unwrap(),
            ..Variants::default()
        };
        let titles = variants.table.columns.iter();
        let titles: Vec<_> = titles.map(|column| variants.title(column)).collect();
        assert_eq!(titles, ["Box1 Length", "width", "Hole1"]);
        assert_eq!(variants.active().unwrap().values["param:d1"], "90");
        assert_eq!(variants.next_name(), "Variant 4");
    }
}
