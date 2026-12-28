//! The lengths and angles that are written on a mechanism, and the field in which
//! a person types a length there.

use engineering_workbench::{FieldEditor, LiveCanvas as _, Viewport};
use gpui::{KeyDownEvent, MouseButton, Pixels, Point, Window};
use serde_json::json;
use ui::prelude::*;

use crate::{MechanismCanvas, frame::Frame};

const LABEL_WIDTH: Pixels = px(110.);
const LABEL_HEIGHT: Pixels = px(24.);

/// A length that a person types on the canvas.
pub(crate) struct TypedLength {
    editor: FieldEditor,
    /// The link and the text before, if the person clicked a length. Otherwise
    /// it is for what is being drawn, or for the selected link.
    side: Option<(u32, SharedString)>,
}

/// Puts an item with its middle at a place of the canvas.
fn centered(at: Point<Pixels>, item: impl IntoElement) -> Div {
    h_flex()
        .absolute()
        .left(at.x - LABEL_WIDTH / 2.)
        .top(at.y - LABEL_HEIGHT / 2.)
        .w(LABEL_WIDTH)
        .h(LABEL_HEIGHT)
        .justify_center()
        .child(item)
}

fn label(text: SharedString, color: Color, cx: &App) -> Div {
    div()
        .px_1()
        .rounded_sm()
        .bg(cx.theme().colors().editor_background.opacity(0.8))
        .child(Label::new(text).size(LabelSize::Small).color(color))
}

impl MechanismCanvas {
    pub(crate) fn render_labels(
        &mut self,
        frame: &Frame,
        viewport: Viewport,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        let canvas = self.live().bounds.size;
        let lengths = frame.length_labels(viewport, canvas);
        let drawn = frame.drawn_label(viewport, canvas);
        let mut labels = Vec::new();

        let typed_at = self.typed_length.as_ref().and_then(|typed| {
            let is_edited = |link: u32, row: usize| match &typed.side {
                Some((edited, _)) => *edited == link && typed.editor.index == row,
                None => frame.selected == [link],
            };
            let of_link = || {
                let length = lengths.iter().find(|side| is_edited(side.link, side.row));
                length.map(|length| length.at).or_else(|| {
                    // The link is too short for a text, but can still be typed.
                    let link = frame.links.iter().find(|link| {
                        link.lengths.iter().any(|side| is_edited(link.id, side.row))
                    })?;
                    frame.place_of(*link.joints.first()?, viewport, canvas)
                })
            };
            match (&typed.side, &drawn) {
                (None, Some((_, at))) => Some(*at),
                _ => of_link(),
            }
        });
        if typed_at.is_none() {
            self.typed_length = None;
        }

        if self.shows_angles {
            for angle in frame.angles(viewport.scale()) {
                let text = label(angle.text(), Color::Muted, cx);
                labels.push(centered(angle.label_at(viewport, canvas), text));
            }
        }
        if self.shows_lengths {
            let can_edit = matches!(frame.tool.as_deref(), None | Some("link"));
            for length in lengths.into_iter().filter(|it| Some(it.at) != typed_at) {
                let (link, row, text) = (length.link, length.row, length.text);
                let mut shown = label(text.clone(), Color::Default, cx)
                    .debug_selector(|| format!("length-{link}-{row}"));
                if can_edit {
                    shown = shown
                        .cursor_text()
                        .hover(|style| style.bg(cx.theme().colors().element_hover))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.edit_length(link, row, &text, window, cx);
                            }),
                        );
                }
                labels.push(centered(length.at, shown));
            }
            if let Some((text, at)) = drawn.filter(|_| typed_at.is_none()) {
                labels.push(centered(at, label(text, Color::Accent, cx)));
            }
        }
        if let (Some(typed), Some(at)) = (&self.typed_length, typed_at) {
            let field = typed
                .editor
                .render(cx, Self::enter_length, Self::cancel_length);
            let field = div()
                .w_full()
                .bg(cx.theme().colors().editor_background)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(field);
            labels.push(centered(at, field));
        }
        labels
    }

    fn edit_length(
        &mut self,
        link: u32,
        row: usize,
        text: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_length(cx);
        self.typed_length = Some(TypedLength {
            editor: FieldEditor::open(row, text.to_string(), window, cx, Self::commit_length),
            side: Some((link, text.clone())),
        });
        cx.notify();
    }

    /// A digit starts a length for what is being drawn, or for the selected link.
    pub(crate) fn handle_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(text) = event.keystroke.key_char.as_deref() else {
            return;
        };
        let modifiers = event.keystroke.modifiers;
        let is_number = text
            .chars()
            .all(|letter| letter.is_ascii_digit() || letter == '.');
        let has_target = self.live().frame.as_ref().is_some_and(|frame| {
            let is_selected = |link: u32| frame.selected == [link];
            frame.drawn.is_some() || frame.links.iter().any(|link| is_selected(link.id))
        });
        if !is_number
            || !has_target
            || modifiers.platform
            || modifiers.control
            || modifiers.alt
            || !self.focus_handle.is_focused(window)
        {
            return;
        }
        let editor = FieldEditor::open(0, String::new(), window, cx, Self::commit_length);
        editor.type_over(text, window, cx);
        self.typed_length = Some(TypedLength { editor, side: None });
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn commit_length(&mut self, cx: &mut Context<Self>) {
        let Some(typed) = self.typed_length.take() else {
            return;
        };
        let text = typed.editor.text(cx);
        match typed.side {
            Some((_, before)) if text == *before => {}
            Some((link, _)) => {
                let row = typed.editor.index;
                let arguments = json!({ "part": link, "row": row, "text": text });
                self.change("set_value", arguments, cx);
            }
            None if text.trim().is_empty() => {}
            None => self.change("set_typed_length", json!({ "text": text }), cx),
        }
        cx.notify();
    }

    fn enter_length(&mut self, cx: &mut Context<Self>) {
        self.commit_length(cx);
        self.wants_focus = true;
    }

    fn cancel_length(&mut self, cx: &mut Context<Self>) {
        self.typed_length = None;
        self.wants_focus = true;
        cx.notify();
    }
}
