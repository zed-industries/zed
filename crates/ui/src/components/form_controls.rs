//! The form controls of the Asylum boards. `ButtonStyle::Filled` is a neutral gray in the
//! Polar theme and a toggled `Button` only tints its label, so screens that follow the boards
//! use these instead.

use crate::{CommonAnimationExt, Divider, DividerColor, KeyBinding, KeyBindingStyle, prelude::*};
use gpui::{BoxShadow, Div, FontWeight, Hsla, Pixels, Stateful, hsla, px};

pub fn focus_ring(cx: &App) -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(
            px(0.),
            px(0.),
            cx.theme().colors().border_focused.opacity(0.25),
        )
        .spread_radius(px(3.)),
    ]
}

fn raised_shadow() -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(1.), hsla(0., 0., 0., 0.5)).blur_radius(px(2.)),
        BoxShadow::new(px(0.), px(1.), hsla(0., 0., 1., 0.12)).inset(),
    ]
}

/// A form's main action, filled with the theme's strong accent as in the boards. The `Filled`
/// button style is a neutral gray in the Polar theme, so it can't say "this is the next step".
pub fn primary_button(
    id: impl Into<gpui::ElementId>,
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    key_binding: Option<KeyBinding>,
    cx: &App,
) -> Stateful<Div> {
    let fill = cx.theme().colors().border_focused;
    h_flex()
        .id(id)
        .h(px(30.))
        .px_3()
        .gap_1p5()
        .flex_none()
        .rounded(Radius::Sm.rems())
        .cursor_pointer()
        .bg(fill)
        .shadow(raised_shadow())
        .hover(move |this| this.bg(fill.opacity(0.85)))
        .children(icon.map(|icon| {
            Icon::new(icon)
                .size(IconSize::XSmall)
                .color(Color::Custom(gpui::white()))
        }))
        .child(
            Label::new(label)
                .size(LabelSize::Small)
                .weight(FontWeight::SEMIBOLD)
                .color(Color::Custom(gpui::white())),
        )
        .children(key_binding.map(|binding| binding.size(rems_from_px(12_f32))))
}

/// The bordered companion of [`primary_button`], e.g. Cancelar.
pub fn secondary_button(
    id: impl Into<gpui::ElementId>,
    icon: Option<(IconName, Color)>,
    label: impl Into<SharedString>,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    h_flex()
        .id(id)
        .h(px(30.))
        .px_3()
        .gap_1p5()
        .flex_none()
        .rounded(Radius::Sm.rems())
        .border_1()
        .border_color(colors.border_selected)
        .bg(colors.element_background)
        .when(enabled, |this| {
            this.cursor_pointer()
                .hover(|this| this.bg(colors.element_hover))
        })
        .children(icon.map(|(icon, color)| Icon::new(icon).size(IconSize::XSmall).color(color)))
        .child(Label::new(label).size(LabelSize::Small).color(if enabled {
            Color::Default
        } else {
            Color::Muted
        }))
}

/// The look of a [`platform_button`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformButtonKind {
    Primary,
    Secondary,
    Ghost,
}

/// The Plataforma boards' 32 px button. It lives beside [`primary_button`] rather than replacing
/// it because the 30 px accent button stays in Código mode.
pub fn platform_button(
    id: impl Into<gpui::ElementId>,
    kind: PlatformButtonKind,
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let (fill, border, text, weight) = match kind {
        PlatformButtonKind::Primary => (
            Some(colors.text),
            None,
            colors.editor_background,
            FontWeight::SEMIBOLD,
        ),
        PlatformButtonKind::Secondary => (
            Some(colors.element_hover),
            Some(colors.border_variant),
            colors.text,
            FontWeight::MEDIUM,
        ),
        PlatformButtonKind::Ghost => (None, None, colors.text, FontWeight::MEDIUM),
    };
    let hover = colors.element_hover;
    h_flex()
        .id(id)
        .h(px(32.))
        .px(px(14.))
        .gap(px(6.))
        .flex_none()
        .rounded(px(10.))
        .cursor_pointer()
        .when_some(border, |this, border| this.border_1().border_color(border))
        .map(|this| match fill {
            Some(fill) => this
                .bg(fill)
                .when(kind == PlatformButtonKind::Primary, |this| {
                    this.shadow(raised_shadow())
                })
                .hover(move |this| this.bg(fill.opacity(0.85))),
            None => this.hover(move |this| this.bg(hover)),
        })
        .children(icon.map(|icon| {
            Icon::new(icon)
                .size(IconSize::Small)
                .color(Color::Custom(text))
        }))
        .child(
            Label::new(label)
                .size(LabelSize::Custom(rems_from_px(13_f32)))
                .weight(weight)
                .color(Color::Custom(text))
                .single_line(),
        )
}

