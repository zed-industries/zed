//! The materials that all workbenches share, and the tab that shows them.

use std::path::PathBuf;

use anyhow::Result;
use editor::{Editor, EditorEvent};
use engineering_materials::{Category, Library, Material, Property};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, Global, PromptLevel, Render,
    Subscription, Window, actions,
};
use ui::{Tooltip, prelude::*};
use workspace::{Item, Workspace, item::ItemEvent};

use crate::{FieldEditor, editable_value};

actions!(
    materials,
    [
        /// Shows the properties of all materials, and lets you define your own.
        OpenMaterialLibrary,
        /// Defines a new material by its properties.
        NewMaterial,
    ]
);

const FILE: &str = "materials.json";
const NAME: usize = 0;
const NOTE: usize = 1;
const FIRST_PROPERTY: usize = 2;

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &OpenMaterialLibrary, window, cx| {
            open_material_library(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &NewMaterial, window, cx| {
            let library = open_material_library(workspace, window, cx);
            library.update(cx, |library, cx| library.add(None, window, cx));
        });
    })
    .detach();
}

/// The one list of materials of the program.
pub struct Materials {
    library: Library,
    /// Nowhere in tests, which must not change the materials of a person.
    file: Option<PathBuf>,
    error: Option<SharedString>,
}

struct GlobalMaterials(Entity<Materials>);

impl Global for GlobalMaterials {}

impl Materials {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(materials) = cx.try_global::<GlobalMaterials>() {
            return materials.0.clone();
        }
        let is_test = cfg!(any(test, feature = "test-support"));
        let file = (!is_test).then(|| paths::config_dir().join(FILE));
        let materials = cx.new(|cx| {
            let mut this = Self {
                library: Library::default(),
                file,
                error: None,
            };
            this.read_again(cx);
            this
        });
        cx.set_global(GlobalMaterials(materials.clone()));
        materials
    }

    /// The materials, if anything has asked for them before.
    pub fn known(cx: &App) -> Option<&Library> {
        let materials = cx.try_global::<GlobalMaterials>()?;
        Some(&materials.0.read(cx).library)
    }

    pub fn library(&self) -> &Library {
        &self.library
    }

    fn read(&self) -> Result<Library> {
        match &self.file {
            Some(file) => Library::read(file),
            None if self.library.supplied().is_empty() => Library::supplied_only(),
            None => Ok(self.library.clone()),
        }
    }

    /// Another window or the person may have changed the file.
    pub fn read_again(&mut self, cx: &mut Context<Self>) {
        match self.read() {
            Ok(library) => {
                self.library = library;
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("{error:#}").into());
                if self.library.supplied().is_empty() {
                    match Library::supplied_only() {
                        Ok(library) => self.library = library,
                        Err(error) => log::error!("the material library is damaged: {error:#}"),
                    }
                }
            }
        }
        cx.notify();
    }

    /// Changes the materials of the person and saves them. A file that cannot
    /// be read is left as it is.
    pub fn change<T>(
        &mut self,
        change: impl FnOnce(&mut Library) -> Result<T>,
        cx: &mut Context<Self>,
    ) -> Result<T> {
        let mut library = self.read()?;
        let changed = change(&mut library)?;
        if let Some(file) = &self.file {
            library.write(file)?;
        }
        self.library = library;
        self.error = None;
        cx.notify();
        Ok(changed)
    }
}

