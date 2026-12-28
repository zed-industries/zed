//! The canvas of a simulator that goes on while a person looks at it: its
//! frames, and the values, sliders, and scopes that every simulator has.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use engineering_engine::EngineSession;
use gpui::{Bounds, Entity, Pixels, Task, Window};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use ui::{Checkbox, ContextMenu, PopoverMenu, ToggleState, Tooltip, prelude::*};

use crate::{
    Design, FieldEditor, SliderMove, editable_value,
    scope::{SCOPE_HEIGHT, Scope, ScopeCursor},
    slider,
};

/// The simulator catches up with the time between two frames. After a pause,
/// such as while the tab was hidden, it goes on from where it was instead.
const LONGEST_STEP: Duration = Duration::from_millis(100);

/// What a simulator shows at one moment.
pub trait LiveFrame: DeserializeOwned + Send + 'static {
    fn revision(&self) -> u64;
    fn is_running(&self) -> bool;
    /// The selected part, if it is the only one.
    fn part(&self) -> Option<&Part>;
    /// A part whose values are shown, by its index.
    fn part_at(&self, index: usize) -> Option<&Part> {
        self.part().filter(|part| part.index == index)
    }
    fn scopes(&self) -> &[Scope];
    fn sliders(&self) -> &[ValueSlider];
}

#[derive(Clone, Debug, Deserialize)]
pub struct Part {
    pub index: usize,
    pub name: SharedString,
    pub readings: Vec<SharedString>,
    pub values: Vec<PartValue>,
    #[serde(default)]
    pub can_scope: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PartValue {
    pub row: usize,
    pub name: SharedString,
    #[serde(flatten)]
    pub kind: ValueKind,
    pub can_slide: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValueKind {
    Text {
        text: SharedString,
    },
    Switch {
        is_on: bool,
    },
    Choice {
        choices: Vec<SharedString>,
        chosen: i32,
    },
}

/// A value that a person moves between two limits.
#[derive(Clone, Debug, Deserialize)]
pub struct ValueSlider {
    pub title: SharedString,
    pub text: SharedString,
    pub position: f32,
}

/// A move of a slider that waits until the simulator has made the last one.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Slide {
    index: usize,
    position: f32,
    is_first: bool,
}

/// What every canvas of a simulator keeps.
pub struct Live<F> {
    pub design: Entity<Design>,
    pub frame: Option<Arc<F>>,
    pub bounds: Bounds<Pixels>,
    /// The part and the row of the value that a person types.
    pub editing: Option<(usize, FieldEditor)>,
    pub(crate) scope_cursor: Option<ScopeCursor>,
    last_frame_at: Option<Instant>,
    /// The frame that the simulator works on. It gets one request at a time,
    /// so that it cannot fall behind.
    frame_request: Option<Task<()>>,
    /// Set after a frame failed, so that it is not asked for again and again.
    has_failed: bool,
    /// Whether a command ended that the frame on its way may not show yet.
    is_stale: bool,
    is_refreshing: bool,
    is_sliding: bool,
    next_slide: Option<Slide>,
}

impl<F: LiveFrame> Live<F> {
    pub fn new(design: Entity<Design>) -> Self {
        Self {
            design,
            frame: None,
            bounds: Bounds::default(),
            editing: None,
            scope_cursor: None,
            last_frame_at: None,
            frame_request: None,
            has_failed: false,
            is_stale: false,
            is_refreshing: false,
            is_sliding: false,
            next_slide: None,
        }
    }

    /// Forgets what a process was asked for that is gone now.
    pub fn forget_requests(&mut self) {
        self.frame_request = None;
        self.has_failed = false;
        self.is_stale = false;
        self.is_sliding = false;
        self.next_slide = None;
        self.editing = None;
    }

    pub fn is_running(&self) -> bool {
        self.frame.as_ref().is_some_and(|frame| frame.is_running())
    }

    /// Asks for frames again after one failed.
    pub fn retry(&mut self) {
        self.has_failed = false;
    }
}

/// A canvas that shows a running simulation. The engine has to know the
/// commands `frame`, `state`, `set_value`, `add_slider`, `remove_slider`,
/// `slide`, `scale_scope`, and `remove_scope`.
pub trait LiveCanvas: Sized + 'static {
    type Frame: LiveFrame;

