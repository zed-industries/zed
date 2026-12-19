use crate::{
    ItemHandle, MultiWorkspace, Pane, ToolkitSettings,
    dock::{PanelButtons, StatusBarButton},
};
use gpui::{
    Action, AnyElement, AnyView, App, Context, Entity, FocusHandle, Focusable, IntoElement,
    ParentElement, Render, Role, SharedString, Styled, Subscription, WeakEntity, Window,
};
use settings::{
    Settings as _, SettingsContent, SettingsStore, ToolkitDisplay, update_settings_file,
};
use std::{rc::Rc, sync::Arc};
use ui::{
    ButtonLike, ContextMenu, ContextMenuEntry, IconButtonShape, IconPosition, PopoverMenu, Tooltip,
    prelude::*, right_click_menu,
};

/// Describes how a status-bar item can be hidden by the user.
///
/// Every [`StatusItemView`] must either provide this (so that the user gets a
/// "Hide Button" entry in the right-click menu) or explicitly return `None`
/// to opt out. Returning `None` should be reserved for items that are
/// already conditional on some other setting exposed elsewhere (e.g., the
/// activity indicator, which disappears on its own once there's no work to
/// display).
#[derive(Clone)]
pub struct HideStatusItem {
    hide: Arc<dyn Fn(&mut SettingsContent) + Send + Sync>,
}

impl HideStatusItem {
    pub fn new(hide: impl Fn(&mut SettingsContent) + Send + Sync + 'static) -> Self {
        Self {
            hide: Arc::new(hide),
        }
    }

    /// Persists the hide by updating the user settings file.
    pub fn apply(&self, cx: &App) {
        let hide = self.hide.clone();
        let fs = <dyn fs::Fs>::global(cx);
        update_settings_file(fs, cx, move |settings, _cx| (hide)(settings));
    }
}

/// The area of work a toolkit belongs to, which groups it in the status bar and the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolkitDomain {
    Frontend,
    Backend,
    Infra,
    Work,
}

impl ToolkitDomain {
    pub const ALL: [ToolkitDomain; 4] = [
        ToolkitDomain::Frontend,
        ToolkitDomain::Backend,
        ToolkitDomain::Infra,
        ToolkitDomain::Work,
    ];

    pub fn label(self) -> SharedString {
        match self {
            ToolkitDomain::Frontend => i18n::t!("workspace.toolkit.domain.frontend"),
            ToolkitDomain::Backend => i18n::t!("workspace.toolkit.domain.backend"),
            ToolkitDomain::Infra => i18n::t!("workspace.toolkit.domain.infra"),
            ToolkitDomain::Work => i18n::t!("workspace.toolkit.domain.work"),
        }
    }
}

/// A toolkit as the status bar and the settings list it, whether or not it is registered.
pub struct ToolkitInfo {
    /// The id `toolkit.hidden` in the settings is keyed by.
    pub id: &'static str,
    pub domain: ToolkitDomain,
    pub icon: IconName,
    pub label: fn() -> SharedString,
}

/// Ids of the toolkits that are not agent toolkits; the others live in `task_agents::toolkit_ids`.
pub mod toolkit_ids {
    pub const JSON_PRETTIER: &str = "json_prettier";
    pub const AGENTS: &str = "agents";
    pub const FLOWS: &str = "flows";
}

