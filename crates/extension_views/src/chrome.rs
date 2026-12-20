use std::sync::Arc;

use collections::HashMap;
use editor::Editor;
use extension_sidecar::protocol::{UiAlign, UiNode, UiTone};
use gpui::{
    AnyElement, App, Entity, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, Window, div, px,
};
use theme::ActiveTheme;
use ui::{Button, ButtonStyle, Tooltip, prelude::*};

/// Callback invoked when a user interacts with a declarative [`UiNode`] control.
pub type UiActionHandler = Arc<dyn Fn(String, Option<String>, &mut Window, &mut App) + Send + Sync>;

/// Maps a semantic [`UiTone`] to the active GPUI theme color.
pub fn tone_color(tone: UiTone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        UiTone::Default => theme.colors().text,
        UiTone::Muted => theme.colors().text_muted,
        UiTone::Accent => theme.colors().text_accent,
        UiTone::Warning => theme.status().warning,
        UiTone::Error => theme.status().error,
        UiTone::Success => theme.status().success,
    }
}

/// Renders a declarative [`UiNode`] tree into native GPUI/Zed UI elements.
pub fn render_ui_node(
    node: &UiNode,
    text_inputs: &HashMap<String, Entity<Editor>>,
    on_action: UiActionHandler,
    cx: &App,
) -> AnyElement {
    match node {
        UiNode::Row {
            children,
            gap,
            align,
        } => {
            let mut row = div().flex().flex_row().gap(px(*gap));
            row = match align {
                UiAlign::Start => row.items_start(),
                UiAlign::Center => row.items_center(),
                UiAlign::End => row.items_end(),
                UiAlign::Stretch => row.items_stretch(),
            };
            for child in children {
                row = row.child(render_ui_node(child, text_inputs, Arc::clone(&on_action), cx));
            }
            row.into_any_element()
        }
        UiNode::Column { children, gap } => {
            let mut col = div().flex().flex_col().gap(px(*gap));
            for child in children {
                col = col.child(render_ui_node(child, text_inputs, Arc::clone(&on_action), cx));
            }
            col.into_any_element()
        }
        UiNode::Label { text, tone } => div()
            .text_xs()
            .text_color(tone_color(*tone, cx))
            .child(text.clone())
            .into_any_element(),
        UiNode::Button {
            id,
            label,
            icon: _,
            tooltip,
            disabled,
        } => {
            let action_id = id.clone();
            let handler = Arc::clone(&on_action);
            let mut button = Button::new(SharedString::from(format!("ext-ui-btn-{id}")), label.clone())
                .style(ButtonStyle::Subtle)
                .disabled(*disabled)
                .on_click(move |_, window, cx| {
                    handler(action_id.clone(), None, window, cx);
                });
            if let Some(tooltip_text) = tooltip.clone() {
                button = button.tooltip(Tooltip::text(tooltip_text));
            }
            button.into_any_element()
        }
        UiNode::TextInput {
            id,
            value,
            placeholder,
        } => {
            if let Some(editor) = text_inputs.get(id) {
                div()
                    .id(SharedString::from(format!("ext-ui-input-{id}")))
                    .px_2()
                    .py_0p5()
                    .min_w(px(140.0))
                    .max_w(px(220.0))
                    .rounded_sm()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .bg(cx.theme().colors().surface_background)
                    .child(editor.clone())
                    .into_any_element()
            } else {
                let action_id = id.clone();
                let current_value = value.clone();
                let handler = Arc::clone(&on_action);
                let display_text = if value.is_empty() {
                    placeholder.clone().unwrap_or_default()
                } else {
                    value.clone()
                };
                let text_color = if value.is_empty() {
                    cx.theme().colors().text_muted
                } else {
                    cx.theme().colors().text
                };
                div()
                    .id(SharedString::from(format!("ext-ui-input-{id}")))
                    .px_2()
                    .py_0p5()
                    .min_w(px(140.0))
                    .max_w(px(220.0))
                    .rounded_sm()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .bg(cx.theme().colors().surface_background)
                    .text_xs()
                    .text_color(text_color)
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        handler(action_id.clone(), Some(current_value.clone()), window, cx);
                    })
                    .child(display_text)
                    .into_any_element()
            }
        }
        UiNode::Spacer => div().flex_1().into_any_element(),
        UiNode::Divider => div()
            .w(px(1.0))
            .h(px(16.0))
            .bg(cx.theme().colors().border_variant)
            .into_any_element(),
        UiNode::Badge { text, tone } => {
            let color = tone_color(*tone, cx);
            div()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .bg(color.opacity(0.15))
                .text_xs()
                .text_color(color)
                .child(text.clone())
                .into_any_element()
        }
    }
}
