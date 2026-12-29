//! The components of an assembly: where they sit, which files they come from,
//! and the views that pull them apart.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use engineering_engine::solidcraft::{own_component, warning_in};
use engineering_workbench::{MenuChoice, PlacedMenu, camera::Placement, open_files};
use gpui::{MouseButton, MouseDownEvent, SharedString, Task, Window};
use serde::Deserialize;
use serde_json::{Value, json};
use ui::{ListItem, Tooltip, prelude::*};
use workspace::{WorkbenchKind, Workspace};

use crate::PartCanvas;

pub const UPDATE_LINKS: &str = "component.update_links";
/// The design itself is the first component.
const ROOT: u64 = 0;

/// The reply to SolidCraft's `component.list` command.
#[derive(Default, Deserialize)]
pub struct ComponentList {
    active: u64,
    components: Vec<Component>,
}

#[derive(Deserialize)]
struct Component {
    id: u64,
    name: SharedString,
    #[serde(default)]
    bodies: Vec<SharedString>,
    /// What is placed inside of it.
    #[serde(default)]
    children: Vec<Occurrence>,
    /// Every place where it is itself.
    #[serde(default)]
    occurrences: Vec<Occurrence>,
}

#[derive(Clone, Deserialize)]
struct Occurrence {
    id: u64,
    component: u64,
    name: SharedString,
    #[serde(default)]
    grounded: bool,
    /// Where it is in its parent, column by column.
    transform: Option<[[f32; 4]; 4]>,
}

/// The reply to SolidCraft's `component.links` command.
#[derive(Deserialize)]
struct LinkList {
    links: Vec<Link>,
}

#[derive(Clone, Deserialize)]
struct Link {
    component: u64,
    name: SharedString,
    file: Option<PathBuf>,
    found: Option<bool>,
    changed: Option<bool>,
}

/// The reply to SolidCraft's `explode.list` command.
#[derive(Deserialize)]
struct ViewList {
    shown: Option<u64>,
    views: Vec<ExplodedView>,
}

#[derive(Deserialize)]
struct ExplodedView {
    id: u64,
    name: SharedString,
}

#[derive(Default)]
pub struct Components {
    list: ComponentList,
    links: Vec<Link>,
    views: Vec<ExplodedView>,
    shown_view: Option<u64>,
    /// The bodies that were hidden with their component, to show them again.
    hidden: HashMap<SharedString, Vec<SharedString>>,
    _load: Option<Task<()>>,
    _load_links: Option<Task<()>>,
}

/// A component where it is placed, and how deep inside of others.
struct Placed<'a> {
    occurrence: &'a Occurrence,
    component: &'a Component,
    link: Option<&'a Link>,
    depth: usize,
}

impl Link {
    fn is_missing(&self) -> bool {
        self.found == Some(false)
    }

    fn is_changed(&self) -> bool {
        self.changed == Some(true)
    }

    /// The workbench that opens the file.
    fn kind(&self) -> Option<WorkbenchKind> {
        match self.file.as_ref()?.extension()?.to_str()? {
            "sc" | "step" | "stp" => Some(WorkbenchKind::MechanicalCad),
            "kicad_pcb" => Some(WorkbenchKind::ElectricalCad),
            _ => None,
        }
    }
}

impl Occurrence {
    fn placement(&self) -> Placement {
        let Some(columns) = self.transform else {
            return Placement::NONE;
        };
        let [x, y, z, origin] = columns.map(|[x, y, z, _]| [x, y, z]);
        Placement {
            columns: [x, y, z],
            origin,
        }
    }
}

impl ComponentList {
    fn component(&self, id: u64) -> Option<&Component> {
        self.components.iter().find(|it| it.id == id)
    }

    /// Where every component is in the design, by the names on the way to it.
    pub fn placements(&self) -> HashMap<String, Placement> {
        let mut placements = HashMap::new();
        let mut open = vec![(ROOT, String::new(), Placement::NONE, 0)];
        while let Some((parent, path, outer, depth)) = open.pop() {
            let Some(parent) = self
                .component(parent)
                .filter(|_| depth <= self.components.len())
            else {
                continue;
            };
            for occurrence in &parent.children {
                let path = match path.as_str() {
                    "" => occurrence.name.to_string(),
                    path => format!("{path}/{}", occurrence.name),
                };
                let placement = occurrence.placement().within(&outer);
                placements.insert(path.clone(), placement);
                open.push((occurrence.component, path, placement, depth + 1));
            }
        }
        placements
    }
}