pub const TOOLKITS: &[ToolkitInfo] = &[
    ToolkitInfo {
        id: toolkit_ids::JSON_PRETTIER,
        domain: ToolkitDomain::Frontend,
        icon: IconName::Json,
        label: || "JSON Prettier".into(),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::DESIGN,
        domain: ToolkitDomain::Frontend,
        icon: IconName::Pencil,
        label: || "Design".into(),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::BROWSER,
        domain: ToolkitDomain::Frontend,
        icon: IconName::ToolWeb,
        label: || i18n::t!("web_preview.tab_label"),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::API,
        domain: ToolkitDomain::Backend,
        icon: IconName::ArrowRightLeft,
        label: || "API".into(),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::DATABASE,
        domain: ToolkitDomain::Backend,
        icon: IconName::Database,
        label: || i18n::t!("database_client.toolkit.name"),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::ELASTIC,
        domain: ToolkitDomain::Backend,
        icon: IconName::LogSearch,
        label: || "Elastic".into(),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::CLOUDWATCH,
        domain: ToolkitDomain::Backend,
        icon: IconName::CloudPulse,
        label: || "CloudWatch".into(),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::DOCKER,
        domain: ToolkitDomain::Infra,
        icon: IconName::Docker,
        label: || "Docker".into(),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::REPO,
        domain: ToolkitDomain::Infra,
        icon: IconName::PullRequest,
        label: || "Repo".into(),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::RELEASES,
        domain: ToolkitDomain::Infra,
        icon: IconName::Smartphone,
        label: || i18n::t!("app_releases.dock.title"),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::CLICKUP,
        domain: ToolkitDomain::Work,
        icon: IconName::ListTodo,
        label: || "ClickUp".into(),
    },
    ToolkitInfo {
        id: task_agents::toolkit_ids::GITHUB_PROJECTS,
        domain: ToolkitDomain::Work,
        icon: IconName::Blocks,
        label: || i18n::t!("github_projects.dock.title"),
    },
    ToolkitInfo {
        id: toolkit_ids::AGENTS,
        domain: ToolkitDomain::Work,
        icon: IconName::Bot,
        label: || i18n::t!("agent_ui.task_agents.segment.agents"),
    },
    ToolkitInfo {
        id: toolkit_ids::FLOWS,
        domain: ToolkitDomain::Work,
        icon: IconName::ListTree,
        label: || i18n::t!("agent_ui.flows.toolkit_label"),
    },
];

/// A developer tool as a button or menu row of the toolkit in the status bar. Its name, icon
/// and domain come from its [`ToolkitInfo`] in [`TOOLKITS`].
pub struct ToolkitEntry {
    pub id: &'static str,
    /// Whether the tool's dock is showing; the row is filled and the toolkit button lit.
    pub is_open: bool,
    /// What opens the tool, for the shortcut the row shows.
    pub action: Box<dyn Action>,
    /// Opens the tool, or closes it when it is open.
    pub toggle: Rc<dyn Fn(&mut Window, &mut App)>,
}

/// The height of every control in the status bar, so hovers and active fills line up with
/// the dock buttons whatever crate draws the item.
pub fn status_bar_item_height(cx: &App) -> Rems {
    DynamicSpacing::Base24.rems(cx)
}

/// Sizes a control to the status bar's slot. `ui` buttons default to 22px, a size the status
/// bar never uses.
pub trait StatusBarItemSize {
    fn status_bar_size(self, cx: &App) -> Self;
}

impl StatusBarItemSize for IconButton {
    fn status_bar_size(self, cx: &App) -> Self {
        let size = status_bar_item_height(cx);
        // A square shape sizes the button to its icon at render time, overriding these.
        self.shape(IconButtonShape::Wide)
            .width(size)
            .height(size.into())
    }
}

impl StatusBarItemSize for Button {
    fn status_bar_size(self, cx: &App) -> Self {
        self.height(status_bar_item_height(cx).into())
    }
}

impl StatusBarItemSize for ButtonLike {
    fn status_bar_size(self, cx: &App) -> Self {
        self.height(status_bar_item_height(cx).into())
    }
}

pub trait StatusItemView: Render {
    /// Event callback that is triggered when the active pane item changes.
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn crate::ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    );

    /// Returns metadata describing how this item can be hidden from the
    /// status bar by writing to the user settings file.
    ///
    /// Implementors that return `None` must be inherently conditional on
    /// another user-exposed setting; otherwise, they should return `Some` so
    /// that the status bar can show a "Hide Button" entry in its
    /// right-click menu.
    fn hide_setting(&self, cx: &App) -> Option<HideStatusItem>;

    /// Whether to leave the item out of the status bar for now, e.g. a toolkit button whose
    /// toolkit is turned off. Checked on every render and whenever the settings change.
    fn is_hidden(&self, _cx: &App) -> bool {
        false
    }

    /// The row this item shows in the toolkit menu. Items added with
    /// [`StatusBar::add_toolkit_item`] are listed there instead of drawn in the bar.
    fn toolkit_entry(&self, _cx: &App) -> Option<ToolkitEntry> {
        None
    }
}

