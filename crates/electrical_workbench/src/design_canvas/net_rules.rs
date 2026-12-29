use engineering_workbench::{FieldEditor, editable_value};
use gpui::EventEmitter;

use super::*;
use crate::inspector::{length_text, parse_length};

const DEFAULT_CLASS: &str = "Default";
/// The values that a class has, as the engine and as a person call them.
const VALUES: [(&str, &str); 4] = [
    ("track_width", "Track Width"),
    ("clearance", "Clearance"),
    ("via_diameter", "Via Size"),
    ("via_drill", "Via Drill"),
];
const NAME_FIELD: usize = VALUES.len();
const NETS_FIELD: usize = VALUES.len() + 1;
const FIELDS: usize = VALUES.len() + 2;

/// The page `net_classes` of Kelvin's `setup` command, which goes back the
/// same way. The parts that Zee does not show stay as they are.
#[derive(Clone, Debug, Default, Deserialize)]
struct NetClasses {
    classes: Vec<serde_json::Map<String, Value>>,
    patterns: Vec<Pattern>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, serde::Serialize)]
struct Pattern {
    netclass: String,
    pattern: String,
}

impl NetClasses {
    fn name(&self, class: usize) -> &str {
        let class = self.classes.get(class);
        let name = class.and_then(|class| class.get("name")?.as_str());
        name.unwrap_or_default()
    }

    fn text(&self, class: usize, field: usize) -> String {
        if field == NAME_FIELD {
            return self.name(class).to_owned();
        }
        if field == NETS_FIELD {
            let name = self.name(class);
            let patterns = self.patterns.iter().filter(|it| it.netclass == name);
            let patterns: Vec<_> = patterns.map(|it| it.pattern.as_str()).collect();
            return patterns.join(", ");
        }
        let value = VALUES
            .get(field)
            .and_then(|(key, _)| self.classes.get(class)?.get(*key)?.as_f64());
        value.map(length_text).unwrap_or_default()
    }

    /// Takes over what a person typed.
    fn set(&mut self, class: usize, field: usize, text: &str) -> Result<()> {
        let old_name = self.name(class).to_owned();
        let text = text.trim();
        if field == NETS_FIELD {
            self.patterns.retain(|it| it.netclass != old_name);
            let patterns = text.split(',').map(str::trim).filter(|it| !it.is_empty());
            for pattern in patterns {
                // A net takes one class, so the last word on it counts.
                self.patterns.retain(|it| it.pattern != pattern);
                self.patterns.push(Pattern {
                    netclass: old_name.clone(),
                    pattern: pattern.to_owned(),
                });
            }
            return Ok(());
        }
        let (key, value) = if field == NAME_FIELD {
            let is_taken = (0..self.classes.len())
                .any(|other| other != class && self.name(other).eq_ignore_ascii_case(text));
            anyhow::ensure!(!text.is_empty(), "A net class needs a name.");
            anyhow::ensure!(!is_taken, "There is a net class “{text}” already.");
            for pattern in &mut self.patterns {
                if pattern.netclass == old_name {
                    pattern.netclass = text.to_owned();
                }
            }
            ("name", json!(text))
        } else {
            let Some((key, label)) = VALUES.get(field) else {
                return Ok(());
            };
            let length = parse_length(label, text)?;
            anyhow::ensure!(length >= 0, "{label} cannot be negative.");
            (*key, json!(length))
        };
        if let Some(class) = self.classes.get_mut(class) {
            class.insert(key.to_owned(), value);
        }
        Ok(())
    }

    /// Adds a class with the values of the default one.
    fn add(&mut self) {
        let is_default = |class: &usize| self.name(*class) == DEFAULT_CLASS;
        let default = (0..self.classes.len()).find(is_default);
        let mut class = default
            .and_then(|default| self.classes.get(default).cloned())
            .unwrap_or_default();
        let names = 1..=self.classes.len() + 1;
        let mut names = names.map(|number| format!("Class {number}"));
        let is_free = |name: &String| (0..self.classes.len()).all(|class| self.name(class) != name);
        class.insert("name".into(), json!(names.find(is_free)));
        self.classes.insert(0, class);
    }