impl Components {
    fn component(&self, id: u64) -> Option<&Component> {
        self.list.component(id)
    }

    /// The components in the order of the tree. What is inside a linked one
    /// belongs to its file, and moves with it.
    fn placed(&self) -> Vec<Placed<'_>> {
        let mut placed = Vec::new();
        if let Some(root) = self.component(ROOT) {
            self.place(root, 0, &mut placed);
        }
        placed
    }

    fn place<'a>(&'a self, parent: &'a Component, depth: usize, placed: &mut Vec<Placed<'a>>) {
        if depth > self.list.components.len() {
            return;
        }
        for occurrence in &parent.children {
            let Some(component) = self.component(occurrence.component) else {
                continue;
            };
            let link = self
                .links
                .iter()
                .find(|link| link.component == component.id);
            placed.push(Placed {
                occurrence,
                component,
                link,
                depth,
            });
            // Every copy has the same things inside, which are listed once.
            let is_first = !placed
                .iter()
                .rev()
                .skip(1)
                .any(|it| it.component.id == component.id);
            if link.is_none() && is_first {
                self.place(component, depth + 1, placed);
            }
        }
    }

    pub fn occurrence_names(&self) -> Vec<SharedString> {
        let placed = self.placed().into_iter();
        placed.map(|it| it.occurrence.name.clone()).collect()
    }

    #[cfg(test)]
    pub fn fixed_names(&self) -> Vec<SharedString> {
        let fixed = self
            .placed()
            .into_iter()
            .filter(|it| it.occurrence.grounded);
        fixed.map(|it| it.occurrence.name.clone()).collect()
    }

    pub fn names(&self) -> Vec<SharedString> {
        let mut known = HashSet::new();
        let placed = self.placed().into_iter();
        placed
            .filter(|it| known.insert(it.component.id))
            .map(|it| it.component.name.clone())
            .collect()
    }

    pub fn linked_names(&self) -> Vec<SharedString> {
        self.links.iter().map(|link| link.name.clone()).collect()
    }

    pub fn view_names(&self) -> Vec<SharedString> {
        self.views.iter().map(|view| view.name.clone()).collect()
    }

    /// The component that a joint holds, for a place on something inside of it.
    /// `path` leads from the design to that thing.
    pub fn held_by_joint(&self, path: &[u64]) -> Option<SharedString> {
        let placed = self.placed();
        let mut within = path.iter().rev();
        within.find_map(|id| {
            let placed = placed.iter().find(|it| it.occurrence.id == *id)?;
            Some(placed.occurrence.name.clone())
        })
    }

    /// The names of linked files that differ now and did not before.
    fn take_links(&mut self, links: Vec<Link>) -> Vec<SharedString> {
        let was_changed = |component| {
            let mut before = self.links.iter();
            before.any(|link| link.component == component && link.is_changed())
        };
        let changed = links
            .iter()
            .filter(|link| link.is_changed() && !was_changed(link.component));
        let changed = changed.map(|link| link.name.clone()).collect();
        self.links = links;
        changed
    }
}

/// What a person should know after a command that the engine carried out.
pub fn notice_for(command: &str, reply: &Value) -> Option<String> {
    let warning = warning_in(reply);
    if let Some(name) = own_component(reply) {
        let gathered =
            format!("What was in no component before is now “{name}”, so that joints can hold it.");
        return Some(match warning {
            Some(warning) => format!("{gathered} {warning}"),
            None => gathered,
        });
    }
    if command != UPDATE_LINKS || warning.is_some() {
        return warning;
    }
    let updated = reply["updated"].as_array()?;
    let names: Vec<_> = updated
        .iter()
        .filter_map(|it| it.as_str().or(it["name"].as_str()))
        .collect();
    Some(if updated.is_empty() {
        "All linked files were up to date.".into()
    } else if names.is_empty() {
        "The linked files are up to date again.".into()
    } else {
        format!("Updated {}.", names.join(", "))
    })
}

