use std::{rc::Rc, sync::Arc};

use anyhow::Result;
use gpui::{App, Context, DismissEvent, Entity, SharedString, Task, Window};
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};

const WIDTH: f32 = 30.;
const HEIGHT: f32 = 24.;

/// Something to choose from the results of a search.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchChoice {
    pub id: SharedString,
    pub label: SharedString,
    pub detail: SharedString,
}

type Search = Rc<dyn Fn(String, &mut App) -> Task<Result<Vec<SearchChoice>>>>;
type Choose = Rc<dyn Fn(SearchChoice, &mut Window, &mut App)>;

/// A list that the engine searches while a person types.
pub type SearchPicker = Picker<SearchDelegate>;

pub struct SearchDelegate {
    placeholder: Arc<str>,
    search: Search,
    choose: Choose,
    choices: Vec<SearchChoice>,
    selected: usize,
    status: SharedString,
}

pub fn search_picker(
    placeholder: &'static str,
    search: impl Fn(String, &mut App) -> Task<Result<Vec<SearchChoice>>> + 'static,
    choose: impl Fn(SearchChoice, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SearchPicker> {
    let delegate = SearchDelegate {
        placeholder: placeholder.into(),
        search: Rc::new(search),
        choose: Rc::new(choose),
        choices: Vec::new(),
        selected: 0,
        status: "Searching…".into(),
    };
    cx.new(|cx| {
        Picker::uniform_list(delegate, window, cx)
            .initial_width(rems(WIDTH))
            .max_height(rems(HEIGHT))
            .popover()
    })
}

impl SearchDelegate {
    pub fn selected_choice(&self) -> Option<&SearchChoice> {
        self.choices.get(self.selected)
    }
}

impl PickerDelegate for SearchDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "engineering search"
    }

    fn match_count(&self) -> usize {
        self.choices.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected = index;
        cx.notify();
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        self.placeholder.clone()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(self.status.clone())
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.status = "Searching…".into();
        let found = (self.search)(query, cx);
        cx.spawn_in(window, async move |picker, cx| {
            let found = found.await;
            let shown = picker.update(cx, |picker, cx| {
                let delegate = &mut picker.delegate;
                delegate.selected = 0;
                (delegate.choices, delegate.status) = match found {
                    Ok(choices) => (choices, "No matches".into()),
                    Err(error) => (Vec::new(), format!("{error:#}").into()),
                };
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the search closed before its results came: {error}");
            }
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(choice) = self.choices.get(self.selected).cloned() else {
            return;
        };
        let choose = self.choose.clone();
        // The canvas that opened the search closes it, which must not happen
        // while the search is being updated.
        window.defer(cx, move |window, cx| choose(choice, window, cx));
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        index: usize,
        is_selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let choice = self.choices.get(index)?;
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(is_selected)
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .child(Label::new(choice.label.clone()).truncate())
                        .child(
                            Label::new(choice.detail.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                ),
        )
    }
}