    fn live(&self) -> &Live<Self::Frame>;
    fn live_mut(&mut self) -> &mut Live<Self::Frame>;

    /// What a frame needs to know besides the time and the size of the scopes.
    /// This takes the inputs that wait.
    fn frame_arguments(&mut self, cx: &mut Context<Self>) -> Map<String, Value>;

    /// Whether inputs wait for the next frame.
    fn has_inputs(&self) -> bool;

    fn session(&self, cx: &App) -> Option<Entity<EngineSession>> {
        let design = self.live().design.read(cx);
        design.session().filter(|_| design.is_ready(cx)).cloned()
    }

    /// Notes where the canvas is, and keeps a simulation going that runs. A
    /// tab that is hidden is not painted, so its simulation waits.
    fn prepare_paint(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        let live = self.live_mut();
        let is_resized = live.bounds.size != bounds.size;
        live.bounds = bounds;
        if is_resized || live.is_running() {
            self.request_frame(cx);
        }
    }

    /// Asks for a frame that shows everything that happened until now, even if
    /// one is on its way or the last one failed.
    fn refresh_frame(&mut self, cx: &mut Context<Self>) {
        let live = self.live_mut();
        live.has_failed = false;
        live.is_stale = true;
        self.request_frame(cx);
    }

    /// Lets the simulator go on and asks what it shows then.
    fn request_frame(&mut self, cx: &mut Context<Self>) {
        let live = self.live();
        let size = live.bounds.size.map(f32::from);
        if live.frame_request.is_some() || live.has_failed || size.width <= 0. || size.height <= 0.
        {
            return;
        }
        let Some(session) = self.session(cx) else {
            return;
        };
        let mut request = self.frame_arguments(cx);
        let live = self.live_mut();
        live.is_stale = false;
        let now = Instant::now();
        let elapsed = live
            .last_frame_at
            .replace(now)
            .map_or(Duration::ZERO, |last| (now - last).min(LONGEST_STEP));
        let scope_count = live.frame.as_ref().map_or(1, |frame| frame.scopes().len());
        let scope_width = (size.width / scope_count.max(1) as f32) as i32;
        let scope_size = json!([scope_width, f32::from(SCOPE_HEIGHT) as i32]);
        request.insert("elapsed".into(), json!(elapsed.as_secs_f64() * 1e3));
        request.insert("scope_size".into(), scope_size);
        let frame = session.update(cx, |session, cx| {
            session.query_as::<Self::Frame>("frame", Value::Object(request), cx)
        });
        self.live_mut().frame_request = Some(cx.spawn(async move |this, cx| {
            let frame = frame.await;
            let shown = this.update(cx, |this, cx| {
                this.live_mut().frame_request = None;
                match frame {
                    Ok(frame) => this.show_frame(frame, cx),
                    Err(error) => {
                        this.live_mut().has_failed = true;
                        if this.live().design.read(cx).is_ready(cx) {
                            this.show_error(&error, cx);
                        }
                    }
                }
            });
            if let Err(error) = shown {
                log::debug!("the simulation closed before it was drawn: {error}");
            }
        }));
    }

    fn show_frame(&mut self, frame: Self::Frame, cx: &mut Context<Self>) {
        let live = self.live();
        let is_other_count = live
            .frame
            .as_ref()
            .is_none_or(|last| last.scopes().len() != frame.scopes().len());
        let is_edited_part_shown = live
            .editing
            .as_ref()
            .is_none_or(|(part, _)| frame.part_at(*part).is_some());
        if !is_edited_part_shown {
            self.live_mut().editing = None;
        }
        self.refresh_state(frame.revision(), cx);
        self.live_mut().frame = Some(Arc::new(frame));
        // The scopes share the width, so they have to be laid out again.
        if self.has_inputs() || is_other_count || self.live().is_stale {
            self.request_frame(cx);
        }
        cx.notify();
    }

    /// Drawing changes the design without a command, so the session has to be
    /// told to look at what can be undone and saved.
    fn refresh_state(&mut self, revision: u64, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        if self.live_mut().is_refreshing || session.read(cx).state().revision == revision {
            return;
        }
        self.live_mut().is_refreshing = true;
        let refreshed = session.update(cx, |session, cx| session.run("state", json!({}), cx));
        cx.spawn(async move |this, cx| {
            let refreshed = refreshed.await;
            let shown = this.update(cx, |this, cx| {
                this.live_mut().is_refreshing = false;
                if let Err(error) = refreshed {
                    this.show_error(&error, cx);
                }
            });
            if let Err(error) = shown {
                log::debug!("the simulation closed before its state was read: {error}");
            }
        })
        .detach();
    }

