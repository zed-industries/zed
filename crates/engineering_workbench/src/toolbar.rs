use std::rc::Rc;

use gpui::{
    Action, App, DismissEvent, Entity, FocusHandle, Focusable as _, Pixels, Point, Subscription,
    Window, anchored, deferred,
};
use ui::{
    ContextMenu, ContextMenuEntry, Divider, DocumentationSide, PopoverMenu, Tooltip, prelude::*,
};

/// A control of a toolbar.
pub enum Tool {
    Button(ToolButton),
    /// A button that opens a list to choose from.
    Menu {
        id: &'static str,
        label: SharedString,
        choices: Vec<MenuChoice>,
    },
    /// Choices side by side, of which one is on.
    Switch {
        id: &'static str,
        choices: Vec<MenuChoice>,
    },
    Separator,
}

pub struct ToolButton {
    pub id: &'static str,
    pub icon: IconName,
    pub label: SharedString,
    pub action: Box<dyn Action>,
    /// Whether this tool is in use.
    pub is_active: bool,
    /// Why the tool cannot be used now.
    pub unavailable: Option<SharedString>,
}

#[derive(Clone)]
pub struct MenuChoice {
    label: SharedString,
    choose: Rc<dyn Fn(&mut Window, &mut App)>,
    /// Shows a check mark if this is on, for choices that do not exclude each
    /// other.
    is_on: Option<bool>,
    /// Why it cannot be chosen now.
    unavailable: Option<SharedString>,
}

impl MenuChoice {
    pub fn new(
        label: impl Into<SharedString>,
        choose: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            choose: Rc::new(choose),
            is_on: None,
            unavailable: None,
        }
    }

    pub fn unavailable(mut self, reason: Option<impl Into<SharedString>>) -> Self {
        self.unavailable = reason.map(Into::into);
        self
    }

    pub fn on(mut self, is_on: bool) -> Self {
        self.is_on = Some(is_on);
        self
    }
}

impl ToolButton {
    pub fn new(
        id: &'static str,
        icon: IconName,
        label: impl Into<SharedString>,
        action: impl Action,
    ) -> Self {
        Self {
            id,
            icon,
            label: label.into(),
            action: Box::new(action),
            is_active: false,
            unavailable: None,
        }
    }

    pub fn active(mut self, is_active: bool) -> Self {
        self.is_active = is_active;
        self
    }

    pub fn unavailable(mut self, reason: Option<impl Into<SharedString>>) -> Self {
        self.unavailable = reason.map(Into::into);
        self
    }

    pub(crate) fn render(self, focus_handle: &FocusHandle) -> IconButton {
        let Self {
            id,
            icon,
            label,
            action,
            is_active,
            unavailable,
        } = self;
        let shown = action.boxed_clone();
        let focus_handle = focus_handle.clone();
        IconButton::new(id, icon)
            .icon_size(IconSize::Small)
            .toggle_state(is_active)
            .disabled(unavailable.is_some())
            .tooltip(move |_, cx| match &unavailable {
                None => Tooltip::for_action(label.clone(), &*shown, cx),
                Some(reason) => {
                    Tooltip::with_meta(label.clone(), Some(&*shown), reason.clone(), cx)
                }
            })
            .on_click(move |_, window, cx| {
                window.focus(&focus_handle, cx);
                window.dispatch_action(action.boxed_clone(), cx);
            })
    }
}

impl Tool {
    pub(crate) fn render(self, focus_handle: &FocusHandle) -> AnyElement {
        match self {
            Tool::Button(button) => button.render(focus_handle).into_any_element(),
            Tool::Separator => Divider::vertical().into_any_element(),
            Tool::Switch { id, choices } => h_flex()
                .flex_none()
                .debug_selector(move || id.into())
                .rounded_sm()
                .border_1()
                .border_color(gpui::transparent_black())
                .children(choices.into_iter().enumerate().map(|(index, choice)| {
                    let MenuChoice {
                        label,
                        choose,
                        is_on,
                        ..
                    } = choice;
                    Button::new((id, index), label)
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Subtle)
                        .selected_style(ButtonStyle::Filled)
                        .toggle_state(is_on == Some(true))
                        .on_click(move |_, window, cx| choose(window, cx))
                }))
                .into_any_element(),
            Tool::Menu { id, label, choices } => div()
                .flex_none()
                .debug_selector(move || id.into())
                .child(
                    PopoverMenu::new(id)
                        .trigger(
                            Button::new((id, 0usize), label)
                                .label_size(LabelSize::Small)
                                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                        )
                        .menu(move |window, cx| {
                            let choices = choices.clone();
                            Some(ContextMenu::build(window, cx, move |menu, _, _| {
                                choices.into_iter().fold(menu, add_choice)
                            }))
                        }),
                )
                .into_any_element(),
        }
    }
}

fn add_choice(menu: ContextMenu, choice: MenuChoice) -> ContextMenu {
    let MenuChoice {
        label,
        choose,
        is_on,
        unavailable,
    } = choice;
    let choose = move |window: &mut Window, cx: &mut App| choose(window, cx);
    if let Some(reason) = unavailable {
        return menu.item(
            ContextMenuEntry::new(label)
                .disabled(true)
                .documentation_aside(DocumentationSide::Right, move |_| {
                    Label::new(reason.clone()).into_any_element()
                }),
        );
    }
    match is_on {
        Some(is_on) => menu.toggleable_entry(label, is_on, IconPosition::Start, None, choose),
        None => menu.entry(label, None, choose),
    }
}

/// A menu that a right click opened, at the place of the click.
pub struct PlacedMenu {
    menu: Entity<ContextMenu>,
    position: Point<Pixels>,
    _dismissed: Subscription,
}

impl PlacedMenu {
    /// Opens a menu with a line between the groups. `closed` has to drop it,
    /// and `focus_handle` gets the focus back.
    pub fn open<T: 'static>(
        groups: Vec<Vec<MenuChoice>>,
        position: Point<Pixels>,
        focus_handle: FocusHandle,
        window: &mut Window,
        cx: &mut Context<T>,
        closed: impl Fn(&mut T) + 'static,
    ) -> Self {
        let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            let groups = groups.into_iter().filter(|group| !group.is_empty());
            for (index, group) in groups.enumerate() {
                if index > 0 {
                    menu = menu.separator();
                }
                menu = group.into_iter().fold(menu, add_choice);
            }
            menu
        });
        window.focus(&menu.focus_handle(cx), cx);
        let dismissed = cx.subscribe_in(
            &menu,
            window,
            move |this, menu, _: &DismissEvent, window, cx| {
                // The choice may have opened something that a person types in.
                if menu.focus_handle(cx).contains_focused(window, cx) {
                    window.focus(&focus_handle, cx);
                }
                closed(this);
                cx.notify();
            },
        );
        Self {
            menu,
            position,
            _dismissed: dismissed,
        }
    }

    pub fn render(&self) -> impl IntoElement + use<> {
        let menu = anchored()
            .position(self.position)
            .snap_to_window_with_margin(px(8.))
            .child(self.menu.clone());
        deferred(menu).with_priority(1)
    }
}
