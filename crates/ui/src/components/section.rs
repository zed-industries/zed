use gpui::{AnyElement, ClickEvent, Div, ElementId, FontWeight, px, relative};
use smallvec::SmallVec;

use crate::{CommonAnimationExt, StatusTone, prelude::*};

pub fn section_label(text: impl Into<SharedString>) -> Label {
    Label::new(text)
        .size(LabelSize::XSmall)
        .weight(FontWeight::SEMIBOLD)
        .color(Color::Muted)
}

pub fn section_header(text: impl Into<SharedString>, end: Option<AnyElement>) -> Div {
    h_flex()
        .w_full()
        .min_h(px(20.))
        .gap_2()
        .justify_between()
        .child(section_label(text))
        .children(end)
}

/// The boards' navigator footer: a status dot and a subtle line on the left, an action on the
/// right.
pub fn navigator_footer(
    status: Option<StatusTone>,
    text: impl Into<SharedString>,
    action: Option<AnyElement>,
    cx: &App,
) -> Div {
    h_flex()
        .w_full()
        .flex_none()
        .px_3()
        .gap_2()
        .when_some(status, |this, status| this.child(status.dot(cx)))
        .child(
            div().flex_1().min_w_0().child(
                Label::new(text)
                    .size(LabelSize::Custom(rems_from_px(11_f32)))
                    .color(Color::Placeholder)
                    .truncate(),
            ),
        )
        .children(action)
}

pub fn grouped_block(cx: &App) -> Div {
    v_flex()
        .w_full()
        .p_1()
        .gap_px()
        .rounded(px(10.))
        .bg(cx.theme().colors().element_background)
}

pub fn card(cx: &App) -> Div {
    let colors = cx.theme().colors();
    v_flex()
        .w_full()
        .rounded(Radius::Lg.rems())
        .border_1()
        .border_color(colors.border)
        .bg(colors.element_background)
}

/// The Plataforma boards' grouped surface: a [`card`] with their 16 px corners.
pub fn platform_group(cx: &App) -> Div {
    card(cx)
        .rounded(Radius::Xl.rems())
        .border_color(cx.theme().colors().border_variant)
        .overflow_hidden()
}

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// A row of a [`platform_group`]: an icon tile, a label, an optional value and a chevron.
#[derive(IntoElement)]
pub struct GroupedRow {
    id: ElementId,
    icon: IconName,
    label: SharedString,
    value: Option<SharedString>,
    divider: bool,
    on_click: Option<ClickHandler>,
}

impl GroupedRow {
    pub fn new(id: impl Into<ElementId>, icon: IconName, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon,
            label: label.into(),
            value: None,
            divider: false,
            on_click: None,
        }
    }

    pub fn value(mut self, value: impl Into<SharedString>) -> Self {
        self.value = Some(value.into());
        self
    }

    /// Every row but the first draws one, inset past the icon tile.
    pub fn divider(mut self, divider: bool) -> Self {
        self.divider = divider;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for GroupedRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.theme().colors();
        let chevron_color = Color::Custom(Color::Muted.color(cx).opacity(0.4));
        let hover = colors.ghost_element_hover;
        h_flex()
            .id(self.id)
            .relative()
            .w_full()
            .h(px(44.))
            .flex_none()
            .px(px(14.))
            .gap(px(12.))
            .when(self.divider, |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(52.))
                        .right_0()
                        .h_px()
                        .bg(colors.border_variant),
                )
            })
            .child(
                h_flex()
                    .size(px(26.))
                    .flex_none()
                    .justify_center()
                    .rounded(Radius::Md.rems())
                    .bg(colors.element_hover)
                    .child(
                        Icon::new(self.icon)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(self.label)
                        .size(LabelSize::Custom(rems_from_px(13.5_f32)))
                        .weight(FontWeight::MEDIUM)
                        .truncate(),
                ),
            )
            .children(self.value.map(|value| {
                div().min_w_0().max_w(relative(0.6)).child(
                    Label::new(value)
                        .size(LabelSize::Custom(rems_from_px(13_f32)))
                        .color(Color::Muted)
                        .truncate(),
                )
            }))
            .child(
                Icon::new(IconName::ChevronRight)
                    .size(IconSize::Small)
                    .color(chevron_color),
            )
            .when_some(self.on_click, |this, on_click| {
                this.cursor_pointer()
                    .hover(move |this| this.bg(hover))
                    .on_click(on_click)
            })
    }
}