    fn remove(&mut self, class: usize) {
        let name = self.name(class).to_owned();
        if class < self.classes.len() && name != DEFAULT_CLASS {
            self.classes.remove(class);
            self.patterns.retain(|it| it.netclass != name);
        }
    }

    fn command(&self) -> Value {
        json!({ "classes": self.classes, "patterns": self.patterns })
    }
}

/// Edits how wide and how far apart the tracks of each net are.
pub(super) struct NetRules {
    rules: NetClasses,
    editing: Option<FieldEditor>,
}

pub(super) enum NetRulesEvent {
    Change(Value),
    Refused(SharedString),
    FinishedEditing,
}

impl EventEmitter<NetRulesEvent> for NetRules {}

impl NetRules {
    pub(super) fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    fn change(&mut self, rules: NetClasses, cx: &mut Context<Self>) {
        cx.emit(NetRulesEvent::Change(rules.command()));
        self.rules = rules;
        cx.notify();
    }

    fn edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        let text = self.rules.text(index / FIELDS, index % FIELDS);
        self.editing = Some(FieldEditor::open(index, text, window, cx, Self::commit));
        cx.notify();
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        cx.notify();
        cx.emit(NetRulesEvent::FinishedEditing);
        let (class, field) = (editing.index / FIELDS, editing.index % FIELDS);
        let text = editing.text(cx);
        if text == self.rules.text(class, field) {
            return;
        }
        let mut rules = self.rules.clone();
        match rules.set(class, field, &text) {
            Ok(()) => self.change(rules, cx),
            Err(error) => cx.emit(NetRulesEvent::Refused(error.to_string().into())),
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            cx.emit(NetRulesEvent::FinishedEditing);
            cx.notify();
        }
    }

    fn render_field(&self, class: usize, field: usize, cx: &mut Context<Self>) -> AnyElement {
        let index = class * FIELDS + field;
        let editing = self.editing.as_ref().filter(|it| it.index == index);
        if let Some(editing) = editing {
            return editing.render(cx, Self::commit, Self::cancel);
        }
        let text = self.rules.text(class, field);
        let is_missing = text.is_empty();
        let label = Label::new(if is_missing { "Add…".into() } else { text })
            .size(LabelSize::Small)
            .when(is_missing, |label| label.color(Color::Muted));
        let id = SharedString::from(format!("net-rule-{class}-{field}"));
        let selector = id.to_string();
        div()
            .debug_selector(move || selector)
            .child(
                editable_value(id, label, cx)
                    .on_click(cx.listener(move |this, _, window, cx| this.edit(index, window, cx))),
            )
            .into_any_element()
    }
}

impl Render for NetRules {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let row = |label: &'static str, value: AnyElement| {
            h_flex()
                .w_full()
                .gap_2()
                .child(
                    div()
                        .w_1_2()
                        .child(Label::new(label).size(LabelSize::Small)),
                )
                .child(div().w_1_2().min_w_0().child(value))
        };
        let mut panel = v_flex().w_full().pt_3().gap_1().child(
            h_flex()
                .justify_between()
                .child(Label::new("Design Rules"))
                .child(
                    IconButton::new("add-net-class", IconName::Plus)
                        .icon_size(IconSize::Small)
                        .tooltip(ui::Tooltip::text("Add Net Class"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let mut rules = this.rules.clone();
                            rules.add();
                            this.change(rules, cx);
                        })),
                ),
        );
        for class in 0..self.rules.classes.len() {
            let is_default = self.rules.name(class) == DEFAULT_CLASS;
            let title = if is_default {
                Label::new("All Other Nets")
                    .size(LabelSize::Small)
                    .into_any_element()
            } else {
                self.render_field(class, NAME_FIELD, cx)
            };
            panel = panel.child(h_flex().pt_1().justify_between().child(title).when(
                !is_default,
                |title| {
                    title.child(
                        IconButton::new(("remove-net-class", class), IconName::Trash)
                            .icon_size(IconSize::Small)
                            .tooltip(ui::Tooltip::text("Remove Net Class"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut rules = this.rules.clone();
                                rules.remove(class);
                                this.change(rules, cx);
                            })),
                    )
                },
            ));
            if !is_default {
                panel = panel.child(row("Nets", self.render_field(class, NETS_FIELD, cx)));
            }
            for (field, (_, label)) in VALUES.into_iter().enumerate() {
                panel = panel.child(row(label, self.render_field(class, field, cx)));
            }
        }
        panel
    }
}

