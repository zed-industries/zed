use std::ops::Range;

use editor::{Editor, EditorElement, EditorStyle};
use gpui::{ClickEvent, Entity, KeyContext, TextStyle, UniformListScrollHandle, uniform_list};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{
    Chip, ScrollableHandle, TintColor, ToggleButtonGroup, ToggleButtonGroupSize,
    ToggleButtonGroupStyle, ToggleButtonSimple, Tooltip, WithScrollbar, prelude::*,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistryFilter {
    All,
    Installed,
    NotInstalled,
}

impl RegistryFilter {
    pub fn matches(self, installed: bool) -> bool {
        match self {
            Self::All => true,
            Self::Installed => installed,
            Self::NotInstalled => !installed,
        }
    }

    pub fn buttons<V: 'static>(
        self,
        cx: &Context<V>,
        on_select: fn(&mut V, Self, &mut Context<V>),
    ) -> Div {
        let buttons = [
            (Self::All, "All"),
            (Self::Installed, "Installed"),
            (Self::NotInstalled, "Not Installed"),
        ]
        .map(|(filter, label)| {
            ToggleButtonSimple::new(
                label,
                cx.listener(move |this, _, _, cx| on_select(this, filter, cx)),
            )
        });
        div().child(
            ToggleButtonGroup::single_row("registry-filter-buttons", buttons)
                .style(ToggleButtonGroupStyle::Outlined)
                .size(ToggleButtonGroupSize::Custom(rems_from_px(30_f32)))
                .label_size(LabelSize::Default)
                .auto_width()
                .selected_index(self as usize),
        )
    }
}

pub(crate) struct RegistryPage {
    title: &'static str,
    learn_more_url: fn(&App) -> String,
    pub query_editor: Entity<Editor>,
    list: UniformListScrollHandle,
}

impl RegistryPage {
    pub fn new(
        title: &'static str,
        placeholder: &'static str,
        learn_more_url: fn(&App) -> String,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let query_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(placeholder, window, cx);
            editor
        });
        Self {
            title,
            learn_more_url,
            query_editor,
            list: UniformListScrollHandle::new(),
        }
    }

    pub fn reset_scroll(&self) {
        self.list.set_offset(Default::default());
    }

    pub fn render<V: 'static>(
        &self,
        count: usize,
        filters: Option<Div>,
        footer: Option<Div>,
        window: &mut Window,
        cx: &mut Context<V>,
        render_card: fn(&V, usize, &App) -> Option<RegistryCard>,
    ) -> Div {
        let learn_more_url = self.learn_more_url;
        let learn_more = Button::new("learn-more", "Learn More")
            .style(ButtonStyle::Outlined)
            .size(ButtonSize::Medium)
            .end_icon(
                Icon::new(IconName::ArrowUpRight)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .on_click(move |_, _, cx| cx.open_url(&learn_more_url(cx)));
        let header = v_flex()
            .p_4()
            .gap_4()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .justify_between()
                    .child(Headline::new(self.title).size(HeadlineSize::Large))
                    .child(learn_more),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .child(search_input(&self.query_editor, cx))
                    .children(filters),
            );
        let body = v_flex()
            .size_full()
            .min_h_0()
            .px_4()
            .overflow_y_hidden()
            .when(count > 0, |body| {
                let render_cards = cx.processor(move |view, range: Range<usize>, _, cx| {
                    range
                        .filter_map(|index| render_card(view, index, cx))
                        .collect()
                });
                let list = uniform_list("registry-entries", count, render_cards)
                    .size_full()
                    .pb_4()
                    .track_scroll(&self.list);
                body.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(list)
                        .vertical_scrollbar_for(&self.list, window, cx),
                )
            })
            .children(footer);
        v_flex()
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(header)
            .child(body)
    }
}

fn search_input(editor: &Entity<Editor>, cx: &App) -> Div {
    let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
    key_context.add("BufferSearchBar");
    let font = &ThemeSettings::get_global(cx).ui_font;
    let style = EditorStyle {
        background: cx.theme().colors().editor_background,
        local_player: cx.theme().players().local(),
        text: TextStyle {
            color: cx.theme().colors().text,
            font_family: font.family.clone(),
            font_features: font.features.clone(),
            font_fallbacks: font.fallbacks.clone(),
            font_size: rems(0.875).into(),
            font_weight: font.weight,
            line_height: relative(1.3),
            ..Default::default()
        },
        ..Default::default()
    };
    h_flex()
        .key_context(key_context)
        .h_8()
        .min_w(rems_from_px(384_f32))
        .flex_1()
        .pl_1p5()
        .pr_2()
        .gap_2()
        .border_1()
        .border_color(cx.theme().colors().border)
        .rounded_md()
        .child(Icon::new(IconName::MagnifyingGlass).color(Color::Muted))
        .child(EditorElement::new(editor, style))
}