trait StatusItemViewHandle: Send {
    fn to_any(&self) -> AnyView;
    fn set_active_pane_item(
        &self,
        active_pane_item: Option<&dyn ItemHandle>,
        window: &mut Window,
        cx: &mut App,
    );
    fn hide_setting(&self, cx: &App) -> Option<HideStatusItem>;
    fn is_hidden(&self, cx: &App) -> bool;
    fn toolkit_entry(&self, cx: &App) -> Option<ToolkitEntry>;
}

/// The groups the status bar is divided into, in the order they appear from left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusItemZone {
    /// The profile this process runs as, at the very start so it is the first thing read.
    Profile,
    /// Buttons that show and hide whole docks.
    Docks,
    /// Buttons for the left dock's panels and project search: ways to find a file.
    Navigation,
    /// What runs the project: the active run, its device and the play and debug buttons.
    Run,
    /// Project state: diagnostics, git and language servers. Where left items go.
    Status,
    /// Facts about the active editor, such as the cursor position and language. Where right
    /// items go.
    EditorInfo,
    /// The toolbox button, whose menu lists each developer tool.
    Toolkit,
    /// Buttons for the panels beside the editor, such as Device, Agent and Git.
    Panels,
}

impl StatusItemZone {
    fn has_capsule(self) -> bool {
        matches!(
            self,
            Self::Docks | Self::Navigation | Self::Run | Self::Status | Self::Panels
        )
    }

    fn id(self) -> &'static str {
        match self {
            Self::Profile => "status-bar-profile",
            Self::Docks => "status-bar-docks",
            Self::Navigation => "status-bar-navigation",
            Self::Run => "status-bar-run",
            Self::Status => "status-bar-status",
            Self::EditorInfo => "status-bar-editor-info",
            Self::Toolkit => "status-bar-toolkit",
            Self::Panels => "status-bar-panels",
        }
    }
}

pub struct StatusBar {
    left_items: Vec<Box<dyn StatusItemViewHandle>>,
    right_items: Vec<Box<dyn StatusItemViewHandle>>,
    /// Items registered straight into a zone. They are not addressable by position, since
    /// positions index the left and right items.
    zoned_items: Vec<(StatusItemZone, Box<dyn StatusItemViewHandle>)>,
    active_pane: Entity<Pane>,
    focus_handle: FocusHandle,
    _observe_active_pane: Subscription,
    _observe_settings: Subscription,
    /// The toolkit items aren't drawn, so the bar redraws when they change (a dock opening
    /// lights the toolbox button).
    _observe_toolkit_items: Vec<Subscription>,
}

impl Focusable for StatusBar {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .id("status-bar")
            .track_focus(&self.focus_handle)
            .key_context("StatusBar")
            // Expose the status bar as an ARIA toolbar so assistive technology
            // announces it as a toolbar and region navigation can reach its
            // controls. The controls inside form a tab group: region navigation
            // lands on the first control (per the ARIA toolbar pattern), Tab
            // steps through them, and arrow keys move between them once focus is
            // inside.
            .role(Role::Toolbar)
            .aria_label("Status bar")
            .tab_group()
            .on_key_down(
                cx.listener(|status_bar, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.modifiers.modified() {
                        return;
                    }
                    match event.keystroke.key.as_str() {
                        "right" => {
                            status_bar.move_item_focus(true, window, cx);
                            cx.stop_propagation();
                        }
                        "left" => {
                            status_bar.move_item_focus(false, window, cx);
                            cx.stop_propagation();
                        }
                        _ => {}
                    }
                }),
            )
            .justify_between()
            .gap(DynamicSpacing::Base08.rems(cx))
            .h(DynamicSpacing::Base32.rems(cx))
            .when(
                self.items_in_zone(StatusItemZone::Profile, cx).is_empty(),
                |this| this.pl(DynamicSpacing::Base08.rems(cx)),
            )
            .pr(DynamicSpacing::Base08.rems(cx))
            .workspace_card(cx)
            .bg(cx.theme().colors().panel_background)
            .child(self.render_left_tools(cx))
            .child(self.render_right_tools(cx))
    }
}