impl PartCanvas {
    pub(crate) fn load_components(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let (list, views) = session.update(cx, |session, cx| {
            (
                session.query_as::<ComponentList>("component.list", json!({}), cx),
                session.query_as::<ViewList>("explode.list", json!({}), cx),
            )
        });
        self.components._load = Some(cx.spawn(async move |this, cx| {
            let (list, views) = (list.await, views.await);
            let shown = this.update(cx, |this, cx| {
                match list {
                    Ok(list) => this.components.list = list,
                    Err(error) => log::warn!("could not read the components: {error:#}"),
                }
                match views {
                    Ok(list) => {
                        this.components.views = list.views;
                        this.components.shown_view = list.shown;
                    }
                    Err(error) => log::warn!("could not read the exploded views: {error:#}"),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its components were read: {error}");
            }
        }));
        self.load_links(cx);
    }

    /// Looks whether the linked files are still what the design last read.
    pub(crate) fn load_links(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let links = session.update(cx, |session, cx| {
            session.query_as::<LinkList>("component.links", json!({}), cx)
        });
        self.components._load_links = Some(cx.spawn(async move |this, cx| {
            let links = links.await;
            let shown = this.update(cx, |this, cx| {
                match links {
                    Ok(list) => {
                        let changed = this.components.take_links(list.links);
                        if !changed.is_empty() {
                            let verb = if changed.len() == 1 { "has" } else { "have" };
                            let notice = format!(
                                "{} {verb} changed. Choose Update Links to bring the changes in.",
                                changed.join(", ")
                            );
                            this.design
                                .update(cx, |design, cx| design.show_notice(notice, cx));
                        }
                    }
                    Err(error) => log::warn!("could not read the linked files: {error:#}"),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its links were read: {error}");
            }
        }));
    }

    #[cfg(test)]
    pub(crate) fn shows_exploded_view(&self) -> bool {
        self.components.shown_view.is_some()
    }

    pub(crate) fn has_links(&self) -> bool {
        !self.components.links.is_empty()
    }

    pub(crate) fn open_linked(
        &mut self,
        kind: WorkbenchKind,
        file: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let workspace = workspace.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            if let Err(error) = open_files(&workspace, kind, vec![file], cx).await {
                let shown = this.update(cx, |this, cx| {
                    this.design
                        .update(cx, |design, cx| design.show_error(&error, cx))
                });
                if let Err(closed) = shown {
                    log::debug!("the design closed before {error:#}: {closed}");
                }
            }
        })
        .detach();
    }

    /// What can be done with a component, by the name of where it is placed.
    pub(crate) fn component_choices(
        &self,
        name: &SharedString,
        cx: &Context<Self>,
    ) -> Vec<Vec<MenuChoice>> {
        let placed = self.components.placed();
        let Some(placed) = placed.iter().find(|it| it.occurrence.name == *name) else {
            return Vec::new();
        };
        let (occurrence, component) = (placed.occurrence, placed.component);
        let id = component.id;
        let mut groups = Vec::new();
        if let Some(link) = placed.link {
            let mut linked = Vec::new();
            if let Some((kind, file)) = link.kind().zip(link.file.clone()) {
                let shown = Path::new(&file).file_name().unwrap_or_default();
                let label = format!("Open {}", shown.to_string_lossy());
                linked.push(
                    self.choice(label, cx, move |this, window, cx| {
                        this.open_linked(kind, file.clone(), window, cx)
                    })
                    .unavailable(link.is_missing().then_some("The file is missing")),
                );
            }
            linked.push(self.choice("Update Links", cx, |this, window, cx| {
                this.run_tool(UPDATE_LINKS, window, cx)
            }));
            linked.push(self.choice("Break Link", cx, move |this, _, cx| {
                this.change("component.break_link", json!({ "component": id }), cx)
            }));
            groups.push(linked);
        }

        let mut change = Vec::new();
        if placed.link.is_none() && id != self.components.list.active {
            change.push(self.choice("Add New Parts Here", cx, move |this, _, cx| {
                this.change("component.activate", json!({ "component": id }), cx)
            }));
        }
        let own_name = component.name.clone();
        change.push(
            self.choice("Rename Component", cx, move |this, window, cx| {
                this.start_named("component.rename", "component", &own_name, window, cx)
            }),
        );
        let copied = name.clone();
        change.push(
            self.choice("Place Another Copy", cx, move |this, window, cx| {
                this.start_named("occurrence.copy", "occurrence", &copied, window, cx)
            }),
        );
        let moved = name.clone();
        let is_fixed = occurrence.grounded;
        change.push(
            self.choice("Move or Turn", cx, move |this, window, cx| {
                this.start_named("occurrence.move", "occurrence", &moved, window, cx)
            })
            .unavailable(is_fixed.then_some("It is fixed in place")),
        );
        let placed_id = occurrence.id;
        change.push(
            self.choice("Fixed in Place", cx, move |this, _, cx| {
                let ground = json!({ "occurrence": placed_id, "grounded": !is_fixed });
                this.change("occurrence.ground", ground, cx);
            })
            .on(is_fixed),
        );
        groups.push(change);

        let part = self.part.as_ref();
        let bodies = part.map_or_else(Vec::new, |part| part.bodies_within(name));
        let mut last = Vec::new();
        if !bodies.is_empty() {
            let hidden = name.clone();
            last.push(self.choice(format!("Hide {name}"), cx, move |this, _, cx| {
                this.show_items(false, &bodies, cx);
                this.components
                    .hidden
                    .insert(hidden.clone(), bodies.clone());
            }));
        } else if let Some(bodies) = self.components.hidden.get(name).cloned() {
            last.push(self.choice(format!("Show {name}"), cx, move |this, _, cx| {
                this.show_items(true, &bodies, cx)
            }));
        }
        let label = match component.occurrences.len() {
            0 | 1 => format!("Delete {}", component.name),
            count => format!("Delete All {count} of {}", component.name),
        };
        last.push(self.choice(label, cx, move |this, _, cx| {
            this.change("component.delete", json!({ "component": id }), cx)
        }));
        groups.push(last);
        groups
    }

    fn open_component_menu(
        &mut self,
        name: &SharedString,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups = self.component_choices(name, cx);
        let focus_handle = self.focus_handle.clone();
        self.item_menu = Some(PlacedMenu::open(
            groups,
            event.position,
            focus_handle,
            window,
            cx,
            |this: &mut Self| this.item_menu = None,
        ));
        cx.notify();
    }

    /// The components of an assembly. New parts go into the active one.
    pub(crate) fn render_components(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let placed = self.components.placed();
        if placed.is_empty() || self.active_plane().is_some() {
            return None;
        }
        let note = |text: &'static str| Label::new(text).size(LabelSize::Small).color(Color::Muted);
        let mut rows = v_flex()
            .w_full()
            .gap_0p5()
            .child(ui::Divider::horizontal())
            .child(Label::new("Components"))
            .child(note(
                "New parts go into the one that is marked. Right-click for more.",
            ));
        if self.components.links.iter().any(Link::is_changed) {
            rows = rows.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(note("Linked files have changed."))
                    .child(
                        div().debug_selector(|| "update-links".into()).child(
                            Button::new("update-links", "Update Links")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.run_tool(UPDATE_LINKS, window, cx)
                                })),
                        ),
                    ),
            );
        }
        let active = self.components.list.active;
        let entry = |id: SharedString, component: &Component, depth: usize| {
            let own = component.id;
            ListItem::new(id)
                .indent_level(depth)
                .toggle_state(own == active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change("component.activate", json!({ "component": own }), cx)
                }))
        };
        if let Some(root) = self.components.component(ROOT) {
            let name = Label::new(root.name.clone()).size(LabelSize::Small);
            rows = rows.child(entry("component-root".into(), root, 0).child(name));
        }
        for it in &placed {
            let name = it.occurrence.name.clone();
            let is_hidden = self.components.hidden.contains_key(&name)
                && self
                    .part
                    .as_ref()
                    .is_some_and(|part| part.bodies_within(&name).is_empty());
            let state = match it.link {
                Some(link) if link.is_missing() => Some(("Missing", Color::Error)),
                Some(link) if link.is_changed() => Some(("Changed", Color::Warning)),
                _ if is_hidden => Some(("Hidden", Color::Muted)),
                Some(_) => Some(("Linked", Color::Muted)),
                None => match it.component.bodies.len() {
                    0 => Some(("Empty", Color::Muted)),
                    _ => None,
                },
            };
            let state = state.map(|(text, color)| {
                let state = Label::new(text).size(LabelSize::XSmall).color(color);
                state.into_any_element()
            });
            let lock = it.occurrence.grounded.then(|| {
                div()
                    .id(("fixed", it.occurrence.id))
                    .child(
                        Icon::new(IconName::Lock)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .tooltip(Tooltip::text("Fixed in place"))
            });
            let row_id = format!("component-{name}");
            let row = entry(SharedString::from(&row_id), it.component, it.depth + 1)
                .child(Label::new(name.clone()).size(LabelSize::Small))
                .end_slot(h_flex().gap_1().children(state).children(lock));
            rows = rows.child(
                div()
                    .debug_selector(|| row_id)
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event, window, cx| {
                            this.open_component_menu(&name, event, window, cx)
                        }),
                    )
                    .child(row),
            );
        }
        if !self.components.views.is_empty() {
            rows = rows.child(Label::new("Exploded Views"));
        }
        for view in &self.components.views {
            let (id, is_shown) = (view.id, self.components.shown_view == Some(view.id));
            let selector = format!("exploded-{}", view.name);
            rows = rows.child(
                div().debug_selector(|| selector).child(
                    ListItem::new(("exploded-view", id))
                        .toggle_state(is_shown)
                        .child(Label::new(view.name.clone()).size(LabelSize::Small))
                        .end_slot(
                            Label::new(if is_shown { "Put Together" } else { "Show" })
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let view = if is_shown {
                                json!({})
                            } else {
                                json!({ "view": id })
                            };
                            this.change("explode.show", view, cx);
                        })),
                ),
            );
        }
        Some(rows.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn components() -> Components {
        let placed = |id: u64, component: u64, name: &str| json!({ "id": id, "component": component, "name": name, "grounded": id == 2 });
        let list = json!({ "active": 0, "components": [
            { "id": 0, "name": "case", "children": [
                placed(2, 1, "plate:1"), placed(3, 1, "plate:2"), placed(5, 4, "board:1"),
            ] },
            { "id": 1, "name": "plate", "bodies": ["Body1"], "children": [placed(8, 7, "pin:1")] },
            { "id": 4, "name": "board", "children": [placed(6, 9, "C1")] },
            { "id": 7, "name": "pin" },
            { "id": 9, "name": "capacitor" },
        ] });
        let links = json!({ "links": [
            { "component": 4, "name": "board", "file": "/a/board.kicad_pcb", "found": true,
              "changed": false },
        ] });
        let links: LinkList = serde_json::from_value(links).unwrap();
        let mut components = Components {
            list: serde_json::from_value(list).unwrap(),
            ..Components::default()
        };
        assert!(components.take_links(links.links).is_empty());
        components
    }

    #[test]
    fn test_a_linked_component_counts_as_one() {
        let components = components();
        let names = components.occurrence_names();
        assert_eq!(names, ["plate:1", "pin:1", "plate:2", "board:1"]);
        assert_eq!(components.names(), ["plate", "pin", "board"]);
        // The capacitor sits on the board, which is what a joint moves.
        assert_eq!(components.held_by_joint(&[5, 6]), Some("board:1".into()));
        assert_eq!(components.held_by_joint(&[3, 8]), Some("pin:1".into()));
        assert_eq!(components.held_by_joint(&[]), None);
    }

    #[test]
    fn test_tells_once_that_a_file_changed() {
        let mut components = components();
        let mut links = components.links.clone();
        links[0].changed = Some(true);
        assert_eq!(components.take_links(links.clone()), ["board"]);
        assert!(components.take_links(links).is_empty());
        assert_eq!(
            notice_for(
                UPDATE_LINKS,
                &json!({ "updated": ["board"], "warnings": [] })
            ),
            Some("Updated board.".into())
        );
        let several = json!({ "warnings": ["One.", "Two.", "Three."] });
        assert_eq!(
            notice_for("file.insert_gerber", &several),
            Some("One. Two. And 1 more like this.".into())
        );
    }
}