    fn show_error(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.live()
            .design
            .update(cx, |design, cx| design.show_error(error, cx));
    }

    /// Sends a command that does not change the design, then shows the result.
    fn send(&mut self, command: &'static str, arguments: Value, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let sent = session.update(cx, |session, cx| session.query(command, arguments, cx));
        cx.spawn(async move |this, cx| {
            let sent = sent.await;
            let shown = this.update(cx, |this, cx| {
                if let Err(error) = sent {
                    this.show_error(&error.context(command), cx);
                }
                this.refresh_frame(cx);
            });
            if let Err(error) = shown {
                log::debug!("the simulation closed before {command} ended: {error}");
            }
        })
        .detach();
    }

    /// Runs a command that changes the design. The view asks for a new scene
    /// after it, which brings a new frame.
    fn change(&mut self, command: &str, arguments: Value, cx: &mut Context<Self>) {
        self.live()
            .design
            .update(cx, |design, cx| design.change(command, arguments, cx))
            .detach();
    }

    fn slide(&mut self, index: usize, position: f32, is_first: bool, cx: &mut Context<Self>) {
        // The start of a drag makes the step to undo, so it must not be lost
        // when a later move replaces one that waits.
        let is_first = is_first
            || self
                .live_mut()
                .next_slide
                .is_some_and(|slide| slide.is_first);
        self.live_mut().next_slide = Some(Slide {
            index,
            position,
            is_first,
        });
        self.send_slide(cx);
    }

    fn send_slide(&mut self, cx: &mut Context<Self>) {
        if self.live_mut().is_sliding {
            return;
        }
        let Some(slide) = self.live_mut().next_slide.take() else {
            return;
        };
        self.live_mut().is_sliding = true;
        let arguments = json!({
            "index": slide.index,
            "position": slide.position,
            "is_first": slide.is_first,
        });
        let slid = self
            .live()
            .design
            .update(cx, |design, cx| design.change("slide", arguments, cx));
        cx.spawn(async move |this, cx| {
            slid.await;
            let next = this.update(cx, |this, cx| {
                this.live_mut().is_sliding = false;
                this.send_slide(cx);
            });
            if let Err(error) = next {
                log::debug!("the simulation closed while a slider moved: {error}");
            }
        })
        .detach();
    }

