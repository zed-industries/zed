use editor::{Editor, EditorElement, EditorStyle};
use gpui::{ClickEvent, Entity, KeyContext, TextStyle};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{
    TintColor, ToggleButtonGroup, ToggleButtonGroupSize, ToggleButtonGroupStyle,
    ToggleButtonSimple, Tooltip, prelude::*,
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

#[derive(IntoElement)]
pub(crate) struct RegistryPage {
    pub title: &'static str,
    pub learn_more_url: fn(&App) -> String,
    pub query_editor: Entity<Editor>,
    pub filters: Div,
    pub content: AnyElement,
}

impl RenderOnce for RegistryPage {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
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
                    .child(self.filters),
            );
        v_flex()
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(header)
            .child(self.content)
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
            color: if editor.read(cx).read_only(cx) {
                cx.theme().colors().text_disabled
            } else {
                cx.theme().colors().text
            },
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

pub(crate) fn empty_state(
    message: &'static str,
    error: Option<SharedString>,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let row = h_flex().py_4().min_w_0().w_full().gap_1p5().items_start();
    let text = v_flex()
        .min_w_0()
        .flex_1()
        .gap_1()
        .child(Label::new(message));
    let Some(error) = error else {
        return row.child(text);
    };
    row.child(
        Icon::new(IconName::Warning)
            .size(IconSize::Small)
            .color(Color::Warning),
    )
    .child(text.child(Label::new(error).size(LabelSize::Small).color(Color::Muted)))
    .child(
        Button::new("retry-agent-registry", "Retry")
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
    pub action: Button,
    pub links: Vec<IconButton>,
}

impl RenderOnce for RegistryCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let title = h_flex()
            .gap_2()
            .child(self.icon.size(IconSize::Medium).color(Color::Muted))
            .child(Headline::new(self.name).size(HeadlineSize::Small))
            .child(Label::new(format!("v{}", self.version)).color(Color::Muted))
            .when_some(self.warning, |this, warning| {
                this.child(
                    Label::new(warning)
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                )
            });
        let links = h_flex()
            .gap_1()
            .child(
                Label::new(format!("ID: {}", self.id))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .children(self.links);
        let description = Label::new(self.description)
            .size(LabelSize::Small)
            .truncate();
        div().w_full().child(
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
                .child(h_flex().justify_between().child(title).child(self.action))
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

pub(crate) fn link_button(
    id: impl Into<ElementId>,
    icon: IconName,
    tooltip: &'static str,
    url: &SharedString,
) -> IconButton {
    let url = url.clone();
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .tooltip({
            let url = url.clone();
            move |_, cx| Tooltip::with_meta(tooltip, None, url.clone(), cx)
        })
        .on_click(move |_, _, cx| cx.open_url(&url))
}