/// The Plataforma boards' 36 px round light button, e.g. the composer's send.
pub fn round_icon_button(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let fill = colors.text;
    div()
        .id(id)
        .flex()
        .flex_none()
        .size(px(36.))
        .items_center()
        .justify_center()
        .rounded_full()
        .cursor_pointer()
        .bg(fill)
        .shadow(raised_shadow())
        .hover(move |this| this.bg(fill.opacity(0.85)))
        .child(
            Icon::new(icon)
                .size(IconSize::Small)
                .color(Color::Custom(colors.editor_background)),
        )
}

/// The Plataforma boards' composer shell; the caller puts the editor inside, as with
/// [`text_field`].
pub fn composer_surface(focused: bool, cx: &App) -> Div {
    let colors = cx.theme().colors();
    h_flex()
        .w_full()
        .h(px(56.))
        .pl(px(18.))
        .pr(px(10.))
        .gap(px(10.))
        .rounded(px(22.))
        .border_1()
        .border_color(if focused {
            colors.border_focused
        } else {
            colors.border_variant
        })
        .bg(colors.element_background)
        .when(focused, |this| this.shadow(focus_ring(cx)))
}

/// The Plataforma boards' page tab, e.g. "Quando rodar 2": muted until chosen, then underlined
/// in the text color.
pub fn page_tab(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    count: Option<SharedString>,
    selected: bool,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let hover_border = colors.border_variant;
    h_flex()
        .id(id)
        .h(px(36.))
        .flex_none()
        .gap(px(6.))
        .border_b_2()
        .border_color(if selected {
            colors.text
        } else {
            gpui::transparent_black()
        })
        .when(!selected, |this| {
            this.cursor_pointer()
                .hover(move |this| this.border_color(hover_border))
        })
        .child(
            Label::new(label)
                .size(LabelSize::Custom(rems_from_px(13_f32)))
                .weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .color(if selected {
                    Color::Default
                } else {
                    Color::Muted
                })
                .single_line(),
        )
        .children(count.map(|count| {
            Label::new(count)
                .size(LabelSize::XSmall)
                .color(Color::Placeholder)
        }))
}

/// The boards' bordered choice in a row of starting points (a template, "Em branco"); the chosen
/// one is filled.
pub fn choice_chip(
    id: impl Into<gpui::ElementId>,
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    selected: bool,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    h_flex()
        .id(id)
        .h(px(32.))
        .pl(px(10.))
        .pr_3()
        .gap_1p5()
        .flex_none()
        .rounded(px(8.))
        .border_1()
        .map(|this| {
            if selected {
                this.bg(colors.element_selected)
                    .border_color(colors.border_selected)
            } else {
                this.border_color(colors.border)
            }
        })
        .when(enabled && !selected, |this| {
            this.cursor_pointer()
                .hover(|this| this.bg(colors.element_hover))
        })
        .when(!enabled, |this| this.opacity(0.5))
        .children(icon.map(|icon| {
            Icon::new(icon).size(IconSize::Small).color(if selected {
                Color::Default
            } else {
                Color::Muted
            })
        }))
        .child(
            Label::new(label)
                .size(LabelSize::Small)
                .weight(FontWeight::MEDIUM)
                .color(if selected {
                    Color::Default
                } else {
                    Color::Muted
                }),
        )
}

/// The boards' stacked choice card for a starting point: an icon tile, a title and a
/// description. The `recommended` one gets an accent border and a badge with that label.
pub fn choice_card(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    recommended: Option<SharedString>,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    choice_card_with_body(id, icon, title, description, recommended, None, enabled, cx)
}

