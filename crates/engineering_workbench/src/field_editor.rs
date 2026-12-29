use editor::{Editor, EditorEvent};
use gpui::{Context, ElementId, Entity, Focusable as _, Stateful, Subscription, Window};
use ui::prelude::*;

/// A value of a panel while a person types a new one.
pub struct FieldEditor {
    /// Which of the values is edited.
    pub index: usize,
    editor: Entity<Editor>,
    _events: Subscription,
}

impl FieldEditor {
    /// Opens with all of the text selected. `commit` runs when the field loses
    /// the focus.
    pub fn open<V: 'static>(
        index: usize,
        text: String,
        window: &mut Window,
        cx: &mut Context<V>,
        commit: fn(&mut V, &mut Context<V>),
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(text, window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor
        });
        window.focus(&editor.focus_handle(cx), cx);
        let events = cx.subscribe(
            &editor,
            move |this, _, event: &EditorEvent, cx| match event {
                EditorEvent::Blurred => commit(this, cx),
                EditorEvent::BufferEdited => cx.notify(),
                _ => {}
            },
        );
        Self {
            index,
            editor,
            _events: events,
        }
    }

    /// Replaces the selected text, as if a person typed.
    pub fn type_over(&self, text: &str, window: &mut Window, cx: &mut App) {
        self.editor
            .update(cx, |editor, cx| editor.insert(text, window, cx));
    }

    pub fn text(&self, cx: &App) -> String {
        self.editor.read(cx).text(cx)
    }

    pub fn render<V: 'static>(
        &self,
        cx: &mut Context<V>,
        commit: fn(&mut V, &mut Context<V>),
        cancel: fn(&mut V, &mut Context<V>),
    ) -> AnyElement {
        div()
            .w_full()
            .px_1()
            .rounded_sm()
            .border_1()
            .border_color(cx.theme().colors().border_focused)
            .on_action(cx.listener(move |this, _: &menu::Confirm, _, cx| commit(this, cx)))
            .on_action(cx.listener(move |this, _: &menu::Cancel, _, cx| cancel(this, cx)))
            .child(self.editor.clone())
            .into_any_element()
    }
}

/// A value that can be edited with a click.
pub fn editable_value(
    id: impl Into<ElementId>,
    value: impl IntoElement,
    cx: &App,
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .min_h_5()
        .px_1()
        .rounded_sm()
        .cursor_text()
        .bg(cx.theme().colors().element_background)
        .hover(|field| field.bg(cx.theme().colors().element_hover))
        .child(value)
}