impl StatusBar {
    fn render_left_tools(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let profile_items = self.items_in_zone(StatusItemZone::Profile, cx);
        h_flex()
            .h_full()
            .min_w_0()
            .overflow_x_hidden()
            // The profile is the bar's left edge rather than a zone among the others, so it
            // fills the bar's height and is set off by space instead of a divider.
            .when(!profile_items.is_empty(), |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .h_full()
                        .children(profile_items.iter().map(|item| item.to_any())),
                )
                .child(div().flex_none().w(DynamicSpacing::Base08.rems(cx)))
            })
            .children(self.render_zones(
                &[
                    StatusItemZone::Docks,
                    StatusItemZone::Navigation,
                    StatusItemZone::Run,
                    StatusItemZone::Status,
                ],
                cx,
            ))
    }

    fn render_right_tools(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .flex_shrink_0()
            .overflow_x_hidden()
            .children(self.render_zones(
                &[
                    StatusItemZone::EditorInfo,
                    StatusItemZone::Toolkit,
                    StatusItemZone::Panels,
                ],
                cx,
            ))
    }

    /// Renders each zone that has items, with a divider between neighbours.
    fn render_zones(&self, zones: &[StatusItemZone], cx: &App) -> Vec<AnyElement> {
        let mut elements = Vec::new();
        for &zone in zones {
            let items = self.items_in_zone(zone, cx);
            if items.is_empty() {
                continue;
            }
            if !elements.is_empty() {
                elements.push(render_zone_gap(cx));
            }
            elements.push(render_zone(zone, &items, cx));
        }
        elements
    }

    /// The items shown in `zone`, in the order they are rendered.
    fn items_in_zone(&self, zone: StatusItemZone, cx: &App) -> Vec<&dyn StatusItemViewHandle> {
        let zoned_items = self
            .zoned_items
            .iter()
            .filter(|(item_zone, _)| *item_zone == zone)
            .map(|(_, item)| item.as_ref());
        // Project search follows the left dock's panel buttons, which are added later as
        // plain left items.
        let zoned_items_last = zone == StatusItemZone::Navigation;
        let mut items: Vec<&dyn StatusItemViewHandle> = Vec::new();
        if !zoned_items_last {
            items.extend(zoned_items.clone());
        }
        items.extend(
            self.left_items
                .iter()
                .map(|item| item.as_ref())
                .filter(|item| zone_of(*item, StatusItemZone::Status, cx) == zone),
        );
        let right_items = self
            .right_items
            .iter()
            .map(|item| item.as_ref())
            .filter(|item| zone_of(*item, StatusItemZone::EditorInfo, cx) == zone);
        if zone == StatusItemZone::EditorInfo {
            // Editor info keeps the reversed order right items have always had, so the
            // first one added sits at its right end.
            items.extend(right_items.rev());
        } else {
            items.extend(right_items);
        }
        if zoned_items_last {
            items.extend(zoned_items);
        }
        items.retain(|item| !item.is_hidden(cx));
        items
    }
}

/// The zone an item added to the left or right lands in. Dock panel buttons are registered
/// as plain left and right items but belong with the zone that matches their dock.
fn zone_of(item: &dyn StatusItemViewHandle, side_zone: StatusItemZone, cx: &App) -> StatusItemZone {
    item.to_any()
        .downcast::<PanelButtons>()
        .map(|panel_buttons| panel_buttons.read(cx).status_bar_zone(cx))
        .unwrap_or(side_zone)
}

fn render_zone(zone: StatusItemZone, items: &[&dyn StatusItemViewHandle], cx: &App) -> AnyElement {
    h_flex()
        .id(zone.id())
        // Only the status zone gives way when the bar is too narrow; the rest are buttons
        // that would be clipped mid-icon.
        .map(|this| {
            if zone == StatusItemZone::Status {
                this.min_w_0().overflow_x_hidden()
            } else {
                this.flex_none()
            }
        })
        .h(status_bar_item_height(cx))
        .gap(DynamicSpacing::Base04.rems(cx))
        .when(zone.has_capsule(), |this| {
            this.px(px(2.))
                .rounded(Radius::Md.rems())
                .bg(cx.theme().colors().element_background)
        })
        .map(|this| {
            if zone == StatusItemZone::Toolkit {
                let toolkits = visible_toolkits(items, cx);
                if ToolkitSettings::get_global(cx).display == ToolkitDisplay::Inline
                    && !toolkits.is_empty()
                {
                    this.child(render_toolkit_inline(toolkits, cx))
                } else {
                    this.child(render_toolkit_menu(toolkits))
                }
            } else {
                this.children(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| render_hideable_item(zone.id(), index, *item, cx)),
                )
            }
        })
        .into_any_element()
}

