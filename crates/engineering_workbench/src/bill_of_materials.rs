//! The list of what has to be bought or made to build a design.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use ui::{Tooltip, prelude::*};

/// Beside the design, so that the files stay with the project.
pub const BILL_FOLDER: &str = "bom";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BillOfMaterials {
    /// Keeps the lists of designs apart that have the same name.
    pub kind: &'static str,
    /// What the table calls the values of its lines.
    pub columns: Vec<&'static str>,
    pub lines: Vec<BillLine>,
    /// Counts and sums, in one line.
    pub summary: SharedString,
    /// What a person should know before they rely on the list.
    pub notes: Vec<SharedString>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BillLine {
    pub count: usize,
    pub name: SharedString,
    /// What tells it apart from similar parts.
    pub details: Vec<SharedString>,
    /// One value for each column.
    pub values: Vec<String>,
}

fn quoted(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

impl BillOfMaterials {
    pub fn to_csv(&self) -> String {
        let line = |values: Vec<String>| values.join(",") + "\n";
        let mut text = line(self.columns.iter().map(|title| quoted(title)).collect());
        for part in &self.lines {
            text += &line(part.values.iter().map(|value| quoted(value)).collect());
        }
        text
    }

    /// Where the list of a design goes.
    fn path_for(&self, design: &Path) -> PathBuf {
        let name = design.file_stem().unwrap_or_default().to_string_lossy();
        design
            .with_file_name(BILL_FOLDER)
            .join(format!("{name}-{}-bom.csv", self.kind))
    }

    /// Writes the list beside its design, for spreadsheets and suppliers.
    pub fn write_beside(&self, design: &Path) -> Result<PathBuf> {
        let path = self.path_for(design);
        let folder = path.parent().unwrap_or(design);
        std::fs::create_dir_all(folder)
            .with_context(|| format!("could not create {}", folder.display()))?;
        std::fs::write(&path, self.to_csv())
            .with_context(|| format!("could not write {}", path.display()))?;
        Ok(path)
    }
}

pub fn render_bill(
    bill: &BillOfMaterials,
    on_export: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    on_close: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
    let lines = bill.lines.iter().map(|line| {
        let details = line.details.iter().cloned();
        h_flex()
            .w_full()
            .items_start()
            .gap_2()
            .py_0p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                div()
                    .w_8()
                    .flex_none()
                    .child(small(format!("{}×", line.count).into())),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(small(line.name.clone()))
                    .children(details.map(|detail| small(detail).color(Color::Muted))),
            )
    });
    let notes = bill.notes.iter().map(|note| {
        h_flex()
            .items_start()
            .gap_1()
            .child(
                Icon::new(IconName::Warning)
                    .size(IconSize::Small)
                    .color(Color::Warning),
            )
            .child(div().min_w_0().child(small(note.clone())))
    });
    v_flex()
        .debug_selector(|| "bill-of-materials".into())
        .w_full()
        .pt_3()
        .gap_1()
        .child(
            h_flex()
                .justify_between()
                .child(Label::new("Bill of Materials"))
                .child(
                    IconButton::new("close-bill", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Close"))
                        .on_click(on_close),
                ),
        )
        .child(small(bill.summary.clone()).color(Color::Muted))
        .children(notes)
        .children(lines)
        .child(
            div().debug_selector(|| "export-bill".into()).child(
                Button::new("export-bill", "Export as CSV")
                    .label_size(LabelSize::Small)
                    .disabled(bill.lines.is_empty())
                    .on_click(on_export),
            ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_list_goes_into_a_folder_beside_its_design() {
        let folder = std::env::temp_dir().join(format!("zee-bill-{}", std::process::id()));
        let design = folder.join("lamp.sc");
        let bill = BillOfMaterials {
            kind: "mechanical",
            columns: vec!["Quantity", "Name"],
            lines: vec![BillLine {
                count: 2,
                values: vec!["2".into(), "Screw, 3/8\"".into()],
                ..BillLine::default()
            }],
            ..BillOfMaterials::default()
        };
        let path = bill.write_beside(&design).unwrap();
        assert_eq!(path, folder.join("bom/lamp-mechanical-bom.csv"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "Quantity,Name\n2,\"Screw, 3/8\"\"\"\n");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