    /// The sliders with a title above them, if there are any.
    fn render_sliders(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let frame = self.live().frame.clone();
        let frame = frame.filter(|frame| !frame.sliders().is_empty())?;
        let mut rows = v_flex()
            .w_full()
            .gap_2()
            .child(ui::Divider::horizontal())
            .child(Label::new("Sliders"));
        for (index, shown) in frame.sliders().iter().enumerate() {
            let remove = IconButton::new(("remove-slider", index), IconName::Close)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text("Remove Slider"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change("remove_slider", json!({ "index": index }), cx)
                }));
            let this = cx.weak_entity();
            let on_move = move |SliderMove { position, is_first }: SliderMove,
                                _: &mut Window,
                                cx: &mut App| {
                let slid = this.update(cx, |this, cx| this.slide(index, position, is_first, cx));
                if let Err(error) = slid {
                    log::debug!("the simulation closed while a slider moved: {error}");
                }
            };
            rows = rows.child(
                v_flex()
                    .w_full()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(small(shown.title.clone()).truncate()),
                            )
                            .child(small(shown.text.clone()))
                            .child(remove),
                    )
                    .child(
                        div()
                            .debug_selector(|| format!("slider-{index}"))
                            .w_full()
                            .child(slider(("slider", index), shown.position, on_move, cx)),
                    ),
            );
        }
        Some(rows.into_any_element())
    }

    /// The name, the values, and the readings of the selected part.
    fn render_part(&self, part: &Part, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = v_flex()
            .w_full()
            .gap_1()
            .child(Label::new(part.name.clone()));
        for value in &part.values {
            rows = rows.child(self.render_value(part.index, value, cx));
        }
        rows.child(readings(part.readings.iter().cloned()))
            .into_any_element()
    }

    fn render_value(&self, part: usize, value: &PartValue, cx: &mut Context<Self>) -> AnyElement {
        let row = value.row;
        let editing = self
            .live()
            .editing
            .as_ref()
            .filter(|(edited, editor)| *edited == part && editor.index == row);
        let shown = match (&value.kind, editing) {
            (ValueKind::Text { .. }, Some((_, editor))) => {
                editor.render(cx, Self::commit_value, Self::cancel_value)
            }
            (ValueKind::Text { text }, None) => {
                let text = text.clone();
                editable_value(("part-value", row), small(text.clone()), cx)
                    .debug_selector(|| format!("part-{part}-value-{row}"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.edit_value(part, row, &text, window, cx)
                    }))
                    .into_any_element()
            }
            (ValueKind::Switch { is_on }, _) => {
                let is_on = *is_on;
                Checkbox::new(("part-switch", row), ToggleState::from(is_on))
                    .on_click(cx.listener(move |this, _: &ToggleState, _, cx| {
                        this.set_value(part, row, if is_on { "0" } else { "1" }, cx)
                    }))
                    .into_any_element()
            }
            (ValueKind::Choice { choices, chosen }, _) => {
                self.render_choice(part, row, choices.clone(), *chosen, cx)
            }
        };
        let add_slider = value.can_slide.then(|| {
            IconButton::new(("add-slider", row), IconName::Slider)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text("Add Slider"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change("add_slider", json!({ "part": part, "row": row }), cx)
                }))
        });
        h_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .w_1_2()
                    .min_w_0()
                    .child(small(value.name.clone()).truncate()),
            )
            .child(div().flex_1().min_w_0().child(shown))
            .children(add_slider)
            .into_any_element()
    }

    fn render_choice(
        &self,
        part: usize,
        row: usize,
        choices: Vec<SharedString>,
        chosen: i32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = usize::try_from(chosen)
            .ok()
            .and_then(|chosen| choices.get(chosen).cloned())
            .unwrap_or_default();
        let this = cx.weak_entity();
        PopoverMenu::new(("part-choice", row))
            .trigger(
                Button::new(("part-choice-button", row), title)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let (this, choices) = (this.clone(), choices.clone());
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let choices = choices.into_iter().enumerate();
                    choices.fold(menu, |menu, (index, choice)| {
                        let this = this.clone();
                        menu.entry(choice, None, move |_, cx| {
                            let set = this.update(cx, |this, cx| {
                                this.set_value(part, row, &index.to_string(), cx)
                            });
                            if let Err(error) = set {
                                log::debug!("the simulation closed before the choice: {error}");
                            }
                        })
                    })
                }))
            })
            .into_any_element()
    }

    fn set_value(&mut self, part: usize, row: usize, text: &str, cx: &mut Context<Self>) {
        let arguments = json!({ "part": part, "row": row, "text": text });
        self.change("set_value", arguments, cx);
    }

    fn edit_value(
        &mut self,
        part: usize,
        row: usize,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_value(cx);
        let editor = FieldEditor::open(row, text.to_owned(), window, cx, Self::commit_value);
        self.live_mut().editing = Some((part, editor));
        cx.notify();
    }

    fn commit_value(&mut self, cx: &mut Context<Self>) {
        let Some((part, editor)) = self.live_mut().editing.take() else {
            return;
        };
        let text = editor.text(cx);
        let is_changed = self.live().frame.as_ref().is_some_and(|frame| {
            let value = frame
                .part_at(part)
                .and_then(|shown| shown.values.iter().find(|value| value.row == editor.index));
            value.is_some_and(
                |value| matches!(&value.kind, ValueKind::Text { text: old } if *old != text),
            )
        });
        if is_changed {
            self.set_value(part, editor.index, &text, cx);
        }
        cx.notify();
    }

    fn cancel_value(&mut self, cx: &mut Context<Self>) {
        self.live_mut().editing = None;
        cx.notify();
    }
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}

/// Lines that tell what a part does at the moment.
pub fn readings(lines: impl Iterator<Item = SharedString>) -> impl IntoElement {
    v_flex()
        .w_full()
        .children(lines.map(|line| small(line).color(Color::Muted)))
}