type VisibleToolkits = Rc<Vec<(&'static ToolkitInfo, ToolkitEntry)>>;

/// The toolkits to show, in catalog order. Hidden ones keep their actions, so the command
/// palette still reaches them.
fn visible_toolkits(items: &[&dyn StatusItemViewHandle], cx: &App) -> VisibleToolkits {
    let hidden = &ToolkitSettings::get_global(cx).hidden;
    let mut toolkits: Vec<(usize, &'static ToolkitInfo, ToolkitEntry)> = items
        .iter()
        .filter_map(|item| item.toolkit_entry(cx))
        .filter(|entry| !hidden.contains(entry.id))
        .filter_map(|entry| {
            let index = TOOLKITS.iter().position(|info| info.id == entry.id)?;
            Some((index, TOOLKITS.get(index)?, entry))
        })
        .collect();
    toolkits.sort_by_key(|(index, _, _)| *index);
    Rc::new(
        toolkits
            .into_iter()
            .map(|(_, info, entry)| (info, entry))
            .collect(),
    )
}

fn open_toolkit_settings(window: &mut Window, cx: &mut App) {
    window.dispatch_action(
        Box::new(zed_actions::OpenSettingsPage {
            page: "Toolkit".into(),
            target: None,
        }),
        cx,
    );
}

fn customize_toolkit_entry() -> ContextMenuEntry {
    ContextMenuEntry::new(i18n::t!("workspace.toolkit.customize"))
        .icon(IconName::Sliders)
        .handler(open_toolkit_settings)
}

/// One toolbox button for every developer tool, lit while any of them is open; its menu has a
/// row per tool grouped by domain, the open ones filled. The button stays even when every
/// toolkit is hidden, so the way back to the settings does too.
fn render_toolkit_menu(toolkits: VisibleToolkits) -> AnyElement {
    let any_open = toolkits.iter().any(|(_, entry)| entry.is_open);
    PopoverMenu::new("status-bar-toolkit-menu")
        .anchor(gpui::Anchor::BottomRight)
        .trigger(
            StatusBarButton::new("status-bar-toolkit-button", IconName::Toolbox, any_open)
                .tab_index(0isize)
                .aria_label(i18n::t!("workspace.toolkit.title"))
                .tooltip(Tooltip::text(i18n::t!("workspace.toolkit.title"))),
        )
        .menu(move |window, cx| {
            let toolkits = toolkits.clone();
            Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                let menu = ToolkitDomain::ALL
                    .into_iter()
                    .fold(menu.sectioned(), |menu, domain| {
                        let mut in_domain = toolkits
                            .iter()
                            .filter(|(info, _)| info.domain == domain)
                            .peekable();
                        if in_domain.peek().is_none() {
                            return menu;
                        }
                        in_domain.fold(menu.header(domain.label()), |menu, (info, entry)| {
                            let toggle = entry.toggle.clone();
                            menu.item(
                                ContextMenuEntry::new((info.label)())
                                    .icon(info.icon)
                                    .toggleable(IconPosition::End, entry.is_open)
                                    .action(entry.action.boxed_clone())
                                    .handler(move |window, cx| toggle(window, cx)),
                            )
                        })
                    });
                let menu = if toolkits.is_empty() {
                    menu
                } else {
                    menu.separator()
                };
                menu.item(customize_toolkit_entry())
            }))
        })
        .into_any_element()
}

fn render_toolkit_inline(toolkits: VisibleToolkits, cx: &App) -> AnyElement {
    let groups: Vec<AnyElement> = ToolkitDomain::ALL
        .into_iter()
        .filter_map(|domain| {
            let buttons: Vec<AnyElement> = toolkits
                .iter()
                .filter(|(info, _)| info.domain == domain)
                .map(|(info, entry)| render_inline_toolkit_button(info, entry))
                .collect();
            if buttons.is_empty() {
                return None;
            }
            Some(h_flex().gap_0p5().children(buttons).into_any_element())
        })
        .collect();
    // Without padding the capsule fits the bar's 24px slot like the other zones.
    let capsule = ui::button_group(groups, cx).p_0().px(px(2.));
    right_click_menu("status-bar-toolkit-inline-menu")
        .trigger(move |_is_active, _window, _cx| capsule)
        .menu(|window, cx| {
            ContextMenu::build(window, cx, |menu, _window, _cx| {
                menu.item(customize_toolkit_entry()).item(
                    ContextMenuEntry::new(i18n::t!("workspace.toolkit.show_as_menu"))
                        .icon(IconName::Toolbox)
                        .handler(|_window, cx| {
                            update_settings_file(<dyn fs::Fs>::global(cx), cx, |settings, _cx| {
                                settings.toolkit.get_or_insert_default().display =
                                    Some(ToolkitDisplay::Menu);
                            })
                        }),
                )
            })
        })
        .into_any_element()
}