impl DesignCanvas {
    pub(super) fn load_net_rules(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx).filter(|_| self.is_board(cx)) else {
            return;
        };
        let rules = session.update(cx, |session, cx| {
            session.query_as::<NetClasses>("setup", json!({ "page": "net_classes" }), cx)
        });
        cx.spawn(async move |this, cx| {
            let rules = rules.await;
            let shown = this.update(cx, |this, cx| match rules {
                Ok(rules) => this.show_net_rules(rules, cx),
                // A board without a project has no net classes.
                Err(error) => log::debug!("there are no net classes: {error:#}"),
            });
            if let Err(error) = shown {
                log::debug!("the board closed before its rules were read: {error}");
            }
        })
        .detach();
    }

    fn show_net_rules(&mut self, rules: NetClasses, cx: &mut Context<Self>) {
        if let Some(shown) = &self.net_rules {
            shown.update(cx, |shown, cx| {
                shown.rules = rules;
                cx.notify();
            });
            return;
        }
        let shown = cx.new(|_| NetRules {
            rules,
            editing: None,
        });
        cx.subscribe(&shown, |this, _, event: &NetRulesEvent, cx| match event {
            NetRulesEvent::Change(arguments) => {
                this.change("net_classes_set", arguments.clone(), cx)
            }
            NetRulesEvent::Refused(reason) => {
                let error = anyhow::anyhow!("{reason}");
                this.design
                    .update(cx, |design, cx| design.show_error(&error, cx));
                this.load_net_rules(cx);
            }
            NetRulesEvent::FinishedEditing => cx.notify(),
        })
        .detach();
        self.net_rules = Some(shown);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> NetClasses {
        serde_json::from_value(json!({
            "classes": [
                { "name": "Power", "track_width": 800_000, "clearance": 280_000, "line_style": 0 },
                { "name": "Default", "track_width": 200_000, "clearance": 200_000 },
            ],
            "patterns": [
                { "netclass": "Power", "pattern": "GND" },
                { "netclass": "Power", "pattern": "VCC" },
            ],
        }))
        .unwrap()
    }

    #[test]
    fn test_typed_rules_change_only_what_was_typed() {
        let mut edited = rules();
        assert_eq!(edited.text(0, 0), "0.8 mm");
        assert_eq!(edited.text(0, NETS_FIELD), "GND, VCC");
        edited.set(0, 0, "1").unwrap();
        edited.set(0, NAME_FIELD, "Supply").unwrap();
        edited.set(0, NETS_FIELD, "GND,, +5V").unwrap();
        assert!(edited.set(0, 1, "wide").is_err());
        assert!(edited.set(0, NAME_FIELD, "default").is_err());
        assert_eq!(
            edited.command(),
            json!({
                "classes": [
                    { "name": "Supply", "track_width": 1_000_000, "clearance": 280_000, "line_style": 0 },
                    { "name": "Default", "track_width": 200_000, "clearance": 200_000 },
                ],
                "patterns": [
                    { "netclass": "Supply", "pattern": "GND" },
                    { "netclass": "Supply", "pattern": "+5V" },
                ],
            })
        );
    }

    #[test]
    fn test_classes_are_added_and_removed_but_never_the_default_one() {
        let mut edited = rules();
        edited.add();
        assert_eq!(
            (edited.name(0), edited.text(0, 0)),
            ("Class 1", "0.2 mm".into())
        );
        edited.remove(1);
        edited.remove(1);
        assert_eq!((edited.classes.len(), edited.patterns.len()), (2, 0));
        assert_eq!(edited.name(1), DEFAULT_CLASS);
    }
}
