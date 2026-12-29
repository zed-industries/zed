//! Opens and closes the panel beside the canvas, for every design alike.

use db::kvp::KeyValueStore;
use gpui::{App, FocusHandle, Global, Window};
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{HideStatusItem, StatusItemView, item::ItemHandle};

use crate::{TogglePanel, WorkbenchCanvas, WorkbenchView};

const SETTING: &str = "engineering_side_panel";
const CLOSED: &str = "closed";

pub struct SidePanel {
    is_open: bool,
    /// The title of the panel of an item, if it is a tab of this workbench.
    titles: Vec<fn(&dyn ItemHandle) -> Option<&'static str>>,
}

impl Default for SidePanel {
    fn default() -> Self {
        Self {
            is_open: true,
            titles: Vec::new(),
        }
    }
}

impl Global for SidePanel {}

impl SidePanel {
    pub(crate) fn register<C: WorkbenchCanvas>(cx: &mut App) {
        if !cx.has_global::<Self>() {
            let saved = KeyValueStore::global(cx).read_kvp(SETTING).log_err();
            cx.set_global(Self {
                is_open: saved.flatten().as_deref() != Some(CLOSED),
                ..Self::default()
            });
        }
        cx.global_mut::<Self>()
            .titles
            .push(|item| item.downcast::<WorkbenchView<C>>().map(|_| C::PANEL_TITLE));
    }

    pub(crate) fn is_open(cx: &App) -> bool {
        cx.try_global::<Self>().is_none_or(|panel| panel.is_open)
    }

    pub(crate) fn set_open(is_open: bool, cx: &mut App) {
        if Self::is_open(cx) == is_open {
            return;
        }
        cx.default_global::<Self>().is_open = is_open;
        let store = KeyValueStore::global(cx);
        let value = if is_open { "open" } else { CLOSED };
        db::write_and_log(cx, move || async move {
            store.write_kvp(SETTING.into(), value.into()).await
        });
    }
}

/// The button of the status bar for the panel of the design in front.
#[derive(Default)]
pub struct PanelButton {
    design: Option<(FocusHandle, &'static str)>,
}

impl PanelButton {
    pub fn new(cx: &mut Context<Self>) -> Self {
        cx.observe_global::<SidePanel>(|_, cx| cx.notify()).detach();
        Self::default()
    }
}

impl Render for PanelButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((focus_handle, title)) = self.design.clone() else {
            return div().hidden();
        };
        let (icon, label) = if SidePanel::is_open(cx) {
            (IconName::ThreadsSidebarRightOpen, format!("Hide {title}"))
        } else {
            (IconName::ThreadsSidebarRightClosed, format!("Show {title}"))
        };
        div().debug_selector(|| "design-panel-button".into()).child(
            IconButton::new("design-panel-button", icon)
                .icon_size(IconSize::Small)
                .tooltip({
                    let focus_handle = focus_handle.clone();
                    move |_, cx| {
                        Tooltip::for_action_in(label.clone(), &TogglePanel, &focus_handle, cx)
                    }
                })
                .on_click(move |_, window, cx| {
                    window.focus(&focus_handle, cx);
                    focus_handle.dispatch_action(&TogglePanel, window, cx);
                }),
        )
    }
}

impl StatusItemView for PanelButton {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.design = active_pane_item.and_then(|item| {
            let titles = &cx.try_global::<SidePanel>()?.titles;
            let title = titles.iter().find_map(|title| title(item))?;
            Some((item.item_focus_handle(cx), title))
        });
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // The button only shows while a design is in front.
        None
    }
}