/// A [`choice_card`] with more content (a list, an action) under the description, aligned with
/// the text rather than beside it.
#[allow(clippy::too_many_arguments)]
pub fn choice_card_with_body(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    recommended: Option<SharedString>,
    body: Option<AnyElement>,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let accent = colors.border_focused;
    let is_recommended = recommended.is_some();
    h_flex()
        .id(id)
        .w_full()
        .items_start()
        .p_3()
        .gap_3()
        .rounded(Radius::Lg.rems())
        .border_1()
        .border_color(if is_recommended {
            accent
        } else {
            colors.border
        })
        .bg(if is_recommended {
            accent.opacity(0.08)
        } else {
            colors.element_background
        })
        .when(enabled, |this| {
            this.cursor_pointer()
                .hover(|this| this.bg(colors.element_hover))
        })
        .when(!enabled, |this| this.opacity(0.5))
        .child(
            div()
                .flex()
                .flex_none()
                .size(px(30.))
                .items_center()
                .justify_center()
                .rounded(Radius::Md.rems())
                .bg(if is_recommended {
                    accent.opacity(0.16)
                } else {
                    colors.element_hover
                })
                .child(
                    Icon::new(icon)
                        .size(IconSize::Small)
                        .color(if is_recommended {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Label::new(title)
                                .size(LabelSize::Small)
                                .weight(FontWeight::SEMIBOLD)
                                .truncate(),
                        )
                        .children(
                            recommended.map(|label| status_pill(label, StatusTone::Info, cx)),
                        ),
                )
                .child(
                    Label::new(description)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .children(body.map(|body| div().pt_2().child(body))),
        )
}

/// The boards' single-line input box; the caller puts the editor (and any prefix) inside.
pub fn text_field(focused: bool, cx: &App) -> Div {
    let colors = cx.theme().colors();
    h_flex()
        .w_full()
        .min_w_0()
        .h(px(30.))
        .px(px(10.))
        .gap(px(1.))
        .rounded(Radius::Md.rems())
        .border_1()
        .border_color(if focused {
            colors.border_focused.opacity(0.7)
        } else {
            colors.border_selected
        })
        .bg(colors.element_background)
        .when(focused, |this| this.shadow(focus_ring(cx)))
}

/// The boards' select box: the chosen value and a chevron, in the [`text_field`] frame. Wrap it
/// in [`PopoverTriggerArea`] to open the choices.
pub fn select_field(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    select_field_with_leading(id, None, label, cx)
}

/// A [`select_field`] with something before the value, e.g. a profile's color dot.
pub fn select_field_with_leading(
    id: impl Into<gpui::ElementId>,
    leading: Option<AnyElement>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    h_flex()
        .id(id)
        .w_full()
        .min_w_0()
        .h(px(30.))
        .px(px(10.))
        .gap_1()
        .justify_between()
        .rounded(Radius::Md.rems())
        .border_1()
        .border_color(colors.border_selected)
        .bg(colors.element_background)
        .cursor_pointer()
        .hover(|this| this.bg(colors.element_hover))
        .child(
            h_flex().flex_1().min_w_0().gap_2().children(leading).child(
                Label::new(label)
                    .size(LabelSize::Small)
                    .weight(FontWeight::MEDIUM)
                    .single_line()
                    .truncate(),
            ),
        )
        .child(
            Icon::new(IconName::ChevronDown)
                .size(IconSize::XSmall)
                .color(Color::Muted),
        )
}

/// The boards' round, bordered chip action, e.g. "+ Adicionar" next to a row of people.
pub fn pill_button(
    id: impl Into<gpui::ElementId>,
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    h_flex()
        .id(id)
        .h(px(26.))
        .pl_2()
        .pr(px(10.))
        .gap(px(5.))
        .flex_none()
        .rounded_full()
        .border_1()
        .border_color(colors.border_selected)
        .when(enabled, |this| {
            this.cursor_pointer()
                .hover(|this| this.bg(colors.element_hover))
        })
        .when(!enabled, |this| this.opacity(0.5))
        .children(icon.map(|icon| Icon::new(icon).size(IconSize::XSmall).color(Color::Muted)))
        .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
}

/// The boards' accent picker (a branch, a target): tinted in the accent with a chevron, in the
/// buffer font. Wrap it in [`PopoverTriggerArea`] to open the choices.
pub fn picker_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let accent = colors.border_focused;
    h_flex()
        .id(id)
        .min_w_0()
        .h(px(26.))
        .pl_2()
        .pr(px(6.))
        .gap(px(6.))
        .rounded(px(6.))
        .border_1()
        .border_color(accent)
        .bg(accent.opacity(0.2))
        .hover(move |this| this.bg(accent.opacity(0.3)))
        .child(
            Label::new(label)
                .size(LabelSize::XSmall)
                .buffer_font(cx)
                .truncate(),
        )
        .child(
            Icon::new(IconName::ChevronDown)
                .size(IconSize::XSmall)
                .color(Color::Muted),
        )
}

/// Where a setting's value comes from, for [`scope_chip`].
#[derive(Clone, Debug, PartialEq)]
pub enum ScopeChipKind {
    /// The file every profile shares.
    AllProfiles,
    /// A profile's own file, in the profile's color.
    Profile(gpui::Hsla),
    Project,
    /// No file sets it.
    Default,
}

/// The boards' Scope Chip: says where a setting's value comes from. The caller makes it open the
/// scope menu.
pub fn scope_chip(
    id: impl Into<gpui::ElementId>,
    kind: ScopeChipKind,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let accent = colors.text_accent;
    let base = h_flex()
        .id(id)
        .flex_none()
        .h(px(18.))
        .px(px(6.))
        .gap_1()
        .rounded(px(4.))
        .cursor_pointer();
    let label = Label::new(label)
        .size(LabelSize::XSmall)
        .weight(FontWeight::MEDIUM);
    match kind {
        ScopeChipKind::AllProfiles => base
            .bg(colors.element_hover)
            .hover(|this| this.bg(colors.element_selected))
            .child(
                Icon::new(IconName::UserGroup)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .child(label.color(Color::Muted)),
        ScopeChipKind::Profile(color) => base
            .bg(color.opacity(0.14))
            .hover(move |this| this.bg(color.opacity(0.24)))
            .child(div().size(px(6.)).rounded_full().bg(color))
            .child(label.color(Color::Custom(color))),
        ScopeChipKind::Project => base
            .bg(accent.opacity(0.14))
            .hover(move |this| this.bg(accent.opacity(0.24)))
            .child(
                Icon::new(IconName::Folder)
                    .size(IconSize::XSmall)
                    .color(Color::Custom(accent)),
            )
            .child(label.color(Color::Custom(accent))),
        ScopeChipKind::Default => base
            .border_1()
            .border_color(colors.border)
            .hover(|this| this.bg(colors.element_hover))
            .child(label.color(Color::Placeholder)),
    }
}

/// The boards' Status Chip, e.g. "Sandbox" or "exit 1".
pub fn status_chip(
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    color: Color,
    cx: &App,
) -> Div {
    status_chip_shell(
        icon.map(|icon| {
            Icon::new(icon)
                .size(IconSize::XSmall)
                .color(color)
                .into_any_element()
        }),
        label.into(),
        color,
        cx,
    )
}

/// A [`status_chip`] whose icon spins, for work in progress such as "Atualizando…".
pub fn status_chip_spinning(
    icon: IconName,
    label: impl Into<SharedString>,
    color: Color,
    cx: &App,
) -> Div {
    status_chip_shell(
        Some(
            Icon::new(icon)
                .size(IconSize::XSmall)
                .color(color)
                .with_rotate_animation(2)
                .into_any_element(),
        ),
        label.into(),
        color,
        cx,
    )
}

fn status_chip_shell(icon: Option<AnyElement>, label: SharedString, color: Color, cx: &App) -> Div {
    let colors = cx.theme().colors();
    h_flex()
        .flex_none()
        .h(px(20.))
        .px(px(7.))
        .gap_1()
        .rounded_full()
        .border_1()
        .border_color(colors.border_selected)
        .bg(colors.elevated_surface_background)
        .children(icon)
        .child(
            Label::new(label)
                .size(LabelSize::XSmall)
                .weight(FontWeight::MEDIUM)
                .color(color)
                .single_line(),
        )
}

/// The tone of a [`status_pill`] or a [`crate::navigator_footer`] dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Info,
    Success,
    Warning,
    Error,
    Neutral,
    Accent,
}

impl StatusTone {
    pub fn color(self, cx: &App) -> Hsla {
        match self {
            Self::Info => Color::Info.color(cx),
            Self::Success => Color::Success.color(cx),
            Self::Warning => Color::Warning.color(cx),
            Self::Error => Color::Error.color(cx),
            Self::Neutral => Color::Muted.color(cx),
            Self::Accent => Color::Accent.color(cx),
        }
    }

    pub fn dot(self, cx: &App) -> Div {
        div()
            .flex_none()
            .size(px(6.))
            .rounded_full()
            .bg(self.color(cx))
    }
}

/// The boards' Status Pill: a dot and a label in the status color on a tint of it.
pub fn status_pill(label: impl Into<SharedString>, tone: StatusTone, cx: &App) -> Div {
    status_pill_shell(label.into(), tone, px(20.), px(7.), px(5.), cx)
}

/// The Plataforma boards' Agent State pill, a roomier [`status_pill`].
pub fn agent_state_pill(label: impl Into<SharedString>, tone: StatusTone, cx: &App) -> Div {
    status_pill_shell(label.into(), tone, px(22.), px(10.), px(6.), cx)
}

fn status_pill_shell(
    label: SharedString,
    tone: StatusTone,
    height: Pixels,
    padding: Pixels,
    gap: Pixels,
    cx: &App,
) -> Div {
    let color = tone.color(cx);
    let background = match tone {
        StatusTone::Neutral => cx.theme().colors().element_hover,
        _ => color.opacity(0.12),
    };
    h_flex()
        .flex_none()
        .h(height)
        .px(padding)
        .gap(gap)
        .rounded_full()
        .bg(background)
        .child(tone.dot(cx))
        .child(
            Label::new(label)
                .size(LabelSize::Custom(rems_from_px(10.5_f32)))
                .weight(FontWeight::MEDIUM)
                .color(Color::Custom(color))
                .single_line(),
        )
}

/// The boards' small capsule button, e.g. the action of a navigator footer.
pub fn capsule_button(
    id: impl Into<ElementId>,
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    h_flex()
        .id(id)
        .flex_none()
        .h(px(26.))
        .px(px(10.))
        .gap(px(6.))
        .rounded(px(7.))
        .bg(colors.element_background)
        .hover(|this| this.bg(colors.element_hover))
        .cursor_pointer()
        .when_some(icon, |this, icon| {
            this.child(Icon::new(icon).size(IconSize::XSmall).color(Color::Muted))
        })
        .child(
            Label::new(label)
                .size(LabelSize::Small)
                .weight(FontWeight::MEDIUM)
                .single_line(),
        )
}

/// The 20 px tile with a name's initial, tinted with an accent derived from the name.
pub fn initial_tile(name: &str, cx: &App) -> Div {
    let accent = agent_color(name, cx);
    let initial = name_initial(name);

    div()
        .flex_none()
        .size(px(20.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(Radius::Sm.rems())
        .bg(accent.opacity(0.2))
        .child(
            Label::new(initial)
                .size(LabelSize::Small)
                .weight(FontWeight::SEMIBOLD)
                .color(Color::Custom(accent)),
        )
}

/// The Plataforma boards' round Agent Avatar: the initial on a fade of the agent's color.
pub fn agent_avatar(name: &str, size: Pixels, cx: &App) -> Div {
    let accent = agent_color(name, cx);
    div()
        .flex_none()
        .size(size)
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(accent.opacity(0.2))
        .bg(gpui::linear_gradient(
            180.,
            gpui::linear_color_stop(accent.opacity(0.4), 0.),
            gpui::linear_color_stop(accent.opacity(0.08), 1.),
        ))
        .child(
            Label::new(name_initial(name))
                .size(LabelSize::Small)
                .weight(FontWeight::SEMIBOLD)
                .color(Color::Custom(accent)),
        )
}

/// The accent a name keeps across sessions, shared by [`initial_tile`], [`agent_avatar`] and the
/// agent tiles.
pub fn agent_color(name: &str, cx: &App) -> Hsla {
    let accents = cx.theme().accents();
    if accents.0.is_empty() {
        cx.theme().colors().text_accent
    } else {
        accents.color_for_index(stable_name_hash(name))
    }
}

fn name_initial(name: &str) -> SharedString {
    name.chars()
        .next()
        .map(|letter| letter.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".to_string())
        .into()
}

// FNV-1a rather than `DefaultHasher`, whose output may change between Rust releases and
// would recolor every tile.
pub fn stable_name_hash(name: &str) -> u32 {
    name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

/// The rounded rail under the tab bar that holds a content toolbar (breadcrumbs, actions).
pub fn toolbar_rail(cx: &App) -> Div {
    let colors = cx.theme().colors();
    h_flex()
        .min_h(px(30.))
        .items_center()
        .justify_between()
        .gap(DynamicSpacing::Base06.rems(cx))
        .pl(px(10.))
        .pr(px(3.))
        .rounded(crate::TAB_STRIP_RADIUS)
        .bg(colors.element_background.opacity(0.6))
        .border_1()
        .border_color(colors.border_variant)
}

/// `Callout` is a borderless full-width strip; the boards' inline error is a rounded, tinted box.
pub fn error_callout(
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    cx: &App,
) -> Div {
    let error = Color::Error.color(cx);
    h_flex()
        .w_full()
        .items_start()
        .gap_2()
        .p_3()
        .rounded(Radius::Md.rems())
        .border_1()
        .border_color(error.opacity(0.2))
        .bg(error.opacity(0.06))
        .child(
            Icon::new(IconName::Warning)
                .size(IconSize::Small)
                .color(Color::Error),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    Label::new(title)
                        .size(LabelSize::Small)
                        .weight(FontWeight::MEDIUM)
                        .color(Color::Error),
                )
                .child(Label::new(message).size(LabelSize::Small)),
        )
}

/// The boards' quiet note under a form, e.g. where a setting is stored.
pub fn info_note(text: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .gap_2()
        .p(px(10.))
        .rounded(Radius::Md.rems())
        .bg(cx.theme().colors().element_background)
        .child(
            Icon::new(IconName::Info)
                .size(IconSize::Small)
                .color(Color::Muted),
        )
        .child(
            div().flex_1().min_w_0().child(
                Label::new(text)
                    .size(LabelSize::Custom(rems_from_px(11.5_f32)))
                    .color(Color::Muted),
            ),
        )
}

/// The boards' side-by-side option with a title and a description; the chosen one is tinted
/// and bordered in the accent, with a check before its title.
pub fn option_card(
    id: impl Into<gpui::ElementId>,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    selected: bool,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let accent = colors.border_focused;
    v_flex()
        .id(id)
        .flex_1()
        .min_w_0()
        .p_3()
        .gap_1()
        .rounded(px(10.))
        .border_1()
        .cursor_pointer()
        .map(|this| {
            if selected {
                this.border_color(accent.opacity(0.5))
                    .bg(accent.opacity(0.16))
            } else {
                this.border_color(colors.border_selected)
                    .bg(colors.element_background)
                    .hover(|this| this.bg(colors.element_hover))
            }
        })
        .child(
            h_flex()
                .gap_1p5()
                .when(selected, |this| {
                    this.child(
                        Icon::new(IconName::Check)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                })
                .child(
                    Label::new(title)
                        .size(LabelSize::Small)
                        .weight(if selected {
                            FontWeight::BOLD
                        } else {
                            FontWeight::MEDIUM
                        }),
                ),
        )
        .child(
            Label::new(description)
                .size(LabelSize::Custom(rems_from_px(11.5_f32)))
                .color(Color::Muted),
        )
}

pub fn segment_option(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    segment_option_shell(
        id.into(),
        None,
        label.into(),
        None,
        None,
        selected,
        enabled,
        cx,
    )
}

/// A [`segment_option`] with a count after its label, e.g. "Rodando 4".
pub fn segment_option_with_count(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    count: impl Into<SharedString>,
    selected: bool,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    segment_option_shell(
        id.into(),
        None,
        label.into(),
        Some(count.into()),
        None,
        selected,
        enabled,
        cx,
    )
}

/// A [`mode_switch`] segment: an icon, the mode and its shortcut from the keymap.
pub fn mode_option(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    key_binding: Option<KeyBinding>,
    selected: bool,
    cx: &App,
) -> Stateful<Div> {
    segment_option_shell(
        id.into(),
        Some(icon),
        label.into(),
        None,
        key_binding,
        selected,
        true,
        cx,
    )
}

fn segment_option_shell(
    id: gpui::ElementId,
    icon: Option<IconName>,
    label: SharedString,
    count: Option<SharedString>,
    key_binding: Option<KeyBinding>,
    selected: bool,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let label = Label::new(label)
        .size(LabelSize::Small)
        .weight(if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .color(if !enabled {
            Color::Disabled
        } else if selected {
            Color::Default
        } else {
            Color::Muted
        });
    let label = if key_binding.is_some() {
        label.single_line()
    } else {
        label.truncate()
    };
    let spaced = count.is_some() || icon.is_some() || key_binding.is_some();
    let content = h_flex()
        .min_w_0()
        .when(spaced, |this| this.gap_x(px(5.)))
        .children(icon.map(|icon| {
            Icon::new(icon).size(IconSize::Small).color(if selected {
                Color::Default
            } else {
                Color::Custom(Color::Default.color(cx).opacity(0.55))
            })
        }))
        .child(label)
        .children(count.map(|count| {
            Label::new(count)
                .size(LabelSize::XSmall)
                .buffer_font(cx)
                .color(Color::Placeholder)
        }));
    let shell = h_flex()
        .id(id)
        .flex_1()
        .min_w_0()
        .h(px(28.))
        .when(spaced, |this| this.px_2())
        .justify_center()
        .rounded(px(7.))
        .border_1()
        .border_color(gpui::transparent_black())
        .when(selected, |this| {
            this.bg(colors.elevated_surface_background)
                .border_color(colors.border_selected)
                .shadow(vec![
                    BoxShadow::new(px(0.), px(1.), hsla(0., 0., 0., 0.5)).blur_radius(px(2.)),
                ])
        })
        .when(enabled && !selected, |this| {
            this.cursor_pointer()
                .hover(|this| this.bg(colors.element_hover))
        });
    let Some(key_binding) = key_binding else {
        return shell.child(content);
    };
    // The shortcut wraps onto a second line that the fixed height clips, so a narrow option
    // drops it instead of truncating the name.
    shell.child(
        content
            .flex_1()
            .h(px(20.))
            .flex_wrap()
            .content_start()
            .justify_center()
            .overflow_hidden()
            .child(
                key_binding
                    .size(rems_from_px(10_f32))
                    .style(KeyBindingStyle::Label)
                    .color(Color::Muted),
            ),
    )
}

pub fn segmented_control(cx: &App) -> Div {
    h_flex()
        .p(px(3.))
        .gap_0p5()
        .rounded(px(10.))
        .bg(cx.theme().colors().element_background)
}

/// The Plataforma boards' Central / Código switch; fill it with [`mode_option`]s.
pub fn mode_switch(cx: &App) -> Div {
    segmented_control(cx)
        .flex_none()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
}

pub fn button_group(children: impl IntoIterator<Item = AnyElement>, cx: &App) -> Div {
    segmented_control(cx)
        .flex_none()
        .items_center()
        .children(interleave_dividers(children, px(14.)))
}

/// For a row that already sits inside a rail, so it adds no capsule of its own.
pub fn button_row(children: impl IntoIterator<Item = AnyElement>, cx: &App) -> Div {
    h_flex()
        .flex_none()
        .items_center()
        .gap(DynamicSpacing::Base06.px(cx))
        .children(interleave_dividers(children, px(12.)))
}

pub fn group_icon_button(id: impl Into<ElementId>, icon: IconName, side: f32) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .size(ButtonSize::None)
        .width(rems_from_px(side))
        .height(rems_from_px(side).into())
}

/// The divider between the buttons of a [`button_group`] or [`button_row`], also used between
/// the tabs of a [`crate::TabStyle::Capsule`] strip so both rails share one rule.
pub fn group_divider(height: Pixels) -> Divider {
    Divider::vertical()
        .color(DividerColor::BorderVariant)
        .h(height)
}

fn interleave_dividers(
    children: impl IntoIterator<Item = AnyElement>,
    divider_height: Pixels,
) -> Vec<AnyElement> {
    let mut interleaved = Vec::new();
    for child in children {
        if !interleaved.is_empty() {
            interleaved.push(group_divider(divider_height).into_any_element());
        }
        interleaved.push(child);
    }
    interleaved
}

/// The radio of the boards' choice cards: an accent ring with a dot when chosen, a plain ring
/// otherwise. The card around it owns the click.
pub fn radio_indicator(selected: bool, cx: &App) -> Div {
    let colors = cx.theme().colors();
    div()
        .flex()
        .flex_none()
        .size(px(16.))
        .items_center()
        .justify_center()
        .rounded_full()
        .border(px(1.5))
        .border_color(if selected {
            colors.border_focused
        } else {
            colors.border
        })
        .when(selected, |this| {
            this.child(div().size(px(8.)).rounded_full().bg(colors.text_accent))
        })
}

/// A form's destructive action (Excluir), filled in the boards' dark rose: the theme's error
/// color, darkened so white-ish text reads on it.
pub fn destructive_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let error = Color::Error.color(cx);
    let fill = gpui::Hsla {
        l: error.l * 0.5,
        ..error
    };
    let text = gpui::Hsla { l: 0.95, ..error };
    h_flex()
        .id(id)
        .h(px(30.))
        .px_3()
        .flex_none()
        .rounded(Radius::Sm.rems())
        .bg(if enabled { fill } else { fill.opacity(0.4) })
        .when(enabled, |this| this.shadow(raised_shadow()))
        .when(enabled, |this| {
            this.cursor_pointer()
                .hover(move |this| this.bg(fill.opacity(0.85)))
        })
        .child(
            Label::new(label)
                .size(LabelSize::Small)
                .weight(FontWeight::SEMIBOLD)
                .color(Color::Custom(if enabled {
                    text
                } else {
                    text.opacity(0.6)
                })),
        )
}

/// The boards' on/off switch: a 30×18 track, accent when on, with a white knob.
pub fn toggle_switch(
    id: impl Into<gpui::ElementId>,
    on: bool,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let colors = cx.theme().colors();
    h_flex()
        .id(id)
        .flex_none()
        .w(px(30.))
        .h(px(18.))
        .p(px(2.))
        .rounded_full()
        .when(on, |this| this.justify_end())
        .bg(if on {
            colors.border_focused
        } else {
            colors.border_selected
        })
        .when(!enabled, |this| this.opacity(0.5))
        .when(enabled, |this| this.cursor_pointer())
        .child(div().size(px(14.)).rounded_full().bg(gpui::white()))
}

/// The boards' checkbox: filled with the accent and a white check when checked, a plain
/// square otherwise. The row around it owns the click.
pub fn checkbox_indicator(checked: bool, cx: &App) -> Div {
    let colors = cx.theme().colors();
    div()
        .flex()
        .flex_none()
        .size(px(16.))
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .map(|this| {
            if checked {
                this.bg(colors.border_focused).child(
                    Icon::new(IconName::Check)
                        .size(IconSize::XSmall)
                        .color(Color::Custom(gpui::white())),
                )
            } else {
                this.border(px(1.5)).border_color(colors.border_selected)
            }
        })
}

/// The boards' 4 px progress line, filled with the accent up to `fraction`.
pub fn progress_line(fraction: f32, cx: &App) -> Div {
    let colors = cx.theme().colors();
    div()
        .w_full()
        .h(px(4.))
        .rounded_full()
        .bg(colors.element_selected)
        .child(
            div()
                .h_full()
                .rounded_full()
                .bg(colors.border_focused)
                .w(gpui::relative(fraction.clamp(0.0, 1.0))),
        )
}

pub fn modal_surface(cx: &App) -> Div {
    let colors = cx.theme().colors();
    v_flex()
        .rounded(Radius::Xl.rems())
        .border_1()
        .border_color(colors.border_selected)
        .bg(colors.elevated_surface_background)
        .shadow(crate::ElevationIndex::ModalSurface.shadow(cx))
        .overflow_hidden()
}

/// The bar along a modal's bottom edge: a hint on the left, the actions on the right.
pub fn modal_footer(cx: &App) -> Div {
    let colors = cx.theme().colors();
    h_flex()
        .w_full()
        .h(px(56.))
        .flex_none()
        .pl_6()
        .pr_4()
        .gap_2()
        .border_t_1()
        .border_color(colors.border_variant)
        .bg(colors.elevated_surface_background)
}

/// Lets any of the controls above open a [`crate::PopoverMenu`], which only takes clickable,
/// toggleable triggers.
#[derive(IntoElement)]
pub struct PopoverTriggerArea {
    base: Stateful<Div>,
    on_click: Option<Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static>>,
    cursor_style: gpui::CursorStyle,
}

impl PopoverTriggerArea {
    pub fn new(base: Stateful<Div>) -> Self {
        Self {
            base,
            on_click: None,
            cursor_style: gpui::CursorStyle::PointingHand,
        }
    }
}

impl Clickable for PopoverTriggerArea {
    fn on_click(
        mut self,
        handler: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    fn cursor_style(mut self, cursor_style: gpui::CursorStyle) -> Self {
        self.cursor_style = cursor_style;
        self
    }
}

impl Styled for PopoverTriggerArea {
    fn style(&mut self) -> &mut gpui::StyleRefinement {
        self.base.style()
    }
}

impl Toggleable for PopoverTriggerArea {
    fn toggle_state(self, _selected: bool) -> Self {
        self
    }
}

impl RenderOnce for PopoverTriggerArea {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        self.base
            .cursor(self.cursor_style)
            .when_some(self.on_click, |this, handler| {
                this.on_click(move |event, window, cx| handler(event, window, cx))
            })
    }
}