fn render_inline_toolkit_button(info: &'static ToolkitInfo, entry: &ToolkitEntry) -> AnyElement {
    let toggle = entry.toggle.clone();
    let action = entry.action.boxed_clone();
    let label = (info.label)();
    StatusBarButton::new(
        SharedString::from(format!("status-bar-toolkit-{}", info.id)),
        info.icon,
        entry.is_open,
    )
    .tab_index(0isize)
    .aria_label(label.clone())
    .tooltip(move |_window, cx| {
        Tooltip::with_meta(label.clone(), Some(&*action), info.domain.label(), cx)
    })
    .on_click(move |_event, window, cx| toggle(window, cx))
    .into_any_element()
}

fn render_zone_gap(cx: &App) -> AnyElement {
    div()
        .flex_none()
        .w(DynamicSpacing::Base06.rems(cx))
        .into_any_element()
}

fn render_hideable_item(
    group_id: &'static str,
    index: usize,
    item: &dyn StatusItemViewHandle,
    cx: &App,
) -> impl IntoElement {
    let view = item.to_any();
    let Some(hide) = item.hide_setting(cx) else {
        return view.into_any_element();
    };

    let menu_id: SharedString = format!("{group_id}-item-menu-{index}").into();
    right_click_menu(menu_id)
        .trigger(move |_is_active, _window, _cx| view)
        .menu(move |window, cx| {
            let hide = hide.clone();
            ContextMenu::build(window, cx, move |menu, _window, _cx| {
                add_hide_button_entry(menu, hide)
            })
        })
        .into_any_element()
}

/// Appends a "Hide Button" entry aligned with surrounding toggleable entries.
pub fn add_hide_button_entry(menu: ContextMenu, hide: HideStatusItem) -> ContextMenu {
    menu.toggleable_entry(
        "Hide Button",
        false,
        IconPosition::Start,
        None,
        move |_window, cx| hide.apply(cx),
    )
}

