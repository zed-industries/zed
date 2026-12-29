//! Shows the best controller that the engine finds, next to the one in use.

use std::rc::Rc;

use engineering_workbench::{Chart, LiveCanvas as _, render_chart};
use gpui::{Task, Window};
use serde::Deserialize;
use serde_json::{Value, json};
use ui::prelude::*;

use crate::{OptimiseController, Study, StudyCanvas};

#[derive(Debug, Deserialize)]
pub struct Found {
    rows: Vec<Compared>,
    notes: Vec<SharedString>,
    chart: Chart,
    controller: Value,
    is_unchanged: bool,
}

#[derive(Debug, Deserialize)]
struct Compared {
    name: SharedString,
    before: SharedString,
    after: SharedString,
}

/// A search for the best controller. It starts again when the design changes.
pub struct Search {
    pub(crate) found: Option<Result<Rc<(Found, Rc<Chart>)>, SharedString>>,
    _task: Task<()>,
}

impl<S: Study> StudyCanvas<S> {
    pub(crate) fn toggle_search(
        &mut self,
        _: &OptimiseController,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !S::CAN_OPTIMISE {
            return;
        }
        self.preview = None;
        if self.search.take().is_none() {
            self.start_search(cx);
        }
        cx.notify();
    }

    pub(crate) fn refresh_search(&mut self, cx: &mut Context<Self>) {
        if self.search.is_some() {
            self.start_search(cx);
        }
    }

    fn start_search(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let found = session.update(cx, |session, cx| {
            session.query_as::<Found>("optimise", json!({}), cx)
        });
        let task = cx.spawn(async move |this, cx| {
            let found = found.await;
            let shown = this.update(cx, |this, cx| {
                if let Some(search) = &mut this.search {
                    let found = found.map(|found| {
                        let chart = Rc::new(found.chart.clone());
                        Rc::new((found, chart))
                    });
                    search.found =
                        Some(found.map_err(|error| error.root_cause().to_string().into()));
                    cx.notify();
                }
            });
            if let Err(error) = shown {
                log::debug!("the study closed before the search ended: {error}");
            }
        });
        self.search = Some(Search {
            found: None,
            _task: task,
        });
    }

    pub(crate) fn close_search(&mut self, cx: &mut Context<Self>) {
        if self.search.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn use_found(&mut self, cx: &mut Context<Self>) {
        let search = self.search.take();
        if let Some(Ok(found)) = search.and_then(|search| search.found) {
            let arguments = json!({ "controller": found.0.controller });
            self.change("use_controller", arguments, cx);
        }
        cx.notify();
    }

    pub(crate) fn render_search(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let search = self.search.as_ref()?;
        let mut content = v_flex().w_full().gap_1();
        let mut can_use = false;
        match &search.found {
            None => content = content.child(small("Searching…").color(Color::Muted)),
            Some(Err(problem)) => {
                content = content.child(small(problem.clone()).color(Color::Error));
            }
            Some(Ok(found)) => {
                let (found, chart) = &**found;
                can_use = !found.is_unchanged;
                let cell = |label: Label| div().w_1_4().flex_none().child(label);
                let line = |name: Label, before: Label, after: Label| {
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(name))
                        .child(cell(before))
                        .child(cell(after))
                };
                let muted = |text: &'static str| small(text).color(Color::Muted);
                content = content.child(line(muted(""), muted("Now"), muted("Optimised")));
                for row in &found.rows {
                    let is_same = row.before == row.after;
                    let after = small(row.after.clone());
                    content = content.child(line(
                        small(row.name.clone()).truncate(),
                        small(row.before.clone()),
                        after.when(!is_same, |after| after.color(Color::Accent)),
                    ));
                }
                let chart = render_chart(usize::MAX, chart.clone(), None, None, |_, _| {}, cx);
                content = content.child(div().w_full().h(px(150.)).child(chart));
                for note in &found.notes {
                    content = content.child(small(note.clone()).color(Color::Muted));
                }
            }
        }
        let note = "Looks for the best controller that keeps the limits under Goals in the side panel. Nothing changes until you use it.";
        let card = v_flex()
            .debug_selector(|| "optimise-card".into())
            .w(px(420.))
            .p_3()
            .gap_2()
            .occlude()
            .elevation_3(cx)
            .child(Headline::new("Optimise Controller").size(HeadlineSize::Small))
            .child(small(note).color(Color::Muted))
            .child(
                v_flex()
                    .id("optimise-result")
                    .w_full()
                    .max_h(px(460.))
                    .overflow_y_scroll()
                    .child(content),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-optimise", "Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.close_search(cx))),
                    )
                    .child(
                        Button::new("use-optimised", "Use This Controller")
                            .style(ButtonStyle::Filled)
                            .disabled(!can_use)
                            .on_click(cx.listener(|this, _, _, cx| this.use_found(cx))),
                    ),
            );
        Some(card.into_any_element())
    }
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}