/// An entry of the Plataforma boards' left navigation, with an optional count.
#[derive(IntoElement)]
pub struct NavItem {
    id: ElementId,
    icon: IconName,
    label: SharedString,
    active: bool,
    badge: Option<usize>,
    on_click: Option<ClickHandler>,
}

impl NavItem {
    pub fn new(id: impl Into<ElementId>, icon: IconName, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon,
            label: label.into(),
            active: false,
            badge: None,
            on_click: None,
        }
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn badge(mut self, badge: Option<usize>) -> Self {
        self.badge = badge;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for NavItem {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.theme().colors();
        let accent = Color::Accent.color(cx);
        let icon_color = if self.active {
            Color::Default
        } else {
            Color::Custom(Color::Default.color(cx).opacity(0.65))
        };
        h_flex()
            .id(self.id)
            .w_full()
            .h(px(32.))
            .flex_none()
            .px(px(10.))
            .gap(px(10.))
            .rounded(Radius::Md.rems())
            .cursor_pointer()
            .map(|this| {
                if self.active {
                    this.bg(colors.element_hover)
                } else {
                    this.hover(|this| this.bg(colors.ghost_element_hover))
                }
            })
            .child(Icon::new(self.icon).size(IconSize::Small).color(icon_color))
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(self.label)
                        .size(LabelSize::Custom(rems_from_px(13_f32)))
                        .weight(if self.active {
                            FontWeight::BOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .color(if self.active {
                            Color::Default
                        } else {
                            Color::Muted
                        })
                        .truncate(),
                ),
            )
            .children(self.badge.map(|count| {
                h_flex()
                    .h(px(18.))
                    .min_w(px(18.))
                    .px(px(6.))
                    .flex_none()
                    .justify_center()
                    .rounded_full()
                    .bg(accent.opacity(0.16))
                    .child(
                        Label::new(count.to_string())
                            .size(LabelSize::Custom(rems_from_px(11_f32)))
                            .weight(FontWeight::BOLD)
                            .color(Color::Accent),
                    )
            }))
            .when_some(self.on_click, |this, on_click| this.on_click(on_click))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmptyStateTone {
    #[default]
    Default,
    Error,
}

#[derive(IntoElement)]
pub struct EmptyState {
    icon: IconName,
    title: SharedString,
    description: Option<SharedString>,
    detail: Option<SharedString>,
    tone: EmptyStateTone,
    spinning: bool,
    actions: SmallVec<[AnyElement; 2]>,
}

impl EmptyState {
    pub fn new(icon: IconName, title: impl Into<SharedString>) -> Self {
        Self {
            icon,
            title: title.into(),
            description: None,
            detail: None,
            tone: EmptyStateTone::Default,
            spinning: false,
            actions: SmallVec::new(),
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn tone(mut self, tone: EmptyStateTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn spinning(mut self, spinning: bool) -> Self {
        self.spinning = spinning;
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let is_error = self.tone == EmptyStateTone::Error;
        let error = Color::Error.color(cx);
        let icon = Icon::new(self.icon).color(if is_error {
            Color::Error
        } else {
            Color::Accent
        });
        let icon = if self.spinning {
            icon.with_rotate_animation(2).into_any_element()
        } else {
            icon.into_any_element()
        };
        v_flex()
            .flex_1()
            .w_full()
            .items_center()
            .justify_center()
            .gap_3()
            .map(|this| if is_error { this.px_8() } else { this.px_10() })
            .py_6()
            .child(
                h_flex()
                    .size(px(44.))
                    .flex_none()
                    .justify_center()
                    .rounded(Radius::Lg.rems())
                    .map(|this| {
                        if is_error {
                            this.bg(error.opacity(0.1))
                        } else {
                            this.bg(cx.theme().colors().element_selected)
                        }
                    })
                    .child(icon),
            )
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_center()
                            .child(Label::new(self.title).weight(FontWeight::BOLD)),
                    )
                    .children(self.description.map(|description| {
                        div().text_center().child(
                            Label::new(description)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })),
            )
            .children(self.detail.map(|detail| {
                div()
                    .w_full()
                    .p_2()
                    .rounded(Radius::Md.rems())
                    .border_1()
                    .border_color(error.opacity(0.2))
                    .bg(error.opacity(0.06))
                    .child(
                        Label::new(detail)
                            .size(LabelSize::XSmall)
                            .buffer_font(cx)
                            .color(Color::Muted),
                    )
            }))
            .when(!self.actions.is_empty(), |this| {
                this.child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .pt_1()
                        .children(self.actions),
                )
            })
    }
}