impl StatusBar {
    pub fn new(
        active_pane: &Entity<Pane>,
        _multi_workspace: Option<WeakEntity<MultiWorkspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            left_items: Default::default(),
            right_items: Default::default(),
            zoned_items: Default::default(),
            active_pane: active_pane.clone(),
            focus_handle: cx.focus_handle(),
            _observe_active_pane: cx.observe_in(active_pane, window, |this, _, window, cx| {
                this.update_active_pane_item(window, cx)
            }),
            _observe_settings: cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
            _observe_toolkit_items: Vec::new(),
        };
        this.update_active_pane_item(window, cx);
        this
    }

    pub fn set_multi_workspace(
        &mut self,
        _multi_workspace: WeakEntity<MultiWorkspace>,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
    }

    pub fn add_left_item<T>(&mut self, item: Entity<T>, window: &mut Window, cx: &mut Context<Self>)
    where
        T: 'static + StatusItemView,
    {
        let active_pane_item = self.active_pane.read(cx).active_item();
        item.set_active_pane_item(active_pane_item.as_deref(), window, cx);

        self.left_items.push(Box::new(item));
        cx.notify();
    }

    /// Adds the item that shows and switches the active profile, ahead of everything else.
    pub fn add_profile_item<T>(
        &mut self,
        item: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        T: 'static + StatusItemView,
    {
        self.add_zoned_item(StatusItemZone::Profile, item, window, cx);
    }

    /// Adds an item after the left dock's panel buttons, for ways to find a file.
    pub fn add_navigation_item<T>(
        &mut self,
        item: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        T: 'static + StatusItemView,
    {
        self.add_zoned_item(StatusItemZone::Navigation, item, window, cx);
    }

    /// Adds an item to the run zone, between the ways to find a file and the project state.
    pub fn add_run_item<T>(&mut self, item: Entity<T>, window: &mut Window, cx: &mut Context<Self>)
    where
        T: 'static + StatusItemView,
    {
        self.add_zoned_item(StatusItemZone::Run, item, window, cx);
    }

    /// Adds an item to the left edge, with the buttons that show and hide whole docks.
    pub fn add_dock_item<T>(&mut self, item: Entity<T>, window: &mut Window, cx: &mut Context<Self>)
    where
        T: 'static + StatusItemView,
    {
        self.add_zoned_item(StatusItemZone::Docks, item, window, cx);
    }

    /// Adds a developer tool's button to the toolkit group on the right.
    pub fn add_toolkit_item<T>(
        &mut self,
        item: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        T: 'static + StatusItemView,
    {
        self._observe_toolkit_items
            .push(cx.observe(&item, |_, _, cx| cx.notify()));
        self.add_zoned_item(StatusItemZone::Toolkit, item, window, cx);
    }

    fn add_zoned_item<T>(
        &mut self,
        zone: StatusItemZone,
        item: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        T: 'static + StatusItemView,
    {
        let active_pane_item = self.active_pane.read(cx).active_item();
        item.set_active_pane_item(active_pane_item.as_deref(), window, cx);

        self.zoned_items.push((zone, Box::new(item)));
        cx.notify();
    }

    pub fn item_of_type<T: StatusItemView>(&self) -> Option<Entity<T>> {
        self.left_items
            .iter()
            .chain(self.right_items.iter())
            .chain(self.zoned_items.iter().map(|(_, item)| item))
            .find_map(|item| item.to_any().downcast().ok())
    }

    pub fn add_right_item<T>(
        &mut self,
        item: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        T: 'static + StatusItemView,
    {
        let active_pane_item = self.active_pane.read(cx).active_item();
        item.set_active_pane_item(active_pane_item.as_deref(), window, cx);

        self.right_items.push(Box::new(item));
        cx.notify();
    }

    pub fn set_active_pane(
        &mut self,
        active_pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_pane = active_pane.clone();
        self._observe_active_pane = cx.observe_in(active_pane, window, |this, _, window, cx| {
            this.update_active_pane_item(window, cx)
        });
        self.update_active_pane_item(window, cx);
    }

    fn update_active_pane_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_pane_item = self.active_pane.read(cx).active_item();
        for item in self
            .left_items
            .iter()
            .chain(&self.right_items)
            .chain(self.zoned_items.iter().map(|(_, item)| item))
        {
            item.set_active_pane_item(active_pane_item.as_deref(), window, cx);
        }
    }

    /// Moves focus between the interactive controls within the status bar in
    /// response to arrow keys. Navigation is clamped to the status bar so
    /// arrows move between items and stop at the ends (ARIA toolbar semantics);
    /// Tab is still used to leave the toolbar.
    fn move_item_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let previous = window.focused(cx);
        if forward {
            window.focus_next(cx);
        } else {
            window.focus_prev(cx);
        }
        let landed_in_status_bar = window
            .focused(cx)
            .is_some_and(|handle| self.focus_handle.contains(&handle, window));
        if !landed_in_status_bar && let Some(previous) = previous {
            window.focus(&previous, cx);
        }
        cx.notify();
    }
}

impl<T: StatusItemView> StatusItemViewHandle for Entity<T> {
    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn set_active_pane_item(
        &self,
        active_pane_item: Option<&dyn ItemHandle>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.update(cx, |this, cx| {
            this.set_active_pane_item(active_pane_item, window, cx)
        });
    }

    fn hide_setting(&self, cx: &App) -> Option<HideStatusItem> {
        self.read(cx).hide_setting(cx)
    }

    fn is_hidden(&self, cx: &App) -> bool {
        self.read(cx).is_hidden(cx)
    }

    fn toolkit_entry(&self, cx: &App) -> Option<ToolkitEntry> {
        self.read(cx).toolkit_entry(cx)
    }
}

impl From<&dyn StatusItemViewHandle> for AnyView {
    fn from(val: &dyn StatusItemViewHandle) -> Self {
        val.to_any()
    }
}