pub fn open_material_library(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<MaterialLibrary> {
    let materials = Materials::global(cx);
    materials.update(cx, |materials, cx| materials.read_again(cx));
    let open = workspace.items_of_type::<MaterialLibrary>(cx).next();
    if let Some(open) = open {
        workspace.activate_item(&open, true, true, window, cx);
        return open;
    }
    let library = cx.new(|cx| MaterialLibrary::new(materials, window, cx));
    workspace.add_item_to_active_pane(Box::new(library.clone()), None, true, window, cx);
    library
}

/// The tab with all materials on one side and the values of one on the other.
pub struct MaterialLibrary {
    materials: Entity<Materials>,
    focus_handle: FocusHandle,
    search: Entity<Editor>,
    selected: Option<String>,
    editing: Option<FieldEditor>,
    error: Option<SharedString>,
    _subscriptions: [Subscription; 2],
}

impl MaterialLibrary {
    fn new(materials: Entity<Materials>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search materials…", window, cx);
            editor
        });
        let subscriptions = [
            cx.observe(&materials, |_, _, cx| cx.notify()),
            cx.subscribe(&search, |_, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    cx.notify();
                }
            }),
        ];
        let first = materials.read(cx).library.all().next();
        Self {
            selected: first.map(|material| material.name.clone()),
            materials,
            focus_handle: cx.focus_handle(),
            search,
            editing: None,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    fn selected<'a>(&self, cx: &'a App) -> Option<(&'a Material, bool)> {
        let library = &self.materials.read(cx).library;
        let material = library.find(self.selected.as_deref()?)?;
        Some((material, library.is_own(&material.name)))
    }

    fn select(&mut self, name: String, cx: &mut Context<Self>) {
        self.commit(cx);
        if self.editing.is_none() {
            self.selected = Some(name);
            self.error = None;
        }
        cx.notify();
    }

    fn change<T>(
        &mut self,
        change: impl FnOnce(&mut Library) -> Result<T>,
        cx: &mut Context<Self>,
    ) -> Option<T> {
        let changed = self
            .materials
            .update(cx, |materials, cx| materials.change(change, cx));
        cx.notify();
        match changed {
            Ok(changed) => {
                self.error = None;
                Some(changed)
            }
            Err(error) => {
                self.error = Some(format!("{error:#}").into());
                None
            }
        }
    }

    /// Adds an empty material or a copy of one, and asks for its name.
    fn add(&mut self, copied: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        if self.editing.is_some() {
            return;
        }
        let added = self.change(|library| library.add(copied.as_deref()), cx);
        if let Some(name) = added {
            self.selected = Some(name);
            self.search
                .update(cx, |search, cx| search.clear(window, cx));
            self.edit(NAME, window, cx);
        }
    }

    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.selected.clone() else {
            return;
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Delete the material “{name}”?"),
            Some("Parts that are made of it keep their own copy."),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let removed = this.update(cx, |this, cx| {
                this.editing = None;
                let removed = this.change(
                    |library| {
                        library.remove(&name);
                        Ok(())
                    },
                    cx,
                );
                if removed.is_some() {
                    let first = this.materials.read(cx).library.all().next();
                    this.selected = first.map(|material| material.name.clone());
                }
            });
            if let Err(error) = removed {
                log::debug!("the materials closed before the answer: {error}");
            }
        })
        .detach();
    }

    fn edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        if self.editing.is_some() {
            return;
        }
        let Some((material, true)) = self.selected(cx) else {
            return;
        };
        let text = match index {
            NAME => material.name.clone(),
            NOTE => material.note.clone(),
            _ => property_at(index)
                .and_then(|property| Some(property.number(material.value(property)?)))
                .unwrap_or_default(),
        };
        self.editing = Some(FieldEditor::open(index, text, window, cx, Self::commit));
        cx.notify();
    }

    /// Takes the typed value. One that is refused stays open, to be corrected.
    fn commit(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        let (index, text) = (editing.index, editing.text(cx));
        let Some(name) = self.selected.clone() else {
            return;
        };
        let changed = self.change(
            |library| {
                library.edit(&name, |material| {
                    match index {
                        NAME => material.name = text.clone(),
                        NOTE => material.note = text.trim().to_owned(),
                        _ => {
                            if let Some(property) = property_at(index) {
                                material.set(property, property.parse(&text)?)?;
                            }
                        }
                    }
                    Ok(())
                })
            },
            cx,
        );
        if changed.is_none() {
            self.editing = Some(editing);
        } else if index == NAME {
            self.selected = Some(text.trim().to_owned());
        }
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        self.error = None;
        cx.notify();
    }

    fn render_list(&self, cx: &Context<Self>) -> impl IntoElement {
        let search = self.search.read(cx).text(cx);
        let library = &self.materials.read(cx).library;
        let mut groups = vec![("My Materials", library.own().iter().collect::<Vec<_>>())];
        groups.extend(Category::ALL.map(|category| {
            let supplied = library.supplied().iter();
            let in_category = supplied.filter(|material| material.category == category);
            (category.title(), in_category.collect())
        }));
        let mut index = 0_usize;
        let groups = groups.into_iter().filter_map(|(title, materials)| {
            let rows: Vec<_> = materials
                .into_iter()
                .filter(|material| material.matches(&search))
                .map(|material| {
                    index += 1;
                    let name = material.name.clone();
                    let is_selected = self.selected.as_ref() == Some(&name);
                    let selector = format!("material-{name}");
                    let colors = cx.theme().colors();
                    h_flex()
                        .id(("material", index))
                        .debug_selector(move || selector)
                        .w_full()
                        .px_2()
                        .py_0p5()
                        .gap_2()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(is_selected, |row| row.bg(colors.element_selected))
                        .hover(|row| row.bg(colors.element_hover))
                        .child(swatch(material))
                        .child(Label::new(name.clone()).truncate())
                        .on_click(cx.listener(move |this, _, _, cx| this.select(name.clone(), cx)))
                })
                .collect();
            (!rows.is_empty()).then(|| {
                v_flex()
                    .w_full()
                    .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
                    .children(rows)
            })
        });
        let groups: Vec<_> = groups.collect();
        v_flex()
            .id("material-list")
            .flex_1()
            .min_h_0()
            .gap_3()
            .p_2()
            .overflow_y_scroll()
            .when(groups.is_empty(), |list| {
                list.child(Label::new("No matches").color(Color::Muted))
            })
            .children(groups)
    }

    fn render_field(
        &self,
        index: usize,
        text: Option<String>,
        is_own: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(editing) = self.editing.as_ref().filter(|it| it.index == index) {
            return editing.render(cx, Self::commit, Self::cancel_edit);
        }
        let label = match text {
            Some(text) => Label::new(text),
            None => Label::new("Unknown").color(Color::Muted),
        };
        if !is_own {
            return label.into_any_element();
        }
        let selector = format!("material-field-{index}");
        editable_value(("material-field", index), label, cx)
            .debug_selector(move || selector)
            .on_click(cx.listener(move |this, _, window, cx| this.edit(index, window, cx)))
            .into_any_element()
    }

    fn render_material(
        &self,
        material: &Material,
        is_own: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let border = cx.theme().colors().border_variant;
        let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
        let sources = material.sources();
        let rows =
            Property::ALL
                .into_iter()
                .enumerate()
                .map(|(place, property)| {
                    let index = FIRST_PROPERTY + place;
                    let value = material.value(property).map(|value| property.shown(value));
                    // The number points to the list of sources below.
                    let source = material
                        .source(property)
                        .and_then(|source| sources.iter().position(|other| other == source))
                        .map(|source| format!("[{}]", source + 1));
                    h_flex()
                        .w_full()
                        .py_1()
                        .gap_3()
                        .border_b_1()
                        .border_color(border)
                        .child(
                            div()
                                .w_64()
                                .flex_none()
                                .child(Label::new(property.title()).color(Color::Muted)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(self.render_field(index, value, is_own, cx)),
                        )
                        .child(div().w_8().flex_none().children(
                            source.map(|source| small(source.into()).color(Color::Muted)),
                        ))
                })
                .collect::<Vec<_>>();
        let sources = sources.iter().enumerate().map(|(index, source)| {
            let mut text = format!("[{}] {}", index + 1, source.title);
            if !source.license.is_empty() {
                text.push_str(&format!(" ({})", source.license));
            }
            let reference = source.reference.clone();
            h_flex()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .child(small(text.into()).color(Color::Muted)),
                )
                .when(!reference.is_empty(), |row| {
                    row.child(
                        Button::new(("material-source", index), "Open")
                            .label_size(LabelSize::Small)
                            .on_click(move |_, _, cx| cx.open_url(&reference)),
                    )
                })
        });
        let categories = Category::ALL
            .into_iter()
            .enumerate()
            .map(|(index, category)| {
                Button::new(("material-category", index), category.title())
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Outlined)
                    .selected_style(ButtonStyle::Filled)
                    .toggle_state(material.category == category)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let Some(name) = this.selected.clone() else {
                            return;
                        };
                        this.change(
                            |library| {
                                library.edit(&name, |material| {
                                    material.category = category;
                                    Ok(())
                                })
                            },
                            cx,
                        );
                    }))
            });
        let categories: Vec<_> = categories.collect();
        let copied = material.name.clone();
        let note = Some(material.note.clone()).filter(|note| !note.is_empty());
        v_flex()
            .w_full()
            .max_w(rems(44.))
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .child(swatch(material))
                    .child(div().flex_1().min_w_0().child(if is_own {
                        self.render_field(NAME, Some(material.name.clone()), true, cx)
                    } else {
                        Headline::new(material.name.clone()).into_any_element()
                    }))
                    .child(
                        div().debug_selector(|| "duplicate-material".into()).child(
                            Button::new("duplicate-material", "Duplicate")
                                .tooltip(Tooltip::text("Make your own material from this one"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.add(Some(copied.clone()), window, cx)
                                })),
                        ),
                    )
                    .when(is_own, |row| {
                        row.child(
                            Button::new("delete-material", "Delete").on_click(
                                cx.listener(|this, _, window, cx| this.remove(window, cx)),
                            ),
                        )
                    }),
            )
            .when(is_own, |shown| {
                shown
                    .child(h_flex().gap_1().children(categories))
                    .child(self.render_field(
                        NOTE,
                        Some(note.clone().unwrap_or_else(|| "Add a note…".into())),
                        true,
                        cx,
                    ))
            })
            .when(!is_own, |shown| {
                shown.children(note.map(|note| Label::new(note).color(Color::Muted)))
            })
            .child(v_flex().w_full().children(rows))
            .when(is_own, |shown| {
                shown.child(
                    small(
                        "Click a value to type it. Leave it empty if you do not know it: tools \
                         that need it will say so. Mechanical CAD needs the density."
                            .into(),
                    )
                    .color(Color::Muted),
                )
            })
            .child(v_flex().gap_1().children(sources))
    }
}

