//! Colors and metrics copied from the VS Code Claude Code extension
//! (webview/index.css) resolved against VS Code's "Dark Modern" theme.

use gpui::{Hsla, Pixels, px, rgb, rgba};

pub fn input_background() -> Hsla {
    rgb(0x313131).into()
}

pub fn input_border() -> Hsla {
    rgb(0x3c3c3c).into()
}

pub fn tool_background() -> Hsla {
    rgb(0x1f1f1f).into()
}

pub fn timeline_line() -> Hsla {
    rgb(0x2b2b2b).into()
}

pub fn secondary_foreground() -> Hsla {
    rgb(0x9d9d9d).into()
}

pub fn claude_orange() -> Hsla {
    rgb(0xd97757).into()
}

pub fn claude_orange_glow() -> Hsla {
    rgba(0xd977571f).into()
}

pub fn send_button_background() -> Hsla {
    rgb(0xc6613f).into()
}

pub fn send_button_foreground() -> Hsla {
    rgb(0xfaf9f5).into()
}

pub fn dot_success() -> Hsla {
    rgb(0x74c991).into()
}

pub fn dot_failure() -> Hsla {
    rgb(0xc74e39).into()
}

pub fn dot_warning() -> Hsla {
    rgb(0xe1c08d).into()
}

pub const RADIUS_SMALL: Pixels = px(4.);
pub const RADIUS_TOOL: Pixels = px(5.);
pub const RADIUS_MEDIUM: Pixels = px(6.);
pub const RADIUS_LARGE: Pixels = px(8.);

pub const LIST_PADDING_X: Pixels = px(20.);
pub const MESSAGE_PADDING_Y: Pixels = px(8.);
pub const TIMELINE_INDENT: Pixels = px(30.);
pub const TIMELINE_DOT_SIZE: Pixels = px(7.);
pub const TIMELINE_DOT_LEFT: Pixels = px(9.);
pub const TIMELINE_DOT_TOP: Pixels = px(15.);
pub const TIMELINE_LINE_LEFT: Pixels = px(12.);
pub const SEND_BUTTON_SIZE: Pixels = px(26.);
