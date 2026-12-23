use gpui::{AnyElement, App, Entity, FontWeight, Window};
use ui::{Label, h_flex, prelude::*, v_flex};

use crate::outputs::plain::TerminalOutput;

/// Userspace error from the kernel
#[derive(Clone)]
pub struct ErrorView {
    pub ename: String,
    pub evalue: String,
    pub traceback: Entity<TerminalOutput>,
}

impl ErrorView {
    /// How much wider this is than its traceback, from the padding and border around it.
    pub fn extra_width(window: &Window) -> Pixels {
        Self::padding(window) * 2. + window.pixel_snap(px(1.))
    }

    fn padding(window: &Window) -> Pixels {
        window.pixel_snap(window.line_height() / 2.)
    }

    pub fn render(&self, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        let theme = cx.theme();

        let padding = Self::padding(window);

        Some(
            v_flex()
                .gap_3()
                .child(
                    h_flex()
                        .font_buffer(cx)
                        .child(
                            Label::new(format!("{}: ", self.ename))
                                .color(Color::Error)
                                .weight(FontWeight::BOLD),
                        )
                        .child(Label::new(self.evalue.clone()).weight(FontWeight::BOLD)),
                )
                .child(
                    div()
                        .w_full()
                        .px(padding)
                        .py(padding)
                        .border_l_1()
                        .border_color(theme.status().error_border)
                        .child(self.traceback.clone()),
                )
                .into_any_element(),
        )
    }
}