fn property_at(index: usize) -> Option<Property> {
    let place = index.checked_sub(FIRST_PROPERTY)?;
    Property::ALL.get(place).copied()
}

fn swatch(material: &Material) -> Div {
    let color = material.color.as_deref();
    let color = color.and_then(|color| u32::from_str_radix(color.strip_prefix('#')?, 16).ok());
    div()
        .size_3()
        .flex_none()
        .rounded_sm()
        .when_some(color, |swatch, color| swatch.bg(gpui::rgb(color)))
}

impl EventEmitter<ItemEvent> for MaterialLibrary {}

impl Focusable for MaterialLibrary {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for MaterialLibrary {
    type Event = ItemEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Blocks))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        "Materials".into()
    }

    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        emit(*event)
    }
}

impl Render for MaterialLibrary {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self
            .selected(cx)
            .map(|(material, is_own)| (material.clone(), is_own));
        let shown = shown.map(|(material, is_own)| {
            self.render_material(&material, is_own, cx)
                .into_any_element()
        });
        let error = self.error.clone();
        let error = error.or_else(|| self.materials.read(cx).error.clone());
        let colors = cx.theme().colors();
        h_flex()
            .debug_selector(|| "material-library".into())
            .track_focus(&self.focus_handle)
            .size_full()
            .items_start()
            .bg(colors.editor_background)
            .child(
                v_flex()
                    .h_full()
                    .w_72()
                    .flex_none()
                    .border_r_1()
                    .border_color(colors.border_variant)
                    .child(
                        h_flex()
                            .p_2()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(colors.border_variant)
                                    .child(self.search.clone()),
                            )
                            .child(
                                div().debug_selector(|| "new-material".into()).child(
                                    Button::new("new-material", "New")
                                        .style(ButtonStyle::Filled)
                                        .tooltip(Tooltip::text("Define your own material"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.add(None, window, cx)
                                        })),
                                ),
                            ),
                    )
                    .child(self.render_list(cx)),
            )
            .child(
                v_flex()
                    .id("material-values")
                    .h_full()
                    .flex_1()
                    .min_w_0()
                    .p_6()
                    .gap_4()
                    .overflow_y_scroll()
                    .children(error.map(|error| {
                        h_flex()
                            .items_start()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Warning)
                                    .size(IconSize::Small)
                                    .color(Color::Error),
                            )
                            .child(div().min_w_0().child(Label::new(error).color(Color::Error)))
                    }))
                    .children(shown),
            )
    }
}