fn status_text(message: &'static str) -> gpui::Stateful<Div> {
    v_flex()
        .id("registry-status")
        .role(gpui::Role::Status)
        .aria_label(message)
        .min_w_0()
        .gap_1()
        .child(Label::new(message))
}

pub(crate) fn status(message: &'static str) -> Div {
    div().py_4().child(status_text(message))
}

pub(crate) fn error(
    message: &'static str,
    error: SharedString,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let text = status_text(message)
        .flex_1()
        .child(Label::new(error).size(LabelSize::Small).color(Color::Muted));
    h_flex()
        .py_4()
        .min_w_0()
        .gap_1p5()
        .items_start()
        .child(
            Icon::new(IconName::Warning)
                .size(IconSize::Small)
                .color(Color::Warning),
        )
        .child(text)
        .child(
            Button::new("retry-registry", "Retry")
                .style(ButtonStyle::Outlined)
                .size(ButtonSize::Compact)
                .on_click(on_retry),
        )
}

pub(crate) enum RegistryAction {
    Install,
    Remove,
    Installed,
    Unavailable,
}

impl RegistryAction {
    pub fn button(self, id: impl Into<ElementId>) -> Button {
        match self {
            Self::Install => Button::new(id, "Install")
                .style(ButtonStyle::Tinted(TintColor::Accent))
                .start_icon(
                    Icon::new(IconName::Download)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                ),
            Self::Remove => Button::new(id, "Remove").style(ButtonStyle::OutlinedGhost),
            Self::Installed => Button::new(id, "Installed")
                .style(ButtonStyle::OutlinedGhost)
                .disabled(true),
            Self::Unavailable => Button::new(id, "Unavailable")
                .style(ButtonStyle::OutlinedGhost)
                .disabled(true),
        }
    }
}

#[derive(IntoElement)]
pub(crate) struct RegistryCard {
    pub id: SharedString,
    pub name: SharedString,
    pub version: SharedString,
    pub description: SharedString,
    pub icon: Icon,
    pub warning: Option<&'static str>,
    pub method: Option<Chip>,
    pub action: Button,
    pub repository: Option<SharedString>,
    pub website: Option<SharedString>,
    pub license_url: Option<SharedString>,
}

impl RenderOnce for RegistryCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let version = self.version.strip_prefix('v').unwrap_or(&self.version);
        let version = format!("v{version}");
        let card = div()
            .id(self.id.clone())
            .role(gpui::Role::Group)
            .aria_label(format!("{}, {version}", self.name))
            .aria_description(format!("{} — {}", self.id, self.description));
        let title = h_flex()
            .min_w_0()
            .gap_2()
            .child(self.icon.size(IconSize::Medium).color(Color::Muted))
            .child(
                div()
                    .truncate()
                    .child(Headline::new(self.name).size(HeadlineSize::Small)),
            )
            .child(Label::new(version).color(Color::Muted).truncate())
            .children(self.method)
            .when_some(self.warning, |this, warning| {
                this.child(
                    Label::new(warning)
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                )
            });
        let links = h_flex()
            .min_w_0()
            .gap_1()
            .child(
                Label::new(format!("ID: {}", self.id))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .when_some(self.repository, |row, url| {
                row.child(link_button(
                    "repository",
                    IconName::Github,
                    "Visit Repository",
                    url,
                ))
            })
            .when_some(self.website, |row, url| {
                row.child(link_button("website", IconName::Link, "Visit Website", url))
            })
            .when_some(self.license_url, |row, url| {
                row.child(link_button(
                    "license",
                    IconName::FileTextOutlined,
                    "View License or Terms of Service",
                    url,
                ))
            });
        let description = Label::new(self.description)
            .size(LabelSize::Small)
            .truncate();
        card.w_full().child(
            v_flex()
                .p_3()
                .mt_4()
                .w_full()
                .min_h(rems_from_px(86_f32))
                .gap_2()
                .bg(cx.theme().colors().elevated_surface_background.opacity(0.5))
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .rounded_md()
                .child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .child(title)
                        .child(self.action),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .child(description)
                        .child(links),
                ),
        )
    }
}

fn link_button(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    url: SharedString,
) -> IconButton {
    IconButton::new(id, icon)
        .aria_label(tooltip)
        .icon_size(IconSize::Small)
        .tooltip({
            let url = url.clone();
            move |_, cx| Tooltip::with_meta(tooltip, None, url.clone(), cx)
        })
        .on_click(move |_, _, cx| cx.open_url(&url))
}
